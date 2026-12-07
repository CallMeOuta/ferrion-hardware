// SPDX-License-Identifier: GPL-2.0-only
//! The requests a render handle serves (FerrionOS): those of Linux's virtio-gpu driver that
//! Mesa's Venus driver makes, with the checks and errors of Linux v7.3's
//! `drivers/gpu/drm/virtio/virtgpu_ioctl.c`. Every count, number and name a client sends is
//! checked here before the device sees it; the wire formats are `redox_ioctl::virtgpu`'s.

use std::ffi::c_char;
use std::slice;
use std::task::Waker;

use redox_ioctl::{drm, sync, virtgpu};
use redox_scheme::CallerCtx;
use syscall::Result;

use crate::quota::GpuQuota;
use crate::render::{RenderDevice, RenderHandle};
use crate::syncobj::WaitTimer;

pub(crate) fn call_render_ioctl<T>(
    device: &mut dyn RenderDevice,
    quota: &mut GpuQuota,
    handle: &mut RenderHandle<T>,
    waker: &Waker,
    sync_timer: &WaitTimer,
    ctx: &CallerCtx,
    cmd: u64,
    payload: &mut [u8],
    in_fence: Option<crate::syncobj::SyncFence>,
    pending_wait: &mut Option<crate::submit::PendingWait>,
) -> Result<usize> {
    match cmd {
        drm::VERSION => drm::DrmVersion::with(payload, |data| version(device, data)),
        drm::GET_CAP => drm::DrmGetCap::with(payload, virtgpu_decode::decode_render_get_cap),
        virtgpu::GEM_CLOSE => virtgpu::GemClose::with(payload, |data| {
            let bo_handle = virtgpu_decode::decode_gem_close(&data)?;
            if let (Some(ctx_id), Some(res_id)) =
                (handle.context, handle.blobs.attached_res_id(bo_handle))
            {
                if let Some(fence) = handle
                    .resource_fences
                    .get(&bo_handle)
                    .filter(|fence| !fence.is_signaled())
                    .or_else(|| {
                        handle
                            .last_fence
                            .as_ref()
                            .filter(|fence| !fence.is_signaled())
                    })
                {
                    *pending_wait = Some(crate::submit::PendingWait::GemClose(fence.clone()));
                    return Ok(0);
                }
                device.detach_resource(ctx_id, res_id);
            }
            handle.blobs.gem_close(data)?;
            handle.known_resources.remove(&bo_handle);
            handle.resource_fences.remove(&bo_handle);
            Ok(0)
        }),
        virtgpu::MAP => virtgpu::VirtgpuMap::with(payload, |data| handle.blobs.map_ioctl(data)),
        virtgpu::EXECBUFFER => virtgpu::VirtgpuExecbuffer::with(payload, |data| {
            let bucket = quota.bucket_for(ctx.pid, handle.owner_uid);
            crate::submit::execbuffer(device, quota, bucket, handle, data, in_fence, pending_wait)
        }),
        virtgpu::GETPARAM => virtgpu::VirtgpuGetparam::with(payload, |mut data| {
            let value = virtgpu_decode::decode_getparam(
                device.features(),
                device.capset_ids(),
                data.param(),
            )?;
            data.set_value(value);
            Ok(0)
        }),
        virtgpu::RESOURCE_INFO => {
            virtgpu::VirtgpuResourceInfo::with(payload, |data| handle.blobs.resource_info(data))
        }
        virtgpu::WAIT => {
            virtgpu::VirtgpuWait::with(payload, |data| crate::submit::wait(handle, data, pending_wait))
        }
        virtgpu::GET_CAPS => virtgpu::VirtgpuGetCaps::with(payload, |data| {
            virtgpu_decode::decode_get_caps(
                device.capset_ids(),
                |id, ver| device.capset(id, ver),
                data,
            )
        }),
        virtgpu::RESOURCE_CREATE_BLOB => virtgpu::VirtgpuResourceCreateBlob::with(payload, |data| {
            let bucket = quota.bucket_for(ctx.pid, handle.owner_uid);
            let bo_handle =
                handle
                    .blobs
                    .create_blob(device, quota, bucket, handle.context, data)?;
            handle.known_resources.insert(bo_handle);
            Ok(0)
        }),
        virtgpu::CONTEXT_INIT => virtgpu::VirtgpuContextInit::with(payload, |data| {
            let bucket = quota.bucket_for(ctx.pid, handle.owner_uid);
            context_init(device, quota, bucket, handle, data)
        }),
        sync::SYNCOBJ_CREATE..=sync::SYNCOBJ_SIGNAL
        | sync::SYNCOBJ_TIMELINE_WAIT..=sync::SYNCOBJ_TIMELINE_SIGNAL
        | sync::SYNCOBJ_EVENTFD => {
            crate::syncobj::call_syncobj_ioctl(handle, waker, sync_timer, ctx.id, cmd, payload)
        }
        _ => Err(virtgpu_decode::unknown_render_cmd_error(cmd)),
    }
}

fn c_chars(bytes: &'static [u8]) -> &'static [c_char] {
    // c_char is one byte on every target, signed or not.
    unsafe { slice::from_raw_parts(bytes.as_ptr().cast::<c_char>(), bytes.len()) }
}

fn version(device: &dyn RenderDevice, mut data: drm::DrmVersion<'_>) -> Result<usize> {
    let (name, desc, [major, minor, patchlevel]) = device.driver_info();
    data.set_version_major(major);
    data.set_version_minor(minor);
    data.set_version_patchlevel(patchlevel);
    data.set_name(c_chars(name));
    data.set_date(c_chars(b"0"));
    data.set_desc(c_chars(desc));
    Ok(0)
}

fn context_init<T>(
    device: &mut dyn RenderDevice,
    quota: &mut GpuQuota,
    bucket: crate::quota::QuotaBucket,
    handle: &mut RenderHandle<T>,
    data: virtgpu::VirtgpuContextInit<'_>,
) -> Result<usize> {
    let decoded = virtgpu_decode::decode_context_init(
        device.features(),
        device.capset_ids(),
        handle.context.is_some(),
        data,
    )?;
    quota.acquire_context(bucket)?;
    let ctx_id = match device.create_context(decoded.capset_id, &decoded.name) {
        Ok(id) => id,
        Err(err) => {
            quota.release_context(bucket);
            return Err(err);
        }
    };
    if let Err(err) = handle.blobs.attach_unattached(device, ctx_id) {
        device.destroy_context(ctx_id);
        quota.release_context(bucket);
        return Err(err);
    }
    handle.context = Some(ctx_id);
    handle.context_bucket = Some(bucket);
    handle.num_rings = decoded.num_rings;
    Ok(0)
}
