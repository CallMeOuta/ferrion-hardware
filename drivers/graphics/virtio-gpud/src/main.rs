// SPDX-License-Identifier: GPL-2.0-only AND MIT
//! `virtio-gpu` is a virtio based graphics adapter. It can operate in 2D mode and in 3D mode.
//!
//! XXX: 3D mode will offload rendering ops to the host gpu and therefore requires a GPU with 3D support
//! on the host machine.

// Notes for the future:
//
// `virtio-gpu` 2D acceleration is just blitting. 3D acceleration has 2 kinds:
//      - virgl - OpenGL
//      - venus - Vulkan
//
// The Venus driver requires support for the following from the `virtio-gpu` kernel driver:
//     - VIRTGPU_PARAM_3D_FEATURES
//     - VIRTGPU_PARAM_CAPSET_QUERY_FIX
//     - VIRTGPU_PARAM_RESOURCE_BLOB
//     - VIRTGPU_PARAM_HOST_VISIBLE
//     - VIRTGPU_PARAM_CROSS_DEVICE
//     - VIRTGPU_PARAM_CONTEXT_INIT
//
// cc https://docs.mesa3d.org/drivers/venus.html
// cc https://docs.mesa3d.org/drivers/virgl.html

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::task::{Wake, Waker};

use driver_graphics::GraphicsAdapter;
use event::{user_data, EventQueue};
use pcid_interface::PciFunctionHandle;
use virtio_core::utils::VolatileCell;

mod blob;
mod flip;
mod render;
mod scheme;
mod submit;

struct FrameWake(File);

impl Wake for FrameWake {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        match (&self.0).write(&[1]) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => panic!("virtio-gpud: failed to wake frame dispatcher: {error}"),
        }
    }
}

const VIRTIO_GPU_F_VIRGL: u32 = 0;
const VIRTIO_GPU_F_EDID: u32 = 1;
//const VIRTIO_GPU_F_RESOURCE_UUID: u32 = 2;
const VIRTIO_GPU_F_RESOURCE_BLOB: u32 = 3;
const VIRTIO_GPU_F_CONTEXT_INIT: u32 = 4;

const VIRTIO_GPU_EVENT_DISPLAY: u32 = 1 << 0;
const VIRTIO_GPU_MAX_SCANOUTS: usize = 16;
const MAX_CONFIG_EVENT_RETRIES: usize = 16;

#[repr(C)]
pub struct GpuConfig {
    /// Signals pending events to the driver.
    pub events_read: VolatileCell<u32>, // read-only
    /// Clears pending events in the device (write-to-clear).
    pub events_clear: VolatileCell<u32>, // write-only

    pub num_scanouts: VolatileCell<u32>,
    pub num_capsets: VolatileCell<u32>,
}

impl GpuConfig {
    #[inline]
    pub fn num_scanouts(&self) -> u32 {
        self.num_scanouts.get()
    }
}

#[derive(Debug, Copy, Clone, PartialEq)]
#[repr(u32)]
pub enum CommandTy {
    Undefined = 0,

    // 2D commands
    GetDisplayInfo = 0x0100,
    ResourceCreate2d,
    ResourceUnref,
    SetScanout,
    ResourceFlush,
    TransferToHost2d,
    ResourceAttachBacking,
    ResourceDetachBacking,
    GetCapsetInfo,
    GetCapset,
    GetEdid,
    ResourceAssignUuid,
    ResourceCreateBlob,
    SetScanoutBlob,

    // 3D commands
    CtxCreate = 0x0200,
    CtxDestroy,
    CtxAttachResource,
    CtxDetachResource,
    ResourceCreate3d,
    TransferToHost3d,
    TransferFromHost3d,
    Submit3d,
    ResourceMapBlob,
    ResourceUnmapBlob,

    // cursor commands
    UpdateCursor = 0x0300,
    MoveCursor,

    // success responses
    RespOkNodata = 0x1100,
    RespOkDisplayInfo,
    RespOkCapsetInfo,
    RespOkCapset,
    RespOkEdid,
    RespOkResourceUuid,
    RespOkMapInfo,

