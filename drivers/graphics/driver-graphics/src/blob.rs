// SPDX-License-Identifier: GPL-2.0-only
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use redox_ioctl::virtgpu;
use syscall::{EACCES, EINVAL, ENOENT, ENOMEM, Error, MapFlags, PAGE_SIZE, Result};

use crate::quota::{BlobQuotaGuard, GpuQuota, QuotaBucket};
use crate::render::RenderDevice;

pub use virtgpu_decode::{
    BLOB_OFFSET_MASK, BLOB_OFFSET_SHIFT, MAX_BLOB_CMD_SIZE, MAX_BLOB_SLOT, MAX_BLOBS_PER_HANDLE,
    MAX_PRIME_EXPORTS_PER_HANDLE, PRIME_WIRE_ALLOWED, PRIME_WIRE_RDWR,
};

#[derive(Clone, Copy, Debug)]
pub struct BlobCreateParams<'a> {
    pub context_id: u32,
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub size: u64,
    pub blob_id: u64,
    pub blob_hints: u32,
    pub cmd: &'a [u8],
}

#[derive(Clone, Copy, Debug)]
pub struct BlobInfo {
    pub res_id: u32,
    pub size: u64,
    pub blob_mem: u32,
    pub blob_flags: u32,
}

struct SharedBlobInner {
    info: BlobInfo,
    release: Mutex<Option<Sender<u32>>>,
    quota: Mutex<Option<BlobQuotaGuard>>,
}

impl Drop for SharedBlobInner {
    fn drop(&mut self) {
        if let Ok(slot) = self.release.get_mut() {
            if let Some(tx) = slot.take() {
                let _ = tx.send(self.info.res_id);
            }
        }
        if let Ok(slot) = self.quota.get_mut() {
            drop(slot.take());
        }
    }
}

#[derive(Clone)]
pub struct SharedBlob {
    inner: Arc<SharedBlobInner>,
}

impl SharedBlob {
    pub fn new(info: BlobInfo, release_tx: Sender<u32>) -> Self {
        assert!(info.res_id != 0);
        assert!(info.size > 0);
        Self {
            inner: Arc::new(SharedBlobInner {
                info,
                release: Mutex::new(Some(release_tx)),
                quota: Mutex::new(None),
            }),
        }
    }

    pub(crate) fn attach_quota(&self, guard: BlobQuotaGuard) {
        let mut slot = self.inner.quota.lock().unwrap();
        assert!(slot.is_none());
        *slot = Some(guard);
    }

    pub fn info(&self) -> BlobInfo {
        self.inner.info
    }

    pub fn res_id(&self) -> u32 {
        self.inner.info.res_id
    }
}

impl fmt::Debug for SharedBlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBlob")
            .field("info", &self.inner.info)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ExportCounter {
    active: Arc<AtomicUsize>,
}

impl ExportCounter {
    pub(crate) fn acquire(&self) -> Result<ExportGuard> {
        let mut current = self.active.load(Ordering::Relaxed);
        for _ in 0..MAX_PRIME_EXPORTS_PER_HANDLE {
            if current >= MAX_PRIME_EXPORTS_PER_HANDLE {
                return Err(Error::new(ENOMEM));
            }
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Ok(ExportGuard {
                        active: self.active.clone(),
                    });
                }
                Err(observed) => current = observed,
            }
        }
        Err(Error::new(ENOMEM))
    }
}

#[derive(Debug)]
pub(crate) struct ExportGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ExportGuard {
    fn drop(&mut self) {
        let prev = self.active.fetch_sub(1, Ordering::AcqRel);
        assert!(prev > 0);
    }
}

#[derive(Debug)]
struct SlotEntry {
    blob: SharedBlob,
    mapped_pages: usize,
    mapped_bucket: Option<QuotaBucket>,
    handle_client_blob_bytes: u64,
    writable: bool,
    closed: bool,
    attached: bool,
}

#[derive(Debug, Default)]
pub(crate) struct RenderBlobs {
    bo_to_slot: HashMap<u32, u32>,
    res_to_bo: HashMap<u32, u32>,
    slots: HashMap<u32, SlotEntry>,
    next_slot: u32,
    handle_client_blob_bytes: u64,
    handle_client_mapped_bytes: u64,
}

impl RenderBlobs {
    pub(crate) fn new() -> Self {
        Self {
            bo_to_slot: HashMap::new(),
            res_to_bo: HashMap::new(),
            slots: HashMap::new(),
            next_slot: 1,
            handle_client_blob_bytes: 0,
            handle_client_mapped_bytes: 0,
        }
    }

