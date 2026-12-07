// SPDX-License-Identifier: GPL-2.0-only
use std::cmp;

use drm_sys::{
    DRM_CAP_DUMB_BUFFER, DRM_CAP_PRIME, DRM_CAP_SYNCOBJ, DRM_CAP_SYNCOBJ_TIMELINE,
    DRM_CAP_TIMESTAMP_MONOTONIC, DRM_PRIME_CAP_EXPORT, DRM_PRIME_CAP_IMPORT,
};
use redox_ioctl::sync::{
    self, DRM_SYNCOBJ_CREATE_SIGNALED, DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE,
    DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE, DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE,
    DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE, DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED,
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE,
    DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE, DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT, DrmSyncobjArray,
    DrmSyncobjCreate, DrmSyncobjDestroy, DrmSyncobjEventfd, DrmSyncobjHandle, DrmSyncobjQuery,
    DrmSyncobjTimelineSignal, DrmSyncobjTimelineWait, DrmSyncobjTransfer, DrmSyncobjWait,
    SYNC_MAX_FENCES, SYNCOBJ_MAX_HANDLES, SyncFileInfo, SyncSetDeadline,
};
use redox_ioctl::{drm, virtgpu};
use syscall::{EACCES, EEXIST, EINVAL, ENOENT, ENOSYS, Error, Result};

pub const MAX_CAPSET_ID: u64 = 63;
pub const MAX_RINGS: u64 = 64;

pub const BLOB_OFFSET_SHIFT: u32 = 40;
pub const BLOB_OFFSET_MASK: u64 = (1u64 << BLOB_OFFSET_SHIFT) - 1;
pub const MAX_BLOB_SLOT: u32 = (1u32 << 23) - 1;
pub const MAX_BLOBS_PER_HANDLE: usize = 4096;
pub const MAX_PRIME_EXPORTS_PER_HANDLE: usize = 4096;
pub const MAX_BLOB_CMD_SIZE: usize = 64 * 1024;

pub const PRIME_WIRE_RDWR: u32 = 1 << 0;
pub const PRIME_WIRE_CLOEXEC: u32 = 1 << 1;
pub const PRIME_WIRE_ALLOWED: u32 = PRIME_WIRE_RDWR | PRIME_WIRE_CLOEXEC;

