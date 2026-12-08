// SPDX-License-Identifier: GPL-2.0-only AND MIT
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use common::dma::Dma;
use driver_block::{sanitize_ascii, DiskIdentity, MAX_SERIAL_LEN};
use virtio_core::spec::{Buffer, ChainBuilder, DescriptorFlags};
use virtio_core::transport::Queue;

use crate::{BlockDeviceConfig, BlockRequestTy, BlockVirtRequest};

const VIRTIO_BLK_ID_BYTES: usize = 20;
const VIRTIO_BLK_S_OK: u8 = 0;
const MAX_GET_ID_POLLS: usize = 500;
const GET_ID_POLL_INTERVAL: Duration = Duration::from_millis(1);
const GET_ID_TIMEOUT: Duration = Duration::from_millis(500);

fn query_serial(queue: &Queue) -> String {
    let Ok(req) = Dma::new(BlockVirtRequest {
        ty: BlockRequestTy::GetId,
        reserved: 0,
        sector: 0,
    }) else {
        log::warn!("virtio-blk: GET_ID request DMA allocation failed");
        return String::new();
    };
    let Ok(id_buf) = Dma::new([0u8; VIRTIO_BLK_ID_BYTES]) else {
        log::warn!("virtio-blk: GET_ID buffer DMA allocation failed");
        return String::new();
    };
    let Ok(status) = Dma::new(u8::MAX) else {
        log::warn!("virtio-blk: GET_ID status DMA allocation failed");
        return String::new();
    };

    let chain = ChainBuilder::new()
        .chain(Buffer::new(req))
        .chain(Buffer::new(id_buf).flags(DescriptorFlags::WRITE_ONLY))
        .chain(Buffer::new(status).flags(DescriptorFlags::WRITE_ONLY))
        .build();

    let mut pending = std::pin::pin!(queue.send(chain));
    let mut cx = Context::from_waker(Waker::noop());
    let start = Instant::now();

    for _ in 0..MAX_GET_ID_POLLS {
        queue.drain_used_ring();
        if let Poll::Ready(retired) = pending.as_mut().poll(&mut cx) {
            let (_, [_, id_buf, status]) = retired.into_parts();
            let status: Dma<u8> = status.into_inner();
            if *status != VIRTIO_BLK_S_OK {
                log::warn!("virtio-blk: GET_ID returned status {}", *status);
                return String::new();
            }
            let id_buf: Dma<[u8; VIRTIO_BLK_ID_BYTES]> = id_buf.into_inner();
            let end = id_buf
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(VIRTIO_BLK_ID_BYTES);
            return sanitize_ascii(&id_buf[..end], MAX_SERIAL_LEN);
        }
        if start.elapsed() >= GET_ID_TIMEOUT {
            break;
        }
        std::thread::sleep(GET_ID_POLL_INTERVAL);
    }

    log::warn!(
        "virtio-blk: GET_ID timed out after {}ms",
        GET_ID_TIMEOUT.as_millis()
    );
    String::new()
}

trait BlkExtension {
    async fn read(&self, block: u64, target: &mut [u8]) -> usize;
    async fn write(&self, block: u64, target: &[u8]) -> usize;
}

impl BlkExtension for Queue {
    async fn read(&self, block: u64, target: &mut [u8]) -> usize {
        let req = Dma::new(BlockVirtRequest {
            ty: BlockRequestTy::In,
            reserved: 0,
            sector: block,
        })
        .unwrap();

        let result = unsafe {
            Dma::<[u8]>::zeroed_slice(target.len())
                .unwrap()
                .assume_init()
        };
        let status = Dma::new(u8::MAX).unwrap();

        let chain = ChainBuilder::new()
            .chain(Buffer::new(req))
            .chain(Buffer::new(result).flags(DescriptorFlags::WRITE_ONLY))
            .chain(Buffer::new(status).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        let (written, [_, result, status]) = self.send(chain).await.into_parts();
        let status: Dma<u8> = status.into_inner();
        assert_eq!(*status, 0);

        // XXX: Subtract 1 because the of status byte.
        let written = written as usize - 1;
        let result: Dma<[u8]> = result.into_inner();
        target[..written].copy_from_slice(&result);
        written
    }

    async fn write(&self, block: u64, target: &[u8]) -> usize {
        let req = Dma::new(BlockVirtRequest {
            ty: BlockRequestTy::Out,
            reserved: 0,
            sector: block,
        })
        .unwrap();

        let mut result = unsafe {
            Dma::<[u8]>::zeroed_slice(target.len())
                .unwrap()
                .assume_init()
        };
        result.copy_from_slice(target.as_ref());

        let status = Dma::new(u8::MAX).unwrap();

        let chain = ChainBuilder::new()
            .chain(Buffer::new(req))
            .chain(Buffer::new_sized(result, target.len()))
            .chain(Buffer::new(status).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        let (_, [_, _, status]) = self.send(chain).await.into_parts();
        let status: Dma<u8> = status.into_inner();
        assert_eq!(*status, 0);

        target.len()
    }
}

pub(crate) struct VirtioDisk {
    queue: Arc<Queue>,
    cfg: BlockDeviceConfig,
    identity: DiskIdentity,
}

impl VirtioDisk {
    pub(crate) fn new(queue: Arc<Queue>, cfg: BlockDeviceConfig) -> Self {
        let serial = query_serial(&queue);
        let identity = DiskIdentity {
            bus: String::from("virtio-blk"),
            serial,
            ..DiskIdentity::default()
        };
        Self {
            queue,
            cfg,
            identity,
        }
    }
}

impl driver_block::Disk for VirtioDisk {
    fn block_size(&self) -> u32 {
        self.cfg.block_size()
    }

    fn size(&self) -> u64 {
        self.cfg.capacity() * u64::from(self.cfg.block_size())
    }

    fn identity(&self) -> DiskIdentity {
        self.identity.clone()
    }

    async fn read(&mut self, block: u64, buffer: &mut [u8]) -> syscall::Result<usize> {
        Ok(self.queue.read(block, buffer).await)
    }

    async fn write(&mut self, block: u64, buffer: &[u8]) -> syscall::Result<usize> {
        Ok(self.queue.write(block, buffer).await)
    }
}