    fn allocate_slot(&mut self) -> Result<u32> {
        if self.slots.len() >= MAX_BLOBS_PER_HANDLE {
            return Err(Error::new(ENOMEM));
        }
        for _ in 0..MAX_BLOB_SLOT {
            let slot = self.next_slot;
            self.next_slot = if slot >= MAX_BLOB_SLOT { 1 } else { slot + 1 };
            if slot != 0 && !self.slots.contains_key(&slot) && !self.bo_to_slot.contains_key(&slot) {
                return Ok(slot);
            }
        }
        Err(Error::new(ENOMEM))
    }

    pub(crate) fn create_blob(
        &mut self,
        device: &mut dyn RenderDevice,
        quota: &GpuQuota,
        bucket: QuotaBucket,
        context_id: Option<u32>,
        mut data: virtgpu::VirtgpuResourceCreateBlob<'_>,
    ) -> Result<u32> {
        let decoded = virtgpu_decode::decode_create_blob(
            device.features(),
            context_id.is_some(),
            PAGE_SIZE,
            &data,
        )?;
        let context_id = context_id.ok_or(Error::new(EINVAL))?;
        let cmd = data.cmd();

        let slot = self.allocate_slot()?;
        let guard = quota.acquire_blob(bucket, self.handle_client_blob_bytes, decoded.aligned_size)?;
        let blob = device.create_blob(BlobCreateParams {
            context_id,
            blob_mem: decoded.blob_mem,
            blob_flags: decoded.blob_flags,
            size: decoded.aligned_size,
            blob_id: decoded.blob_id,
            blob_hints: decoded.blob_hints,
            cmd,
        })?;
        blob.attach_quota(guard);
        let res_id = blob.res_id();
        let handle_charge = if matches!(bucket, QuotaBucket::Client(_)) {
            self.handle_client_blob_bytes = self
                .handle_client_blob_bytes
                .checked_add(decoded.aligned_size)
                .unwrap();
            decoded.aligned_size
        } else {
            0
        };
        self.slots.insert(
            slot,
            SlotEntry {
                blob,
                mapped_pages: 0,
                mapped_bucket: None,
                handle_client_blob_bytes: handle_charge,
                writable: true,
                closed: false,
                attached: true,
            },
        );
        self.bo_to_slot.insert(slot, slot);
        self.res_to_bo.insert(res_id, slot);
        data.set_bo_handle(slot);
        data.set_res_handle(res_id);
        Ok(slot)
    }

    pub(crate) fn import_blob(
        &mut self,
        device: &mut dyn RenderDevice,
        context_id: Option<u32>,
        blob: SharedBlob,
        writable: bool,
    ) -> Result<u32> {
        let res_id = blob.res_id();
        if let Some(&bo_handle) = self.res_to_bo.get(&res_id) {
            if let Some(&slot) = self.bo_to_slot.get(&bo_handle) {
                if let Some(entry) = self.slots.get_mut(&slot) {
                    assert!(!entry.closed);
                    if writable {
                        entry.writable = true;
                    }
                    return Ok(bo_handle);
                }
            }
        }
        let slot = self.allocate_slot()?;
        let attached = if let Some(ctx_id) = context_id {
            device.attach_resource(ctx_id, res_id)?;
            true
        } else {
            false
        };
        self.slots.insert(
            slot,
            SlotEntry {
                blob,
                mapped_pages: 0,
                mapped_bucket: None,
                handle_client_blob_bytes: 0,
                writable,
                closed: false,
                attached,
            },
        );
        assert!(self.slots.len() <= MAX_BLOBS_PER_HANDLE);
        self.bo_to_slot.insert(slot, slot);
        self.res_to_bo.insert(res_id, slot);
        Ok(slot)
    }

    pub(crate) fn attach_unattached(
        &mut self,
        device: &mut dyn RenderDevice,
        context_id: u32,
    ) -> Result<()> {
        let pending: Vec<(u32, u32)> = self
            .slots
            .iter()
            .filter_map(|(&slot, entry)| {
                (!entry.closed && !entry.attached).then_some((slot, entry.blob.res_id()))
            })
            .collect();
        assert!(pending.len() <= MAX_BLOBS_PER_HANDLE);
        let mut attached_slots = Vec::with_capacity(pending.len());
        for (slot, res_id) in pending {
            if let Err(err) = device.attach_resource(context_id, res_id) {
                for done_slot in attached_slots {
                    if let Some(entry) = self.slots.get_mut(&done_slot) {
                        entry.attached = false;
                    }
                }
                return Err(err);
            }
            if let Some(entry) = self.slots.get_mut(&slot) {
                entry.attached = true;
            }
            attached_slots.push(slot);
        }
        Ok(())
    }