const ALLOWED_BLOB_FLAGS: u32 = virtgpu::VIRTGPU_BLOB_FLAG_USE_MAPPABLE
    | virtgpu::VIRTGPU_BLOB_FLAG_USE_SHAREABLE
    | virtgpu::VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderFeatures {
    pub three_d: bool,
    pub resource_blob: bool,
    pub context_init: bool,
    pub host_visible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedContextInit {
    pub capset_id: u32,
    pub num_rings: u32,
    pub name: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedCreateBlob {
    pub blob_mem: u32,
    pub blob_flags: u32,
    pub blob_hints: u32,
    pub aligned_size: u64,
    pub blob_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedMmap {
    pub slot: u32,
    pub in_blob: u64,
    pub aligned_len: usize,
    pub end: u64,
    pub pages: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedExecbuf {
    pub flags: u32,
    pub ring_idx: Option<u8>,
    pub want_fence_fd: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedSyncobjTransfer {
    pub src_handle: u32,
    pub dst_handle: u32,
    pub src_point: u64,
    pub dst_point: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedSyncobjDup {
    pub obj_handle: u32,
    pub export_sync_file: bool,
    pub is_timeline: bool,
    pub point: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedSyncobjFdToHandle {
    pub handle: u32,
    pub import_sync_file: bool,
    pub is_timeline: bool,
    pub point: u64,
}

pub fn unknown_render_cmd_error(cmd: u64) -> Error {
    match cmd {
        0x00..=0x3F | 0xA0..=0xFF => Error::new(EACCES),
        _ => Error::new(EINVAL),
    }
}

pub fn decode_render_get_cap(mut data: drm::DrmGetCap<'_>) -> Result<usize> {
    let cap: u32 = data
        .capability()
        .try_into()
        .map_err(|_| Error::new(EINVAL))?;
    let value = match cap {
        DRM_CAP_DUMB_BUFFER => 0,
        DRM_CAP_PRIME => u64::from(DRM_PRIME_CAP_IMPORT | DRM_PRIME_CAP_EXPORT),
        DRM_CAP_TIMESTAMP_MONOTONIC => 1,
        DRM_CAP_SYNCOBJ => 1,
        DRM_CAP_SYNCOBJ_TIMELINE => 1,
        _ => return Err(Error::new(EINVAL)),
    };
    data.set_value(value);
    Ok(0)
}

pub fn decode_getparam(features: RenderFeatures, capset_ids: u64, param: u64) -> Result<i32> {
    Ok(match param {
        virtgpu::VIRTGPU_PARAM_3D_FEATURES => features.three_d.into(),
        virtgpu::VIRTGPU_PARAM_CAPSET_QUERY_FIX => 1,
        virtgpu::VIRTGPU_PARAM_RESOURCE_BLOB => features.resource_blob.into(),
        virtgpu::VIRTGPU_PARAM_HOST_VISIBLE => features.host_visible.into(),
        virtgpu::VIRTGPU_PARAM_CROSS_DEVICE => 0,
        virtgpu::VIRTGPU_PARAM_CONTEXT_INIT => features.context_init.into(),
        virtgpu::VIRTGPU_PARAM_SUPPORTED_CAPSET_IDs => capset_ids as i32,
        virtgpu::VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME => features.context_init.into(),
        virtgpu::VIRTGPU_PARAM_BLOB_ALIGNMENT => return Err(Error::new(ENOENT)),
        _ => return Err(Error::new(EINVAL)),
    })
}

pub fn decode_get_caps<'a>(
    capset_ids: u64,
    capset_lookup: impl FnOnce(u32, u32) -> Option<&'a [u8]>,
    mut data: virtgpu::VirtgpuGetCaps<'_>,
) -> Result<usize> {
    if capset_ids == 0 {
        return Err(Error::new(ENOSYS));
    }
    let size = data.size();
    if size == 0 {
        return Err(Error::new(EINVAL));
    }
    let capset = capset_lookup(data.cap_set_id(), data.cap_set_ver()).ok_or(Error::new(EINVAL))?;
    let len = cmp::min(size as usize, capset.len());
    data.addr_mut()[..len].copy_from_slice(&capset[..len]);
    Ok(0)
}

pub fn decode_context_init(
    features: RenderFeatures,
    capset_ids: u64,
    has_context: bool,
    data: virtgpu::VirtgpuContextInit<'_>,
) -> Result<DecodedContextInit> {
    let invalid = || Error::new(EINVAL);
    if !(features.three_d && features.context_init)
        || data.num_params() > virtgpu::CONTEXT_INIT_MAX_PARAMS
    {
        return Err(invalid());
    }
    if has_context {
        return Err(Error::new(EEXIST));
    }
    let (mut capset_id, mut num_rings, mut ring_mask, mut named) = (None, None, None, false);
    for param in data.params() {
        match param.param {
            virtgpu::VIRTGPU_CONTEXT_PARAM_CAPSET_ID => {
                if capset_id.is_some()
                    || param.value > MAX_CAPSET_ID
                    || capset_ids & (1 << param.value) == 0
                {
                    return Err(invalid());
                }
                capset_id = Some(param.value as u32);
            }
            virtgpu::VIRTGPU_CONTEXT_PARAM_NUM_RINGS => {
                if num_rings.is_some() || param.value > MAX_RINGS {
                    return Err(invalid());
                }
                num_rings = Some(param.value);
            }
            virtgpu::VIRTGPU_CONTEXT_PARAM_POLL_RINGS_MASK => {
                if ring_mask.is_some() || param.value != 0 {
                    return Err(invalid());
                }
                ring_mask = Some(param.value);
            }
            virtgpu::VIRTGPU_CONTEXT_PARAM_DEBUG_NAME => {
                if named {
                    return Err(invalid());
                }
                named = true;
            }
            _ => return Err(invalid()),
        }
    }
    let name: Vec<u8> = data
        .name()
        .iter()
        .take_while(|&&byte| byte != 0)
        .map(|&byte| {
            if byte.is_ascii_graphic() || byte == b' ' {
                byte
            } else {
                b'?'
            }
        })
        .collect();
    Ok(DecodedContextInit {
        capset_id: capset_id.unwrap_or(0),
        num_rings: num_rings.unwrap_or(0) as u32,
        name,
    })
}

pub fn decode_gem_close(data: &virtgpu::GemClose<'_>) -> Result<u32> {
    if data.pad() != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(data.handle())
}

pub fn decode_create_blob(
    features: RenderFeatures,
    has_context: bool,
    page_size: usize,
    data: &virtgpu::VirtgpuResourceCreateBlob<'_>,
) -> Result<DecodedCreateBlob> {
    assert!(page_size > 0 && page_size.is_power_of_two());
    if !features.resource_blob {
        return Err(Error::new(EINVAL));
    }
    if data.pad() != 0 || data.pad2() != 0 {
        return Err(Error::new(EINVAL));
    }
    let blob_mem = data.blob_mem();
    let blob_flags = data.blob_flags();
    let blob_hints = data.blob_hints();
    if blob_flags & !ALLOWED_BLOB_FLAGS != 0 {
        return Err(Error::new(EINVAL));
    }
    if blob_flags & virtgpu::VIRTGPU_BLOB_FLAG_USE_CROSS_DEVICE != 0 {
        return Err(Error::new(EINVAL));
    }
    if blob_hints & !virtgpu::DRM_VIRTGPU_BLOB_FLAG_HINT_DEFER_MAPPING != 0 {
        return Err(Error::new(EINVAL));
    }
    if blob_mem != virtgpu::VIRTGPU_BLOB_MEM_HOST3D {
        return Err(Error::new(EINVAL));
    }
    if !features.three_d {
        return Err(Error::new(EINVAL));
    }
    if blob_flags & virtgpu::VIRTGPU_BLOB_FLAG_USE_MAPPABLE != 0 && !features.host_visible {
        return Err(Error::new(EINVAL));
    }
    if !has_context {
        return Err(Error::new(EINVAL));
    }
    let req_size = data.size();
    if req_size == 0 {
        return Err(Error::new(EINVAL));
    }
    let aligned_size = req_size
        .checked_next_multiple_of(page_size as u64)
        .ok_or(Error::new(EINVAL))?;
    if aligned_size > BLOB_OFFSET_MASK + 1 || usize::try_from(aligned_size).is_err() {
        return Err(Error::new(EINVAL));
    }
    if data.cmd().len() > MAX_BLOB_CMD_SIZE {
        return Err(Error::new(EINVAL));
    }
    Ok(DecodedCreateBlob {
        blob_mem,
        blob_flags,
        blob_hints,
        aligned_size,
        blob_id: data.blob_id(),
    })
}

pub fn decode_mmap_bounds(offset: u64, size: usize, page_size: usize) -> Result<DecodedMmap> {
    assert!(page_size > 0 && page_size.is_power_of_two());
    if offset & (1u64 << 63) != 0 || size == 0 {
        return Err(Error::new(EINVAL));
    }
    let slot = (offset >> BLOB_OFFSET_SHIFT) as u32;
    let in_blob = offset & BLOB_OFFSET_MASK;
    if in_blob % page_size as u64 != 0 {
        return Err(Error::new(EINVAL));
    }
    let aligned_len = size
        .checked_next_multiple_of(page_size)
        .ok_or(Error::new(EINVAL))?;
    let end = in_blob
        .checked_add(aligned_len as u64)
        .ok_or(Error::new(EINVAL))?;
    let pages = aligned_len / page_size;
    Ok(DecodedMmap {
        slot,
        in_blob,
        aligned_len,
        end,
        pages,
    })
}

pub fn decode_prime_fd_to_handle(payload: &[u8]) -> Result<()> {
    if payload.len() != 4 {
        return Err(Error::new(EINVAL));
    }
    let flags = u32::from_ne_bytes(payload.try_into().unwrap());
    if flags != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

pub fn decode_prime_handle_to_fd_dup(buf: &[u8]) -> Result<(u32, bool)> {
    if buf.len() != 16 {
        return Err(Error::new(EINVAL));
    }
    let cmd = u64::from_ne_bytes(buf[0..8].try_into().unwrap());
    if cmd != drm::PRIME_HANDLE_TO_FD {
        return Err(Error::new(EINVAL));
    }
    let bo_handle = u32::from_ne_bytes(buf[8..12].try_into().unwrap());
    let wire_flags = u32::from_ne_bytes(buf[12..16].try_into().unwrap());
    if wire_flags & !PRIME_WIRE_ALLOWED != 0 {
        return Err(Error::new(EINVAL));
    }
    let writable = (wire_flags & PRIME_WIRE_RDWR) != 0;
    Ok((bo_handle, writable))
}

pub fn decode_fence_dup(buf: &[u8]) -> Result<u32> {
    if buf.len() != 16 {
        return Err(Error::new(EINVAL));
    }
    let cmd = u64::from_ne_bytes(buf[0..8].try_into().unwrap());
    let fence_handle = u32::from_ne_bytes(buf[8..12].try_into().unwrap());
    let flags = u32::from_ne_bytes(buf[12..16].try_into().unwrap());
    if cmd != virtgpu::FENCE_DUP_EXECBUFFER || flags != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(fence_handle)
}

pub fn validate_execbuffer(
    three_d: bool,
    has_context: bool,
    num_rings: u32,
    has_in_fence: bool,
    data: &virtgpu::VirtgpuExecbuffer<'_>,
) -> Result<DecodedExecbuf> {
    if !three_d {
        return Err(Error::new(ENOSYS));
    }
    if !has_context {
        return Err(Error::new(EINVAL));
    }
    let flags = data.flags();
    if flags & !virtgpu::VIRTGPU_EXECBUF_FLAGS != 0 {
        return Err(Error::new(EINVAL));
    }
    if ((flags & virtgpu::VIRTGPU_EXECBUF_FENCE_FD_IN) != 0) != has_in_fence {
        return Err(Error::new(EINVAL));
    }
    let ring_idx = if (flags & virtgpu::VIRTGPU_EXECBUF_RING_IDX) != 0 {
        if num_rings == 0 || data.ring_idx() >= num_rings {
            return Err(Error::new(EINVAL));
        }
        Some(data.ring_idx() as u8)
    } else {
        None
    };
    if data.num_in_syncobjs() != 0 || data.num_out_syncobjs() != 0 {
        if data.syncobj_stride() != size_of::<virtgpu::drm_virtgpu_execbuffer_syncobj>() as u32
            || data.num_in_syncobjs() > virtgpu::EXECBUF_MAX_SYNCOBJS
            || data.num_out_syncobjs() > virtgpu::EXECBUF_MAX_SYNCOBJS
        {
            return Err(Error::new(EINVAL));
        }
        for desc in data.in_syncobjs() {
            if desc.flags & !virtgpu::VIRTGPU_EXECBUF_SYNCOBJ_FLAGS != 0 {
                return Err(Error::new(EINVAL));
            }
        }
        for desc in data.out_syncobjs() {
            if desc.flags != 0 {
                return Err(Error::new(EINVAL));
            }
        }
    }
    if data.size() > virtgpu::EXECBUF_MAX_CMD_SIZE
        || data.num_bo_handles() > virtgpu::EXECBUF_MAX_BO_HANDLES
    {
        return Err(Error::new(EINVAL));
    }
    let want_fence_fd = (flags & virtgpu::VIRTGPU_EXECBUF_FENCE_FD_OUT) != 0;
    Ok(DecodedExecbuf {
        flags,
        ring_idx,
        want_fence_fd,
    })
}

pub fn validate_wait(data: &virtgpu::VirtgpuWait<'_>) -> Result<(u32, bool)> {
    if data.flags() & !virtgpu::VIRTGPU_WAIT_NOWAIT != 0 {
        return Err(Error::new(EINVAL));
    }
    let res_handle = data.handle();
    if res_handle == 0 {
        return Err(Error::new(ENOENT));
    }
    let nowait = (data.flags() & virtgpu::VIRTGPU_WAIT_NOWAIT) != 0;
    Ok((res_handle, nowait))
}

pub fn validate_syncobj_create(data: &DrmSyncobjCreate<'_>) -> Result<bool> {
    let flags = data.flags();
    if flags & !DRM_SYNCOBJ_CREATE_SIGNALED != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(flags & DRM_SYNCOBJ_CREATE_SIGNALED != 0)
}

pub fn validate_syncobj_destroy(data: &DrmSyncobjDestroy<'_>) -> Result<u32> {
    if data.pad() != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(data.handle())
}

pub fn validate_syncobj_array(data: &DrmSyncobjArray<'_>) -> Result<()> {
    if data.pad() != 0 || data.count_handles() > SYNCOBJ_MAX_HANDLES {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

pub fn validate_syncobj_query(data: &DrmSyncobjQuery<'_>) -> Result<bool> {
    let flags = data.flags();
    if flags & !DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED != 0
        || data.count_handles() > SYNCOBJ_MAX_HANDLES
    {
        return Err(Error::new(EINVAL));
    }
    Ok(flags & DRM_SYNCOBJ_QUERY_FLAGS_LAST_SUBMITTED != 0)
}

pub fn validate_syncobj_timeline_signal(data: &DrmSyncobjTimelineSignal<'_>) -> Result<()> {
    if data.flags() != 0 || data.count_handles() > SYNCOBJ_MAX_HANDLES {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

pub fn validate_syncobj_transfer(data: &DrmSyncobjTransfer<'_>) -> Result<DecodedSyncobjTransfer> {
    let allowed = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE;
    if data.pad() != 0 || data.flags() & !allowed != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(DecodedSyncobjTransfer {
        src_handle: data.src_handle(),
        dst_handle: data.dst_handle(),
        src_point: data.src_point(),
        dst_point: data.dst_point(),
    })
}

pub fn validate_syncobj_wait(data: &DrmSyncobjWait<'_>) -> Result<()> {
    let allowed = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL
        | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT
        | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE
        | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE;
    if data.pad() != 0 || data.flags() & !allowed != 0 || data.count_handles() > SYNCOBJ_MAX_HANDLES
    {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

pub fn validate_syncobj_timeline_wait(data: &DrmSyncobjTimelineWait<'_>) -> Result<()> {
    let allowed = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL
        | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT
        | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE
        | DRM_SYNCOBJ_WAIT_FLAGS_WAIT_DEADLINE;
    if data.pad() != 0 || data.flags() & !allowed != 0 || data.count_handles() > SYNCOBJ_MAX_HANDLES
    {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

pub fn validate_syncobj_eventfd(data: &DrmSyncobjEventfd<'_>) -> Result<u32> {
    let allowed = DRM_SYNCOBJ_WAIT_FLAGS_WAIT_AVAILABLE;
    if data.pad() != 0 || data.flags() & !allowed != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(data.handle())
}

pub fn decode_syncobj_handle_to_fd_dup(buf: &[u8]) -> Result<DecodedSyncobjDup> {
    let Some((obj_handle, flags, point)) = sync::decode_handle_to_fd_dup(buf) else {
        return Err(Error::new(EINVAL));
    };
    let allowed =
        DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE | DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE;
    if flags & !allowed != 0 {
        return Err(Error::new(EINVAL));
    }
    let export_sync_file = flags & DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_EXPORT_SYNC_FILE != 0;
    let is_timeline = flags & DRM_SYNCOBJ_HANDLE_TO_FD_FLAGS_TIMELINE != 0;
    if is_timeline && !export_sync_file {
        return Err(Error::new(EINVAL));
    }
    if !is_timeline && point != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(DecodedSyncobjDup {
        obj_handle,
        export_sync_file,
        is_timeline,
        point,
    })
}

pub fn validate_syncobj_fd_to_handle(
    data: &DrmSyncobjHandle<'_>,
) -> Result<DecodedSyncobjFdToHandle> {
    let flags = data.flags();
    let allowed =
        DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE | DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE;
    if data.pad() != 0 || flags & !allowed != 0 {
        return Err(Error::new(EINVAL));
    }
    let import_sync_file = flags & DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_IMPORT_SYNC_FILE != 0;
    let is_timeline = flags & DRM_SYNCOBJ_FD_TO_HANDLE_FLAGS_TIMELINE != 0;
    if is_timeline && !import_sync_file {
        return Err(Error::new(EINVAL));
    }
    if !is_timeline && data.point() != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(DecodedSyncobjFdToHandle {
        handle: data.handle(),
        import_sync_file,
        is_timeline,
        point: data.point(),
    })
}

pub fn validate_sync_file_info(actual_fences: u32, data: &SyncFileInfo<'_>) -> Result<u32> {
    if data.flags() != 0 || data.pad() != 0 || data.num_fences() > SYNC_MAX_FENCES {
        return Err(Error::new(EINVAL));
    }
    let requested = data.num_fences();
    if requested > 0 && requested < actual_fences {
        return Err(Error::new(EINVAL));
    }
    Ok(requested)
}

pub fn validate_sync_set_deadline(data: &SyncSetDeadline<'_>) -> Result<()> {
    if data.pad() != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(())
}

pub fn decode_sync_merge_call(payload: &[u8]) -> Result<[u8; 32]> {
    let Some((name, flags, pad)) = sync::decode_sync_merge_call(payload) else {
        return Err(Error::new(EINVAL));
    };
    if flags != 0 || pad != 0 {
        return Err(Error::new(EINVAL));
    }
    Ok(name)
}
