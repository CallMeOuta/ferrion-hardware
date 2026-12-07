// SPDX-License-Identifier: GPL-2.0-only
use std::sync::Arc;

use redox_ioctl::virtgpu;
use scheme_utils::ResourceOpenResult;
use syscall::schemev2::NewFdFlags;
use syscall::{EBUSY, EINVAL, ENOENT, ENOMEM, Error, Result};

use crate::quota::{GpuQuota, MAX_PENDING_EXECBUF_WAITS_PER_HANDLE, QuotaBucket};
use crate::render::{RenderDevice, RenderHandle};
use crate::syncobj::{FenceLeaf, SyncFence, SyncFile, Syncobj};
use crate::{GraphicsAdapter, GraphicsResource};

pub const MAX_PENDING_FENCES_PER_HANDLE: usize = 64;

pub(crate) enum PendingWait {
    Wait(SyncFence),
    GemClose(SyncFence),
    Execbuffer {
        fences: Vec<SyncFence>,
        in_fence: Option<SyncFence>,
        quota_wait: Vec<Arc<FenceLeaf>>,
    },
}

impl PendingWait {
    pub(crate) fn is_ready(&self) -> bool {
        match self {
            PendingWait::Wait(fence) | PendingWait::GemClose(fence) => fence.is_signaled(),
            PendingWait::Execbuffer {
                fences,
                quota_wait,
                ..
            } => {
                fences.iter().all(SyncFence::is_signaled)
                    && (quota_wait.is_empty() || quota_wait.iter().any(|f| f.is_signaled()))
            }
        }
    }
}

struct InSyncobj {
    syncobj: Arc<Syncobj>,
    reset: bool,
}

struct OutSyncobj {
    syncobj: Arc<Syncobj>,
    point: u64,
}

pub(crate) fn execbuffer<T>(
    device: &mut dyn RenderDevice,
    quota: &mut GpuQuota,
    bucket: QuotaBucket,
    handle: &mut RenderHandle<T>,
    mut data: virtgpu::VirtgpuExecbuffer<'_>,
    in_fence: Option<SyncFence>,
    pending_wait: &mut Option<PendingWait>,
) -> Result<usize> {
    let decoded = virtgpu_decode::validate_execbuffer(
        device.features().three_d,
        handle.context.is_some(),
        handle.num_rings,
        in_fence.is_some(),
        &data,
    )?;
    let ctx_id = handle.context.ok_or(Error::new(EINVAL))?;
    let ring_idx = decoded.ring_idx;
    let mut waits = Vec::new();
    let mut in_objs = Vec::new();
    let mut out_objs = Vec::new();
    if data.num_in_syncobjs() != 0 || data.num_out_syncobjs() != 0 {
        for desc in data.in_syncobjs() {
            let syncobj = handle.syncobjs.get(desc.handle)?;
            waits.push(syncobj.find_fence(desc.point)?);
            in_objs.push(InSyncobj {
                syncobj,
                reset: desc.flags & virtgpu::VIRTGPU_EXECBUF_SYNCOBJ_RESET != 0,
            });
        }
        for desc in data.out_syncobjs() {
            let syncobj = handle.syncobjs.get(desc.handle)?;
            if !syncobj.can_attach(desc.point) {
                return Err(Error::new(ENOMEM));
            }
            out_objs.push(OutSyncobj {
                syncobj,
                point: desc.point,
            });
        }
    }
    for &bo_handle in data.bo_handles() {
        if bo_handle == 0 || !handle.known_resources.contains(&bo_handle) {
            return Err(Error::new(ENOENT));
        }
    }
    let want_fence_fd = decoded.want_fence_fd;
    if want_fence_fd && handle.pending_fences.len() >= MAX_PENDING_FENCES_PER_HANDLE {
        return Err(Error::new(ENOMEM));
    }
    waits.extend(in_fence.iter().cloned());
    if !waits.iter().all(SyncFence::is_signaled) {
        if handle.pending_waits.len() >= MAX_PENDING_EXECBUF_WAITS_PER_HANDLE {
            return Err(Error::new(ENOMEM));
        }
        *pending_wait = Some(PendingWait::Execbuffer {
            fences: waits,
            in_fence,
            quota_wait: Vec::new(),
        });
        return Ok(0);
    }

    let quota_wait = quota.submit_blocking_fences(bucket, &mut handle.client_in_flight);
    if !quota_wait.is_empty() {
        if handle.pending_waits.len() >= MAX_PENDING_EXECBUF_WAITS_PER_HANDLE {
            return Err(Error::new(ENOMEM));
        }
        *pending_wait = Some(PendingWait::Execbuffer {
            fences: Vec::new(),
            in_fence,
            quota_wait,
        });
        return Ok(0);
    }

    let leaf = device.submit_3d(ctx_id, ring_idx, data.command())?;
    quota.record_submit(bucket, &mut handle.client_in_flight, leaf.clone());
    let fence = SyncFence::from_leaf(leaf);
    for in_obj in in_objs.iter().filter(|in_obj| in_obj.reset) {
        in_obj.syncobj.reset();
    }
    for out_obj in &out_objs {
        out_obj.syncobj.attach_fence(out_obj.point, fence.clone())?;
    }
    for &bo_handle in data.bo_handles() {
        handle.resource_fences.insert(bo_handle, fence.clone());
    }
    handle.last_fence = Some(fence.clone());
    if want_fence_fd {
        let fence_handle = handle.alloc_pending_fence(fence);
        data.set_fence_fd(fence_handle);
    }
    Ok(0)
}

pub(crate) fn wait<T>(
    handle: &RenderHandle<T>,
    data: virtgpu::VirtgpuWait<'_>,
    pending_wait: &mut Option<PendingWait>,
) -> Result<usize> {
    let (res_handle, nowait) = virtgpu_decode::validate_wait(&data)?;
    if !handle.known_resources.contains(&res_handle) {
        return Err(Error::new(ENOENT));
    }
    let Some(fence) = handle.resource_fences.get(&res_handle) else {
        return Ok(0);
    };
    if fence.is_signaled() {
        return Ok(0);
    }
    if nowait {
        return Err(Error::new(EBUSY));
    }
    *pending_wait = Some(PendingWait::Wait(fence.clone()));
    Ok(0)
}

pub(crate) fn dup_fence<T: GraphicsAdapter>(
    handle: &mut RenderHandle<T>,
    buf: &[u8],
) -> Result<ResourceOpenResult<GraphicsResource<T>>> {
    let fence_handle = virtgpu_decode::decode_fence_dup(buf)?;
    let fence = i32::try_from(fence_handle)
        .ok()
        .and_then(|id| handle.pending_fences.remove(&id))
        .ok_or(Error::new(ENOENT))?;
    Ok(ResourceOpenResult::ThisScheme {
        data: GraphicsResource::SyncFile(SyncFile::new(b"virtio_gpu", fence)),
        flags: NewFdFlags::empty(),
    })
}
