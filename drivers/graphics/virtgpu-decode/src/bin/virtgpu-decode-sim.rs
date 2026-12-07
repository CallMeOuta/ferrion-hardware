// SPDX-License-Identifier: GPL-2.0-only
use drm_sys::{
    DRM_CAP_DUMB_BUFFER, DRM_CAP_PRIME, DRM_CAP_SYNCOBJ, DRM_CAP_SYNCOBJ_TIMELINE,
    DRM_CAP_TIMESTAMP_MONOTONIC,
};
use redox_ioctl::{drm, sync, virtgpu};
use syscall::{EACCES, EEXIST, EINVAL, ENOENT, ENOSYS};
use virtgpu_decode::{
    BLOB_OFFSET_SHIFT, MAX_BLOB_CMD_SIZE, MAX_CAPSET_ID, MAX_RINGS, PRIME_WIRE_RDWR,
    RenderFeatures, decode_context_init, decode_create_blob, decode_fence_dup, decode_gem_close,
    decode_get_caps, decode_getparam, decode_mmap_bounds, decode_prime_fd_to_handle,
    decode_prime_handle_to_fd_dup, decode_render_get_cap, decode_sync_merge_call,
    decode_syncobj_handle_to_fd_dup, unknown_render_cmd_error, validate_execbuffer,
    validate_sync_file_info, validate_sync_set_deadline, validate_syncobj_array,
    validate_syncobj_create, validate_syncobj_destroy, validate_syncobj_eventfd,
    validate_syncobj_fd_to_handle, validate_syncobj_query, validate_syncobj_timeline_signal,
    validate_syncobj_timeline_wait, validate_syncobj_transfer, validate_syncobj_wait,
    validate_wait,
};

const SEED: u64 = 0x5647_5055_4445_4331;
const MAX_SIM_CASES: usize = 100_000;
const MAX_PAYLOAD_BYTES: usize = 2048;
const PAGE_SIZE: usize = 4096;
const SIM_CAPSET_IDS: u64 = (1 << 1) | (1 << 2) | (1 << 4);
const SIM_CAPSET_BYTES: [u8; 160] = [0x5a; 160];

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        assert!(bound > 0);
        (self.next_u64() as usize) % bound
    }

    fn fill_adversarial(&mut self, buf: &mut [u8]) {
        const INTERESTING_U32: [u32; 16] = [
            0,
            1,
            2,
            4,
            16,
            63,
            64,
            65,
            1024,
            1025,
            4096,
            65536,
            65537,
            0x7fff_ffff,
            0x8000_0000,
            u32::MAX,
        ];
        let mode = self.next_usize(4);
        match mode {
            0 => {
                for chunk in buf.chunks_mut(8) {
                    let v = self.next_u64().to_ne_bytes();
                    chunk.copy_from_slice(&v[..chunk.len()]);
                }
            }
            1 => {
                for chunk in buf.chunks_mut(4) {
                    let v = INTERESTING_U32[self.next_usize(INTERESTING_U32.len())].to_ne_bytes();
                    chunk.copy_from_slice(&v[..chunk.len()]);
                }
            }
            2 => {
                buf.fill(0);
                let mutations = 1 + self.next_usize(8);
                for _ in 0..mutations {
                    if !buf.is_empty() {
                        let pos = self.next_usize(buf.len());
                        buf[pos] = self.next_u64() as u8;
                    }
                }
            }
            _ => {
                buf.fill(0xff);
                let mutations = 1 + self.next_usize(8);
                for _ in 0..mutations {
                    if !buf.is_empty() {
                        let pos = self.next_usize(buf.len());
                        buf[pos] = self.next_u64() as u8;
                    }
                }
            }
        }
    }
}

fn full_features() -> RenderFeatures {
    RenderFeatures {
        three_d: true,
        resource_blob: true,
        context_init: true,
        host_visible: true,
    }
}