    pub(crate) fn attached_res_id(&self, bo_handle: u32) -> Option<u32> {
        let &slot = self.bo_to_slot.get(&bo_handle)?;
        let entry = self.slots.get(&slot)?;
        (!entry.closed && entry.attached).then(|| entry.blob.res_id())
    }

    pub(crate) fn export_blob(&self, bo_handle: u32, want_writable: bool) -> Result<SharedBlob> {
        let Some(&slot) = self.bo_to_slot.get(&bo_handle) else {
            return Err(Error::new(ENOENT));
        };
        let Some(entry) = self.slots.get(&slot) else {
            return Err(Error::new(ENOENT));
        };
        if entry.closed {
            return Err(Error::new(ENOENT));
        }
        if entry.blob.info().blob_flags & virtgpu::VIRTGPU_BLOB_FLAG_USE_SHAREABLE == 0 {
            return Err(Error::new(EINVAL));
        }
        if want_writable && !entry.writable {
            return Err(Error::new(EACCES));
        }
        Ok(entry.blob.clone())
    }

    pub(crate) fn map_ioctl(&self, mut data: virtgpu::VirtgpuMap<'_>) -> Result<usize> {
        let Some(&slot) = self.bo_to_slot.get(&data.handle()) else {
            return Err(Error::new(ENOENT));
        };
        let Some(entry) = self.slots.get(&slot) else {
            return Err(Error::new(ENOENT));
        };
        if entry.blob.info().blob_flags & virtgpu::VIRTGPU_BLOB_FLAG_USE_MAPPABLE == 0 {
            return Err(Error::new(EINVAL));
        }
        data.set_offset(u64::from(slot) << BLOB_OFFSET_SHIFT);
        Ok(0)
    }

    pub(crate) fn resource_info(
        &self,
        mut data: virtgpu::VirtgpuResourceInfo<'_>,
    ) -> Result<usize> {
        let Some(&slot) = self.bo_to_slot.get(&data.bo_handle()) else {
            return Err(Error::new(ENOENT));
        };
        let Some(entry) = self.slots.get(&slot) else {
            return Err(Error::new(ENOENT));
        };
        let info = entry.blob.info();
        data.set_res_handle(info.res_id);
        data.set_size(info.size as u32);
        data.set_blob_mem(info.blob_mem);
        Ok(0)
    }

    pub(crate) fn gem_close(&mut self, data: virtgpu::GemClose<'_>) -> Result<usize> {
        if data.pad() != 0 {
            return Err(Error::new(EINVAL));
        }
        let Some(slot) = self.bo_to_slot.remove(&data.handle()) else {
            return Err(Error::new(EINVAL));
        };
        let mut remove_slot = false;
        if let Some(entry) = self.slots.get_mut(&slot) {
            self.res_to_bo.remove(&entry.blob.res_id());
            entry.closed = true;
            entry.attached = false;
            if entry.mapped_pages == 0 {
                remove_slot = true;
            }
        }
        if remove_slot {
            if let Some(entry) = self.slots.remove(&slot) {
                assert!(self.handle_client_blob_bytes >= entry.handle_client_blob_bytes);
                self.handle_client_blob_bytes -= entry.handle_client_blob_bytes;
            }
        }
        Ok(0)
    }