    // error responses
    RespErrUnspec = 0x1200,
    RespErrOutOfMemory,
    RespErrInvalidScanoutId,
    RespErrInvalidResourceId,
    RespErrInvalidContextId,
    RespErrInvalidParameter,
}

static_assertions::const_assert_eq!(size_of::<CommandTy>(), 4);

pub(crate) const VIRTIO_GPU_FLAG_FENCE: u32 = 1 << 0;
pub(crate) const VIRTIO_GPU_FLAG_INFO_RING_IDX: u32 = 1 << 1;

#[derive(Debug)]
#[repr(C)]
pub struct ControlHeader {
    pub ty: CommandTy,
    pub flags: u32,
    pub fence_id: u64,
    pub ctx_id: u32,
    pub ring_index: u8,
    padding: [u8; 3],
}

impl ControlHeader {
    pub fn with_ty(ty: CommandTy) -> Self {
        Self {
            ty,
            ..Default::default()
        }
    }
}

impl Default for ControlHeader {
    fn default() -> Self {
        Self {
            ty: CommandTy::Undefined,
            flags: 0,
            fence_id: 0,
            ctx_id: 0,
            ring_index: 0,
            padding: [0; 3],
        }
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(C)]
pub struct GpuRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl GpuRect {
    pub fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct DisplayInfo {
    rect: GpuRect,
    pub enabled: u32,
    pub flags: u32,
}

#[derive(Debug)]
#[repr(C)]
pub struct GetDisplayInfo {
    pub header: ControlHeader,
    pub display_info: [DisplayInfo; VIRTIO_GPU_MAX_SCANOUTS],
}

impl Default for GetDisplayInfo {
    fn default() -> Self {
        Self {
            header: ControlHeader {
                ty: CommandTy::GetDisplayInfo,
                ..Default::default()
            },

            display_info: unsafe { core::mem::zeroed() },
        }
    }
}

static RESOURCE_ALLOC: AtomicU32 = AtomicU32::new(1); // XXX: 0 is reserved for whatever that takes `resource_id`.

#[derive(PartialEq, Eq, Debug, Copy, Clone)]
#[repr(C)]
pub struct ResourceId(u32);

impl ResourceId {
    const NONE: ResourceId = ResourceId(0);

    pub(crate) fn alloc() -> Self {
        loop {
            let id = RESOURCE_ALLOC.fetch_add(1, Ordering::SeqCst);
            if id != 0 {
                return ResourceId(id);
            }
        }
    }

    pub(crate) fn raw(self) -> u32 {
        self.0
    }

    pub(crate) fn from_raw(id: u32) -> Self {
        ResourceId(id)
    }
}

#[derive(Debug, Copy, Clone)]
#[repr(u32)]
pub enum ResourceFormat {
    Unknown = 0,

    Bgrx = 2,
    Xrgb = 4,
}

#[derive(Debug)]
#[repr(C)]
pub struct ResourceCreate2d {
    pub header: ControlHeader,
    resource_id: ResourceId,
    format: ResourceFormat,
    width: u32,
    height: u32,
}

impl ResourceCreate2d {
    fn new(resource_id: ResourceId, format: ResourceFormat, width: u32, height: u32) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::ResourceCreate2d),
            resource_id,
            format,
            width,
            height,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct MemEntry {
    pub address: u64,
    pub length: u32,
    pub padding: u32,
}

#[derive(Debug)]
#[repr(C)]
pub struct AttachBacking {
    pub header: ControlHeader,
    pub resource_id: ResourceId,
    pub num_entries: u32,
}

impl AttachBacking {
    pub fn new(resource_id: ResourceId, num_entries: u32) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::ResourceAttachBacking),
            resource_id,
            num_entries,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct DetachBacking {
    pub header: ControlHeader,
    pub resource_id: ResourceId,
    pub padding: u32,
}

impl DetachBacking {
    pub fn new(resource_id: ResourceId) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::ResourceDetachBacking),
            resource_id,
            padding: 0,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct ResourceFlush {
    pub header: ControlHeader,
    pub rect: GpuRect,
    pub resource_id: ResourceId,
    pub padding: u32,
}

impl ResourceFlush {
    pub fn new(resource_id: ResourceId, rect: GpuRect) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::ResourceFlush),
            rect,
            resource_id,
            padding: 0,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct ResourceUnref {
    pub header: ControlHeader,
    pub resource_id: ResourceId,
    pub padding: u32,
}

impl ResourceUnref {
    pub fn new(resource_id: ResourceId) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::ResourceUnref),
            resource_id,
            padding: 0,
        }
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct SetScanout {
    pub header: ControlHeader,
    pub rect: GpuRect,
    pub scanout_id: u32,
    pub resource_id: ResourceId,
}

impl SetScanout {
    pub fn new(scanout_id: u32, resource_id: ResourceId, rect: GpuRect) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::SetScanout),