fn check_explicit_cases() {
    for cmd in 0x00u64..=0x3f {
        assert_eq!(unknown_render_cmd_error(cmd).errno, EACCES);
    }
    for cmd in 0xa0u64..=0xff {
        assert_eq!(unknown_render_cmd_error(cmd).errno, EACCES);
    }
    for cmd in [0x40u64, 0x55, 0x9f, 0x100, u64::MAX] {
        assert_eq!(unknown_render_cmd_error(cmd).errno, EINVAL);
    }

    for cap in [
        DRM_CAP_DUMB_BUFFER,
        DRM_CAP_PRIME,
        DRM_CAP_TIMESTAMP_MONOTONIC,
        DRM_CAP_SYNCOBJ,
        DRM_CAP_SYNCOBJ_TIMELINE,
    ] {
        let mut raw = [0u8; 16];
        raw[0..8].copy_from_slice(&u64::from(cap).to_ne_bytes());
        assert_eq!(
            drm::DrmGetCap::with(&mut raw, decode_render_get_cap).unwrap(),
            0
        );
    }
    let mut bad_cap = [0u8; 16];
    bad_cap[0..8].copy_from_slice(&0xffff_ffff_ffff_ffffu64.to_ne_bytes());
    assert_eq!(
        drm::DrmGetCap::with(&mut bad_cap, decode_render_get_cap)
            .unwrap_err()
            .errno,
        EINVAL
    );

    let feats = full_features();
    assert_eq!(
        decode_getparam(feats, SIM_CAPSET_IDS, virtgpu::VIRTGPU_PARAM_3D_FEATURES).unwrap(),
        1
    );
    assert_eq!(
        decode_getparam(feats, SIM_CAPSET_IDS, virtgpu::VIRTGPU_PARAM_BLOB_ALIGNMENT)
            .unwrap_err()
            .errno,
        ENOENT
    );
    assert_eq!(
        decode_getparam(feats, SIM_CAPSET_IDS, 9999)
            .unwrap_err()
            .errno,
        EINVAL
    );

    let mut caps_buf = vec![0u8; 16 + 32];
    caps_buf[0..4].copy_from_slice(&4u32.to_ne_bytes());
    caps_buf[4..8].copy_from_slice(&0u32.to_ne_bytes());
    caps_buf[8..12].copy_from_slice(&32u32.to_ne_bytes());
    assert_eq!(
        virtgpu::VirtgpuGetCaps::with(&mut caps_buf, |d| {
            decode_get_caps(SIM_CAPSET_IDS, |id, _| (id == 4).then_some(&SIM_CAPSET_BYTES[..]), d)
        })
        .unwrap(),
        0
    );
    assert_eq!(&caps_buf[16..48], &SIM_CAPSET_BYTES[..32]);
    assert_eq!(
        virtgpu::VirtgpuGetCaps::with(&mut caps_buf, |d| {
            decode_get_caps(0, |_, _| Some(&SIM_CAPSET_BYTES[..]), d)
        })
        .unwrap_err()
        .errno,
        ENOSYS
    );

    let valid_ctx = virtgpu::VirtgpuContextInit::wire(
        0,
        &[
            virtgpu::drm_virtgpu_context_set_param {
                param: virtgpu::VIRTGPU_CONTEXT_PARAM_CAPSET_ID,
                value: 4,
            },
            virtgpu::drm_virtgpu_context_set_param {
                param: virtgpu::VIRTGPU_CONTEXT_PARAM_NUM_RINGS,
                value: 64,
            },
            virtgpu::drm_virtgpu_context_set_param {
                param: virtgpu::VIRTGPU_CONTEXT_PARAM_DEBUG_NAME,
                value: 0,
            },
        ],
        b"probe\x01\x7fok\0ignored",
    );
    let mut got_ctx = None;
    virtgpu::VirtgpuContextInit::with(&valid_ctx, |d| {
        got_ctx = Some(decode_context_init(feats, SIM_CAPSET_IDS, false, d)?);
        Ok(0)
    })
    .unwrap();
    let got_ctx = got_ctx.unwrap();
    assert_eq!(got_ctx.capset_id, 4);
    assert_eq!(got_ctx.num_rings, 64);
    assert_eq!(got_ctx.name, b"probe??ok");
    assert_eq!(
        virtgpu::VirtgpuContextInit::with(&valid_ctx, |d| {
            decode_context_init(feats, SIM_CAPSET_IDS, true, d).map(|_| 0)
        })
        .unwrap_err()
        .errno,
        EEXIST
    );

    assert_eq!(
        decode_mmap_bounds(1u64 << 63, PAGE_SIZE, PAGE_SIZE)
            .unwrap_err()
            .errno,
        EINVAL
    );
    assert_eq!(
        decode_mmap_bounds(1u64 << BLOB_OFFSET_SHIFT, 0, PAGE_SIZE)
            .unwrap_err()
            .errno,
        EINVAL
    );
    assert_eq!(
        decode_mmap_bounds((1u64 << BLOB_OFFSET_SHIFT) + 1, PAGE_SIZE, PAGE_SIZE)
            .unwrap_err()
            .errno,
        EINVAL
    );
    assert_eq!(
        decode_mmap_bounds(1u64 << BLOB_OFFSET_SHIFT, usize::MAX, PAGE_SIZE)
            .unwrap_err()
            .errno,
        EINVAL
    );
    let m = decode_mmap_bounds(3u64 << BLOB_OFFSET_SHIFT, PAGE_SIZE * 2, PAGE_SIZE).unwrap();
    assert_eq!(m.slot, 3);
    assert_eq!(m.pages, 2);

    assert_eq!(decode_prime_fd_to_handle(&0u32.to_ne_bytes()).unwrap(), ());
    assert_eq!(
        decode_prime_fd_to_handle(&1u32.to_ne_bytes())
            .unwrap_err()
            .errno,
        EINVAL
    );
    let mut pdup = [0u8; 16];
    pdup[0..8].copy_from_slice(&drm::PRIME_HANDLE_TO_FD.to_ne_bytes());
    pdup[8..12].copy_from_slice(&7u32.to_ne_bytes());
    pdup[12..16].copy_from_slice(&PRIME_WIRE_RDWR.to_ne_bytes());
    assert_eq!(decode_prime_handle_to_fd_dup(&pdup).unwrap(), (7, true));
    pdup[12..16].copy_from_slice(&0xffffu32.to_ne_bytes());
    assert_eq!(
        decode_prime_handle_to_fd_dup(&pdup).unwrap_err().errno,
        EINVAL
    );

    let mut fdup = [0u8; 16];
    fdup[0..8].copy_from_slice(&virtgpu::FENCE_DUP_EXECBUFFER.to_ne_bytes());
    fdup[8..12].copy_from_slice(&9u32.to_ne_bytes());
    assert_eq!(decode_fence_dup(&fdup).unwrap(), 9);
    fdup[12..16].copy_from_slice(&1u32.to_ne_bytes());
    assert_eq!(decode_fence_dup(&fdup).unwrap_err().errno, EINVAL);
}