    pub(crate) fn mmap_prep(
        &mut self,
        device: &mut dyn RenderDevice,
        quota: &mut GpuQuota,
        bucket: QuotaBucket,
        offset: u64,
        size: usize,
        flags: MapFlags,
    ) -> Result<usize> {
        let decoded = virtgpu_decode::decode_mmap_bounds(offset, size, PAGE_SIZE)?;
        let slot = decoded.slot;
        let in_blob = decoded.in_blob;
        let end = decoded.end;
        let pages = decoded.pages;
        let (res_id, blob_size, mappable, writable, already_mapped) = {
            let entry = self.slots.get(&slot).ok_or(Error::new(ENOENT))?;
            if entry.closed {
                return Err(Error::new(ENOENT));
            }
            let info = entry.blob.info();
            (
                info.res_id,
                info.size,
                info.blob_flags & virtgpu::VIRTGPU_BLOB_FLAG_USE_MAPPABLE != 0,
                entry.writable,
                entry.mapped_pages > 0,
            )
        };
        if !writable && flags.contains(MapFlags::PROT_WRITE) {
            return Err(Error::new(EACCES));
        }
        if !mappable || end > blob_size {
            return Err(Error::new(EINVAL));
        }
        if !already_mapped {
            quota.acquire_mapped(bucket, self.handle_client_mapped_bytes, blob_size)?;
        }
        let base = match device.map_blob(res_id, pages) {
            Ok(base) => base,
            Err(err) => {
                if !already_mapped {
                    quota.release_mapped(bucket, blob_size);
                }
                return Err(err);
            }
        };
        let addr = match usize::try_from(in_blob)
            .ok()
            .and_then(|off| base.checked_add(off))
        {
            Some(addr) => addr,
            None => {
                device.unmap_blob(res_id, pages);
                if !already_mapped {
                    quota.release_mapped(bucket, blob_size);
                }
                return Err(Error::new(EINVAL));
            }
        };
        if let Some(entry) = self.slots.get_mut(&slot) {
            if !already_mapped {
                assert!(entry.mapped_bucket.is_none());
                entry.mapped_bucket = Some(bucket);
                if matches!(bucket, QuotaBucket::Client(_)) {
                    self.handle_client_mapped_bytes = self
                        .handle_client_mapped_bytes
                        .checked_add(blob_size)
                        .unwrap();
                }
            }
            entry.mapped_pages = entry.mapped_pages.saturating_add(pages);
        }
        Ok(addr)
    }

    pub(crate) fn munmap(
        &mut self,
        device: &mut dyn RenderDevice,
        quota: &mut GpuQuota,
        offset: u64,
        size: usize,
    ) -> Result<()> {
        if offset & (1u64 << 63) != 0 {
            return Ok(());
        }
        let slot = (offset >> BLOB_OFFSET_SHIFT) as u32;
        let req_pages = size.div_ceil(PAGE_SIZE);
        let mut unmap_info = None;
        let mut release_mapped: Option<(QuotaBucket, u64)> = None;
        let mut remove_slot = false;
        if let Some(entry) = self.slots.get_mut(&slot) {
            let actual_pages = req_pages.min(entry.mapped_pages);
            entry.mapped_pages -= actual_pages;
            if actual_pages > 0 {
                unmap_info = Some((entry.blob.res_id(), actual_pages));
            }
            if entry.mapped_pages == 0 {
                if let Some(bucket) = entry.mapped_bucket.take() {
                    let blob_size = entry.blob.info().size;
                    if matches!(bucket, QuotaBucket::Client(_)) {
                        assert!(self.handle_client_mapped_bytes >= blob_size);
                        self.handle_client_mapped_bytes -= blob_size;
                    }
                    release_mapped = Some((bucket, blob_size));
                }
                if entry.closed {
                    remove_slot = true;
                }
            }
        }
        if let Some((res_id, pages)) = unmap_info {
            device.unmap_blob(res_id, pages);
        }
        if let Some((bucket, blob_size)) = release_mapped {
            quota.release_mapped(bucket, blob_size);
        }
        if remove_slot {
            if let Some(entry) = self.slots.remove(&slot) {
                assert!(self.handle_client_blob_bytes >= entry.handle_client_blob_bytes);
                self.handle_client_blob_bytes -= entry.handle_client_blob_bytes;
            }
        }
        Ok(())
    }

    pub(crate) fn destroy_all(&mut self, device: &mut dyn RenderDevice, quota: &mut GpuQuota) {
        self.bo_to_slot.clear();
        self.res_to_bo.clear();
        for (_, mut entry) in self.slots.drain() {
            assert!(self.handle_client_blob_bytes >= entry.handle_client_blob_bytes);
            self.handle_client_blob_bytes -= entry.handle_client_blob_bytes;
            if entry.mapped_pages > 0 {
                device.unmap_blob(entry.blob.res_id(), entry.mapped_pages);
            }
            if let Some(bucket) = entry.mapped_bucket.take() {
                let blob_size = entry.blob.info().size;
                if matches!(bucket, QuotaBucket::Client(_)) {
                    assert!(self.handle_client_mapped_bytes >= blob_size);
                    self.handle_client_mapped_bytes -= blob_size;
                }
                quota.release_mapped(bucket, blob_size);
            }
        }
        assert_eq!(self.handle_client_blob_bytes, 0);
        assert_eq!(self.handle_client_mapped_bytes, 0);
    }
}