            rect,
            scanout_id,
            resource_id,
        }
    }
}

#[repr(C)]
#[derive(Debug)]
pub struct SetScanoutBlob {
    pub header: ControlHeader,
    pub rect: GpuRect,
    pub scanout_id: u32,
    pub resource_id: ResourceId,
    pub width: u32,
    pub height: u32,
    pub format: u32,
    pub padding: u32,
    pub strides: [u32; 4],
    pub offsets: [u32; 4],
}

const _: () = assert!(size_of::<SetScanoutBlob>() == 96);

impl SetScanoutBlob {
    pub fn new(
        scanout_id: u32,
        resource_id: ResourceId,
        rect: GpuRect,
        width: u32,
        height: u32,
        format: u32,
        stride: u32,
        offset: u32,
    ) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::SetScanoutBlob),
            rect,
            scanout_id,
            resource_id,
            width,
            height,
            format,
            padding: 0,
            strides: [stride, 0, 0, 0],
            offsets: [offset, 0, 0, 0],
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct XferToHost2d {
    pub header: ControlHeader,
    pub rect: GpuRect,
    pub offset: u64,
    pub resource_id: ResourceId,
    pub padding: u32,
}

impl XferToHost2d {
    pub fn new(resource_id: ResourceId, rect: GpuRect, offset: u64) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::TransferToHost2d),
            rect,
            offset,
            resource_id,
            padding: 0,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct GetEdid {
    pub header: ControlHeader,
    pub scanout: u32,
    pub padding: u32,
}

impl GetEdid {
    pub fn new(scanout_id: u32) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::GetEdid),
            scanout: scanout_id,
            padding: 0,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct GetEdidResp {
    pub header: ControlHeader,
    pub size: u32,
    pub padding: u32,
    pub edid: [u8; 1024],
}

impl GetEdidResp {
    pub fn new() -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::GetEdid),
            size: 0,
            padding: 0,
            edid: [0; 1024],
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct CursorPos {
    pub scanout_id: u32,
    pub x: i32,
    pub y: i32,
    _padding: u32,
}

impl CursorPos {
    pub fn new(scanout_id: u32, x: i32, y: i32) -> Self {
        Self {
            scanout_id,
            x,
            y,
            _padding: 0,
        }
    }
}

/* VIRTIO_GPU_CMD_UPDATE_CURSOR, VIRTIO_GPU_CMD_MOVE_CURSOR */
#[derive(Debug)]
#[repr(C)]
pub struct UpdateCursor {
    pub header: ControlHeader,
    pub pos: CursorPos,
    pub resource_id: ResourceId,
    pub hot_x: i32,
    pub hot_y: i32,
    _padding: u32,
}

impl UpdateCursor {
    pub fn update_cursor(
        scanout_id: u32,
        x: i32,
        y: i32,
        hot_x: i32,
        hot_y: i32,
        resource_id: ResourceId,
    ) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::UpdateCursor),
            pos: CursorPos::new(scanout_id, x, y),
            resource_id,
            hot_x,
            hot_y,
            _padding: 0,
        }
    }
}