fn main() {
    check_explicit_cases();

    let mut rng = Rng(SEED);
    let mut backing = vec![0u8; MAX_PAYLOAD_BYTES + 8];
    let mut ok_count: usize = 0;
    let mut err_count: usize = 0;
    let feats = full_features();

    for case in 0..MAX_SIM_CASES {
        let target = case % 24;
        let len = if (case / 24) % 2 == 0 {
            match target {
                0 => 16,
                1 => 16,
                2 => 16 + rng.next_usize(256),
                3 => 8 + rng.next_usize(6) * 16 + rng.next_usize(96),
                4 => 8,
                5 => 48 + rng.next_usize(128),
                6 => 16,
                7 => 16,
                8 => 44 + rng.next_usize(128),
                9 => 8,
                10 => 8,
                11 => 8,
                12 => 12 + rng.next_usize(8) * 4,
                13 => 16 + rng.next_usize(8) * 12,
                14 => 16 + rng.next_usize(8) * 12,
                15 => 32,
                16 => 24 + rng.next_usize(8) * 4,
                17 => 24 + rng.next_usize(8) * 12,
                18 => 24,
                19 => 24,
                20 => 48 + rng.next_usize(8) * 80,
                21 => 16,
                22 => [0, 4, 15, 16, 20, 24, 39, 40, 41][rng.next_usize(9)],
                _ => rng.next_usize(64),
            }
        } else {
            match rng.next_usize(5) {
                0 => rng.next_usize(65),
                1 => rng.next_usize(257),
                _ => rng.next_usize(MAX_PAYLOAD_BYTES + 1),
            }
        };
        let align_off = rng.next_usize(8);
        let payload = &mut backing[align_off..align_off + len];
        rng.fill_adversarial(payload);

        let res: syscall::Result<usize> = match target {
            0 => drm::DrmGetCap::with(payload, decode_render_get_cap),
            1 => virtgpu::VirtgpuGetparam::with(payload, |mut d| {
                let v = decode_getparam(feats, SIM_CAPSET_IDS, d.param())?;
                d.set_value(v);
                Ok(0)
            }),
            2 => virtgpu::VirtgpuGetCaps::with(payload, |d| {
                decode_get_caps(
                    SIM_CAPSET_IDS,
                    |id, ver| (id == 4 && ver == 0).then_some(&SIM_CAPSET_BYTES[..]),
                    d,
                )
            }),
            3 => virtgpu::VirtgpuContextInit::with(payload, |d| {
                let has_ctx = (case & 1) != 0;
                let out = decode_context_init(feats, SIM_CAPSET_IDS, has_ctx, d)?;
                assert!(u64::from(out.capset_id) <= MAX_CAPSET_ID);
                assert!(u64::from(out.num_rings) <= MAX_RINGS);
                assert!(out.name.iter().all(|&b| b.is_ascii_graphic() || b == b' '));
                Ok(0)
            }),
            4 => virtgpu::GemClose::with(payload, |d| {
                let _ = decode_gem_close(&d)?;
                Ok(0)
            }),
            5 => virtgpu::VirtgpuResourceCreateBlob::with(payload, |d| {
                let out = decode_create_blob(feats, (case & 1) == 0, PAGE_SIZE, &d)?;
                assert!(out.aligned_size >= PAGE_SIZE as u64);
                assert!(out.aligned_size % PAGE_SIZE as u64 == 0);
                assert!(d.cmd().len() <= MAX_BLOB_CMD_SIZE);
                Ok(0)
            }),
            6 => virtgpu::VirtgpuMap::with(payload, |mut d| {
                d.set_offset(1u64 << BLOB_OFFSET_SHIFT);
                Ok(0)
            }),
            7 => virtgpu::VirtgpuResourceInfo::with(payload, |mut d| {
                d.set_res_handle(1);
                d.set_size(PAGE_SIZE as u32);
                d.set_blob_mem(virtgpu::VIRTGPU_BLOB_MEM_HOST3D);
                Ok(0)
            }),
            8 => virtgpu::VirtgpuExecbuffer::with(payload, |d| {
                let has_in = (case & 1) != 0;
                let rings = if (case & 2) != 0 { 64 } else { 0 };
                let out = validate_execbuffer(true, (case & 4) == 0, rings, has_in, &d)?;
                if let Some(r) = out.ring_idx {
                    assert!(u32::from(r) < rings);
                }
                Ok(0)
            }),
            9 => virtgpu::VirtgpuWait::with(payload, |d| {
                let (h, _) = validate_wait(&d)?;
                assert!(h != 0);
                Ok(0)
            }),
            10 => sync::DrmSyncobjCreate::with(payload, |d| {
                let _ = validate_syncobj_create(&d)?;
                Ok(0)
            }),
            11 => sync::DrmSyncobjDestroy::with(payload, |d| {
                let _ = validate_syncobj_destroy(&d)?;
                Ok(0)
            }),
            12 => sync::DrmSyncobjArray::with(payload, |d| {
                validate_syncobj_array(&d)?;
                Ok(0)
            }),
            13 => sync::DrmSyncobjQuery::with(payload, |d| {
                let _ = validate_syncobj_query(&d)?;
                Ok(0)
            }),
            14 => sync::DrmSyncobjTimelineSignal::with(payload, |d| {
                validate_syncobj_timeline_signal(&d)?;
                Ok(0)
            }),
            15 => sync::DrmSyncobjTransfer::with(payload, |d| {
                let _ = validate_syncobj_transfer(&d)?;
                Ok(0)
            }),
            16 => sync::DrmSyncobjWait::with(payload, |d| {
                validate_syncobj_wait(&d)?;
                Ok(0)
            }),
            17 => sync::DrmSyncobjTimelineWait::with(payload, |d| {
                validate_syncobj_timeline_wait(&d)?;
                Ok(0)
            }),
            18 => sync::DrmSyncobjEventfd::with(payload, |d| {
                let _ = validate_syncobj_eventfd(&d)?;
                Ok(0)
            }),
            19 => sync::DrmSyncobjHandle::with(payload, |d| {
                let _ = validate_syncobj_fd_to_handle(&d)?;
                Ok(0)
            }),
            20 => sync::SyncFileInfo::with(payload, |d| {
                let req = validate_sync_file_info(2, &d)?;
                assert!(req == 0 || req >= 2);
                Ok(0)
            }),
            21 => sync::SyncSetDeadline::with(payload, |d| {
                validate_sync_set_deadline(&d)?;
                Ok(0)
            }),
            22 => {
                let _ = decode_prime_fd_to_handle(payload);
                let _ = decode_prime_handle_to_fd_dup(payload);
                let _ = decode_fence_dup(payload);
                let _ = decode_syncobj_handle_to_fd_dup(payload);
                decode_sync_merge_call(payload).map(|_| 0)
            }
            _ => {
                let off = rng.next_u64();
                let sz = rng.next_u64() as usize;
                decode_mmap_bounds(off, sz, PAGE_SIZE).map(|m| {
                    assert!(m.pages > 0);
                    assert!(m.end >= m.in_blob);
                    m.pages
                })
            }
        };

        match res {
            Ok(_) => ok_count += 1,
            Err(_) => err_count += 1,
        }
    }

    assert_eq!(ok_count + err_count, MAX_SIM_CASES);
    println!(
        "virtgpu-decode-sim: ok seed={SEED:#018x} cases={MAX_SIM_CASES} ok={ok_count} err={err_count} panics=0"
    );
}