#[derive(Debug)]
#[repr(C)]
pub struct MoveCursor {
    pub header: ControlHeader,
    pub pos: CursorPos,
    pub resource_id: ResourceId,
    pub hot_x: i32,
    pub hot_y: i32,
    _padding: u32,
}

impl MoveCursor {
    /// QEMU QUIRK: This should not have a `resource_id` argument, but
    /// unfortunately QEMU has a bug where it reads the `resource_id` field from
    /// the cursor command when calling `qemu_console_set_mouse`, rather than
    /// reading the stored `resource_id` from the last cursor update command.
    pub fn move_cursor(scanout_id: u32, x: i32, y: i32, resource_id: ResourceId) -> Self {
        Self {
            header: ControlHeader::with_ty(CommandTy::MoveCursor),
            pos: CursorPos::new(scanout_id, x, y),
            resource_id,
            hot_x: 0,
            hot_y: 0,
            _padding: 0,
        }
    }
}

fn main() {
    pcid_interface::pci_daemon(daemon_runner);
}

fn daemon_runner(redox_daemon: daemon::Daemon, pcid_handle: PciFunctionHandle) -> ! {
    daemon(redox_daemon, pcid_handle).unwrap();
    unreachable!();
}

fn daemon(daemon: daemon::Daemon, mut pcid_handle: PciFunctionHandle) -> anyhow::Result<()> {
    common::setup_logging(
        "graphics",
        "pci",
        "virtio-gpud",
        common::output_level(),
        common::file_level(),
    );

    // Double check that we have the right device.
    //
    // 0x1050 - virtio-gpu
    let pci_config = pcid_handle.config();

    assert_eq!(pci_config.func.full_device_id.device_id, 0x1050);
    log::info!("virtio-gpu: initiating startup sequence :^)");

    let device = virtio_core::probe_device(&mut pcid_handle)?;
    let host_visible_window = device.shared_memory_region(blob::VIRTIO_GPU_SHM_ID_HOST_VISIBLE);
    match host_visible_window {
        Some(region) => log::info!(
            "virtio-gpu: host-visible window bar={} offset={:#x} phys={:#x} size={:#x}",
            region.bar,
            region.bar_offset,
            region.phys_addr,
            region.length
        ),
        None => log::info!("virtio-gpu: host-visible window absent"),
    }
    let config = unsafe { &mut *(device.device_space as *mut GpuConfig) };

    // Negotiate features.
    let has_edid = device.transport.check_device_feature(VIRTIO_GPU_F_EDID);
    if has_edid {
        device.transport.ack_driver_feature(VIRTIO_GPU_F_EDID);
    }
    // FerrionOS: the 3D features render handles need (render.rs), each when the device offers it.
    let ack = |feature| {
        let offered = device.transport.check_device_feature(feature);
        if offered {
            device.transport.ack_driver_feature(feature);
        }
        offered
    };
    let features = render::Features {
        virgl: ack(VIRTIO_GPU_F_VIRGL),
        resource_blob: ack(VIRTIO_GPU_F_RESOURCE_BLOB),
        context_init: ack(VIRTIO_GPU_F_CONTEXT_INIT),
    };
    log::info!("virtio-gpu: {features:?}");
    device.transport.finalize_features();

    // Queue for sending control commands.
    let control_queue = device.setup_queue()?;

    // Queue for sending cursor updates.
    let cursor_queue = device.setup_queue()?;

    let config_irq = device.alloc_irq();
    device.transport.setup_config_notify(&config_irq);

    device.transport.run_device();

    // Needs to be before GpuScheme::new to avoid a deadlock due to initnsmgr blocking on
    // /scheme/event as it is already blocked on opening /scheme/display.virtio-gpu.
    // FIXME change the initnsmgr to not block on openat for the target scheme.
    let event_queue: EventQueue<Source> =
        EventQueue::new().expect("virtio-gpud: failed to create event queue");
    let mut pipe = [-1; 2];
    if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // pipe2 succeeded, transferring ownership of these two new descriptors.
    let mut frame_ready = unsafe { File::from_raw_fd(pipe[0]) };
    let frame_waker = Waker::from(Arc::new(FrameWake(unsafe { File::from_raw_fd(pipe[1]) })));

    let mut scheme = scheme::GpuScheme::new(
        format!("pci:{}", pcid_handle.config().func.addr),
        config,
        control_queue.clone(),
        cursor_queue.clone(),
        device.transport.clone(),
        has_edid,
        features,
        host_visible_window,
        frame_waker,
    )?;
    daemon.ready();

    user_data! {
        enum Source {
            Scheme,
            Interrupt,
            FrameCompletion,
        }
    }

    event_queue
        .subscribe(
            scheme.event_handle().raw(),
            Source::Scheme,
            event::EventFlags::READ,
        )
        .unwrap();
    event_queue
        .subscribe(
            config_irq.irq_handle().as_raw_fd() as usize,
            Source::Interrupt,
            event::EventFlags::READ,
        )
        .unwrap();
    event_queue
        .subscribe(
            frame_ready.as_raw_fd() as usize,
            Source::FrameCompletion,
            event::EventFlags::READ,
        )
        .unwrap();

    libredox::call::setrens(0, 0).expect("virtio-gpud: failed to enter null namespace");

    let all = [Source::Scheme, Source::Interrupt];
    for event in all
        .into_iter()
        .chain(event_queue.map(|e| e.expect("virtio-gpud: failed to get next event").user_data))
    {
        match event {
            Source::Scheme => {
                scheme
                    .tick()
                    .expect("virtio-gpud: failed to process scheme events");
                futures::executor::block_on(scheme.adapter_mut().unref_all_delayed());
            }
            Source::FrameCompletion => {
                let mut bytes = [0; 64];
                loop {
                    match frame_ready.read(&mut bytes) {
                        Ok(0) => panic!("virtio-gpud: frame completion pipe closed"),
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error) => panic!("virtio-gpud: frame completion read failed: {error}"),
                    }
                }
                scheme
                    .tick()
                    .expect("virtio-gpud: failed to complete frame requests");
                futures::executor::block_on(scheme.adapter_mut().unref_all_delayed());
            }
            Source::Interrupt => {
                let mut drained = false;
                for attempt in 0..MAX_CONFIG_EVENT_RETRIES {
                    assert!(attempt < MAX_CONFIG_EVENT_RETRIES);
                    let before_gen = device.transport.config_generation();

                    let events = scheme.adapter().config.events_read.get();

                    if events & VIRTIO_GPU_EVENT_DISPLAY != 0 {
                        scheme
                            .adapter_mut()
                            .config
                            .events_clear
                            .set(VIRTIO_GPU_EVENT_DISPLAY);
                        let (adapter, objects) = scheme.adapter_and_kms_objects_mut();
                        futures::executor::block_on(async {
                            adapter.update_displays().await.unwrap()
                        });
                        for connector_id in objects.connector_ids().to_vec() {
                            // FIXME remove this probe_connector in favor of client driver probing once
                            // all clients listen for hotplug events.
                            adapter.probe_connector(objects, connector_id).unwrap();
                        }
                        for connector_id in objects.connector_ids().to_vec() {
                            scheme.notify_connector_hotplug(connector_id);
                        }
                    }

                    let after_gen = device.transport.config_generation();
                    let pending = scheme.adapter().config.events_read.get();
                    if before_gen == after_gen && (pending & VIRTIO_GPU_EVENT_DISPLAY) == 0 {
                        drained = true;
                        break;
                    }
                }
                if !drained {
                    log::warn!(
                        "virtio-gpu: config event drain reached limit {MAX_CONFIG_EVENT_RETRIES}; leaving remaining event pending"
                    );
                }
            }
        }
    }

    std::process::exit(0);
}
