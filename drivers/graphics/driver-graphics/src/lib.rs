// SPDX-License-Identifier: GPL-2.0-only AND MIT
#![feature(macro_metavar_expr)]

use std::cell::Cell;
use std::cmp;
use std::collections::HashMap;
use std::fmt::Debug;
use std::fs::File;
use std::io::{self, Write};
use std::marker::PhantomData;
use std::rc::Rc;
use std::task::{Context, Waker};

use graphics_ipc::redox_uapi_exts::{
    REDOX_DRM_EVENT_CONNECTOR_HOTPLUG, RedoxDrmEventConnectorHotplug,
};
use inputd::{DisplayHandle, VtEvent, VtEventKind};
use libredox::Fd;
use redox_scheme::scheme::{SchemeSync, register_scheme_inner};
use redox_scheme::{CallerCtx, Response, SignalBehavior, Socket};
use scheme_utils::{
    FpathWriter, ReadinessBased, ResourceOpenResult, ResourceSync, resource_scheme,
};
use syscall::schemev2::NewFdFlags;
use syscall::{EINVAL, Error, EventFlags, Result};

use crate::buffer::{BlobBuffer, DrmBuffer};
use crate::handle::DrmHandle;
use crate::kms::connector::{KmsConnectorDriver, KmsConnectorState};
use crate::kms::crtc::{KmsCrtc, KmsCrtcDriver, KmsCrtcState};
use crate::kms::objects::{KmsObjectId, KmsObjects};
use crate::kms::plane::{KmsPlane, KmsPlaneDriver, KmsPlaneState};

mod blob;
mod buffer;
pub mod edid;
pub mod flip;
mod handle;
mod ioctl;
pub mod kms;
pub mod quota;
mod render;
mod submit;
mod syncobj;

pub use blob::{BlobCreateParams, BlobInfo, SharedBlob};
pub use drm_fourcc::DrmFourcc;
pub use flip::FlipCompletion;
pub use render::{RenderDevice, RenderFeatures};
pub use syncobj::{FenceLeaf, SyncFence, Syncobj};

#[derive(Debug, Copy, Clone)]
pub struct Damage {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Damage {
    fn merge(self, other: Self) -> Self {
        if self.width == 0 || self.height == 0 {
            return other;
        }

        if other.width == 0 || other.height == 0 {
            return self;
        }

        let x = cmp::min(self.x, other.x);
        let y = cmp::min(self.y, other.y);
        let x2 = cmp::max(self.x + self.width, other.x + other.width);
        let y2 = cmp::max(self.y + self.height, other.y + other.height);

        Damage {
            x,
            y,
            width: x2 - x,
            height: y2 - y,
        }
    }

    #[must_use]
    pub fn clip(mut self, width: u32, height: u32) -> Self {
        // Clip damage
        let x2 = self.x + self.width;
        self.x = cmp::min(self.x, width);
        if x2 > width {
            self.width = width - self.x;
        }

        let y2 = self.y + self.height;
        self.y = cmp::min(self.y, height);
        if y2 > height {
            self.height = height - self.y;
        }
        self
    }
}

pub struct DumbBufferConfig {
    pub preferred_depth: u8,
    pub prefer_shadow: bool,
}

pub trait GraphicsAdapter: Sized + Debug {
    type Connector: KmsConnectorDriver;
    type Crtc: KmsCrtcDriver;
    type Plane: KmsPlaneDriver;

    type Buffer: Buffer;
    type Framebuffer: Framebuffer;

    fn name(&self) -> &'static [u8];
    fn desc(&self) -> &'static [u8];

    fn init(&mut self, objects: &mut KmsObjects<Self>);

    fn get_unique(&self) -> String;
    /// min_w, max_w, min_h, max_h
    fn min_max_fb_size(&self) -> (u32, u32, u32, u32);
    fn dumb_buffer_config(&self) -> Option<DumbBufferConfig>;
    fn cursor_size(&self) -> Option<(u64, u64)>;
    fn cursor_plane_needs_hotspot(&self) -> bool {
        false
    }

    fn probe_connector(
        &mut self,
        objects: &mut KmsObjects<Self>,
        id: KmsObjectId,
    ) -> syscall::Result<()>;

    fn create_dumb_buffer(
        &mut self,
        width: u32,
        height: u32,
    ) -> syscall::Result<(Self::Buffer, u32)>;
    fn map_dumb_buffer(&mut self, buffer: &Self::Buffer) -> *mut u8;

    fn create_framebuffer(&mut self, buffer: &Self::Buffer) -> Self::Framebuffer;

    fn supports_blob_scanout(&self) -> bool {
        false
    }

    fn create_blob_framebuffer(
        &mut self,
        _blob: &SharedBlob,
    ) -> syscall::Result<Self::Framebuffer> {
        Err(Error::new(EINVAL))
    }

    fn set_crtc(
        &mut self,
        objects: &KmsObjects<Self>,
        crtc: &KmsCrtc<Self>,
        new_state: KmsCrtcState<Self>,
        connector_ids: &[KmsObjectId],
    ) -> syscall::Result<()>;

    fn set_plane(
        &mut self,
        objects: &KmsObjects<Self>,
        plane: &KmsPlane<Self>,
        new_plane_state: KmsPlaneState<Self>,
        // None means entire framebuffer is damaged
        damage: Option<Damage>,
    ) -> syscall::Result<()>;

    fn dirty_framebuffer(
        &mut self,
        objects: &KmsObjects<Self>,
        fb: &kms::rc_object::KmsRcObjectRef<kms::framebuffer::KmsFramebuffer<Self>>,
        damage: Damage,
    ) -> Result<Option<PendingFrame>> {
        for plane in objects.planes() {
            let state = plane.state.lock().unwrap().clone();
            if state.fb.as_ref() == Some(fb) {
                self.set_plane(objects, plane, state, Some(damage))?;
            }
        }
        Ok(None)
    }

    fn poll_pending(&mut self, _cx: &mut Context<'_>) {}

    fn supports_page_flip(&self) -> bool {
        false
    }

    fn page_flip(
        &mut self,
        _objects: &KmsObjects<Self>,
        _crtc_id: KmsObjectId,
        _plane: &KmsPlane<Self>,
        _fb: &kms::rc_object::KmsRcObjectRef<kms::framebuffer::KmsFramebuffer<Self>>,
        _completion: FlipCompletion,
    ) -> syscall::Result<()> {
        Err(Error::new(EINVAL))
    }

    /// The GPU's render side, or None for an adapter without one. When the adapter has one at
    /// start, the scheme registers the render name `gpu.<driver>` beside `display.<driver>`
    /// (FerrionOS, render.rs).
    fn render_device(&mut self) -> Option<&mut dyn RenderDevice> {
        None
    }
}

pub trait Buffer: Debug {
    fn size(&self) -> usize;
}

pub trait Framebuffer: Debug {}

impl Framebuffer for () {}

#[derive(Clone, Debug)]
pub struct PendingFrame {
    result: Rc<Cell<Option<Result<usize>>>>,
    waker: Waker,
}

impl PendingFrame {
    pub fn new(waker: Waker) -> Self {
        Self {
            result: Rc::default(),
            waker,
        }
    }

    pub fn complete(&self, result: Result<usize>) {
        self.result.set(Some(result));
        self.waker.wake_by_ref();
    }

    fn take(&self) -> Option<Result<usize>> {
        self.result.take()
    }
}

pub struct GraphicsScheme<T: GraphicsAdapter> {
    inner: GraphicsSchemeImpl<T>,
    _inputd_handle: DisplayHandle,
    handler: ReadinessBased<Box<Socket>>,
}

impl<T: GraphicsAdapter> GraphicsScheme<T> {
    pub fn new(adapter: T, scheme_name: String, early: bool) -> Self {
        Self::new_with_waker(adapter, scheme_name, early, Waker::noop().clone())
    }

    pub fn new_with_waker(mut adapter: T, scheme_name: String, early: bool, waker: Waker) -> Self {
        assert!(scheme_name.starts_with("display"));
        let socket = Socket::nonblock().expect("failed to create graphics scheme");

        let disable_graphical_debug = Some(
            File::open("/scheme/debug/disable-graphical-debug")
                .expect("vesad: Failed to open /scheme/debug/disable-graphical-debug"),
        );

        let mut objects = KmsObjects::new();
        adapter.init(&mut objects);
        objects.load_edid_overrides();
        for connector_id in objects.connector_ids().to_vec() {
            adapter.probe_connector(&mut objects, connector_id).unwrap();
        }

        let sync_timer = if adapter.render_device().is_some() {
            syncobj::WaitTimer::new(waker.clone())
        } else {
            syncobj::WaitTimer::disabled()
        };

        let window_total = adapter
            .render_device()
            .map(|r| r.host_visible_window_bytes())
            .unwrap_or(0);
        let mut inner = GraphicsSchemeImpl::new(
            scheme_name.clone(),
            GraphicsSchemeData {
                adapter,
                waker,
                sync_timer,
                disable_graphical_debug,
                objects,
                active_vt: 0,
                vts: HashMap::new(),
                crtc_flips: Vec::new(),
                quota: quota::GpuQuota::new(window_total),
            },
            GraphicsResource::SchemeRoot(SchemeRoot::<T>(PhantomData)),
        );

        let cap_id = inner.scheme_root().expect("failed to get this scheme root");
        register_scheme_inner(&socket, &scheme_name, cap_id)
            .expect("failed to register graphics scheme root");
        if inner.scheme_data_mut().adapter.render_device().is_some() {
            render::register_render_root(&mut inner, &socket, &scheme_name);
        }

        let control_cap = inner
            .new_handle_fd(
                &socket,
                GraphicsResource::Control(Control::<T>(PhantomData)),
                0,
            )
            .unwrap();

        let display_handle = DisplayHandle::new(&scheme_name, control_cap, early).unwrap();

        Self {
            inner,
            _inputd_handle: display_handle,
            handler: ReadinessBased::new(Box::new(socket), 16),
        }
    }

    pub fn event_handle(&self) -> &Fd {
        self.handler.socket().inner()
    }

    pub fn adapter(&self) -> &T {
        &self.inner.scheme_data().adapter
    }

    pub fn adapter_mut(&mut self) -> &mut T {
        &mut self.inner.scheme_data_mut().adapter
    }

    pub fn kms_objects(&self) -> &KmsObjects<T> {
        &self.inner.scheme_data().objects
    }

    pub fn kms_objects_mut(&mut self) -> &mut KmsObjects<T> {
        &mut self.inner.scheme_data_mut().objects
    }

    pub fn adapter_and_kms_objects_mut(&mut self) -> (&mut T, &mut KmsObjects<T>) {
        let inner = self.inner.scheme_data_mut();
        (&mut inner.adapter, &mut inner.objects)
    }

    pub fn notify_connector_hotplug(&mut self, connector: KmsObjectId) {
        let event = RedoxDrmEventConnectorHotplug {
            base: drm_sys::drm_event {
                type_: REDOX_DRM_EVENT_CONNECTOR_HOTPLUG,
                length: size_of::<RedoxDrmEventConnectorHotplug>() as u32,
            },
            connector: connector.0,
        };
        for (_, handle) in self.inner.handles_mut_and_scheme_data().0 {
            match handle {
                GraphicsResource::DrmHandle(handle) => {
                    if handle.supports_redox_hotplug_events {
                        handle.push_event(event);
                    }
                }
                _ => {}
            }
        }

        self.post_events();
    }

    /// Process new scheme requests.
    ///
    /// This needs to be called each time there is a new event on the scheme
    /// file.
    pub fn tick(&mut self) -> io::Result<()> {
        {
            let data = self.inner.scheme_data_mut();
            data.adapter
                .poll_pending(&mut Context::from_waker(&data.waker));
        }
        flip::collect_completed_flips(&mut self.inner);
        self.handler.poll_all_requests(&mut self.inner)?;
        loop {
            let count = self.handler.read_and_process_requests_with_cancel(
                &mut self.inner,
                |id, inner| {
                    for (_, resource) in inner.handles_mut_and_scheme_data().0 {
                        match resource {
                            GraphicsResource::DrmHandle(handle) => {
                                handle.pending_frames.remove(&id);
                            }
                            GraphicsResource::RenderHandle(handle) => {
                                handle.pending_waits.remove(&id);
                                handle.sync_waits.remove(&id);
                            }
                            _ => {}
                        }
                    }
                },
            )?;
            {
                let data = self.inner.scheme_data_mut();
                data.adapter
                    .poll_pending(&mut Context::from_waker(&data.waker));
            }
            flip::collect_completed_flips(&mut self.inner);
            self.handler.poll_all_requests(&mut self.inner)?;
            self.handler.write_responses()?;
            self.post_events();
            if count == 0 {
                break;
            }
        }

        Ok(())
    }

    fn post_events(&mut self) {
        for (&id, handle) in self.inner.handles_mut_and_scheme_data().0 {
            match handle {
                GraphicsResource::DrmHandle(handle) => {
                    if handle.should_post_event() {
                        self.handler
                            .socket()
                            .write_response(
                                Response::post_fevent(id, EventFlags::EVENT_READ.bits()),
                                SignalBehavior::Restart,
                            )
                            .unwrap();
                        handle.mark_read_notified();
                    }
                }
                GraphicsResource::SyncFile(sf) => {
                    if sf.should_post_event() {
                        self.handler
                            .socket()
                            .write_response(
                                Response::post_fevent(id, EventFlags::EVENT_READ.bits()),
                                SignalBehavior::Restart,
                            )
                            .unwrap();
                    }
                }
                _ => {}
            }
        }
    }
}

resource_scheme! {
    GraphicsSchemeImpl<T: GraphicsAdapter>;
    type SchemeData = GraphicsSchemeData<T>;

    enum GraphicsResource {
        SchemeRoot(SchemeRoot<T>),
        Control(Control<T>),
        DrmHandle(DrmHandle<T>),
        DrmBuffer(DrmBuffer<T>),
        BlobBuffer(BlobBuffer<T>),
        RenderRoot(render::RenderRoot<T>),
        RenderHandle(render::RenderHandle<T>),
        SyncobjFd(syncobj::SyncobjFd<T>),
        SyncFile(syncobj::SyncFile<T>),
    }
}

struct GraphicsSchemeData<T: GraphicsAdapter> {
    adapter: T,
    waker: Waker,
    sync_timer: syncobj::WaitTimer,

    disable_graphical_debug: Option<File>,
    objects: KmsObjects<T>,

    active_vt: usize,
    vts: HashMap<usize, VtState<T>>,
    crtc_flips: Vec<flip::CrtcFlipState>,
    quota: quota::GpuQuota,
}

struct VtState<T: GraphicsAdapter> {
    connector_state: Vec<KmsConnectorState<T>>,
    crtc_state: Vec<KmsCrtcState<T>>,
    plane_state: Vec<KmsPlaneState<T>>,
}

impl<T: GraphicsAdapter> GraphicsSchemeData<T> {
    fn get_or_create_vt<'a>(
        objects: &KmsObjects<T>,
        vts: &'a mut HashMap<usize, VtState<T>>,
        vt: usize,
    ) -> &'a mut VtState<T> {
        vts.entry(vt).or_insert_with(|| VtState {
            connector_state: objects
                .connectors()
                .map(|connector| connector.lock().unwrap().state.clone())
                .collect(),
            crtc_state: objects
                .crtcs()
                .map(|crtc| crtc.state.lock().unwrap().clone())
                .collect(),
            plane_state: objects
                .planes()
                .map(|plane| {
                    let mut state = plane.state.lock().unwrap().clone();
                    state.fb = None;
                    state
                })
                .collect(),
        })
    }

    fn activate_vt(&mut self, vt: usize) {
        log::info!("activate {}", vt);

        // Disable the kernel graphical debug writing once switching vt's for the
        // first time. This way the kernel graphical debug remains enabled if the
        // userspace logging infrastructure doesn't start up because for example a
        // kernel panic happened prior to it starting up or logd crashed.
        if let Some(mut disable_graphical_debug) = self.disable_graphical_debug.take() {
            let _ = disable_graphical_debug.write(&[1]);
        }

        self.active_vt = vt;

        let vt_state = GraphicsSchemeData::get_or_create_vt(&self.objects, &mut self.vts, vt);

        let mut connectors_by_crtc = HashMap::<KmsObjectId, Vec<KmsObjectId>>::new();
        for (connector_idx, connector_state) in vt_state.connector_state.iter().enumerate() {
            let connector_id = self.objects.connector_ids()[connector_idx];
            let mut connector = self
                .objects
                .get_connector(connector_id)
                .unwrap()
                .lock()
                .unwrap();
            connector.state = connector_state.clone();
            connectors_by_crtc
                .entry(connector.state.crtc_id)
                .or_default()
                .push(connector_id);
            // FIXME adapter.set_connector()?
        }

        for (crtc_idx, crtc_state) in vt_state.crtc_state.iter().enumerate() {
            let crtc_id = self.objects.crtc_ids()[crtc_idx];
            let crtc = self.objects.get_crtc(crtc_id).unwrap();

            self.adapter
                .set_crtc(
                    &self.objects,
                    crtc,
                    crtc_state.clone(),
                    connectors_by_crtc.entry(crtc_id).or_default(),
                )
                .unwrap();
        }

        for (plane_idx, plane_state) in vt_state.plane_state.iter().enumerate() {
            let plane_id = self.objects.plane_ids()[plane_idx];
            let plane = self.objects.get_plane(plane_id).unwrap();

            self.adapter
                .set_plane(&self.objects, plane, plane_state.clone(), None)
                .unwrap();
        }
    }
}

struct SchemeRoot<T>(PhantomData<T>);

impl<T> std::fmt::Debug for SchemeRoot<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SchemeRoot").finish()
    }
}

impl<T: GraphicsAdapter> ResourceSync for SchemeRoot<T> {
    type SchemeData = GraphicsSchemeData<T>;
    type ResourceEnum = GraphicsResource<T>;

    fn openat(
        &mut self,
        scheme_data: &mut Self::SchemeData,
        path: &str,
        _flags: usize,
        _fcntl_flags: u32,
        _ctx: &CallerCtx,
    ) -> Result<ResourceOpenResult<Self::ResourceEnum>> {
        if path.is_empty() {
            return Err(Error::new(EINVAL));
        }

        let vt = path.parse::<usize>().map_err(|_| Error::new(EINVAL))?;

        // Ensure the VT exists such that the rest of the methods can freely access it.
        GraphicsSchemeData::get_or_create_vt(&scheme_data.objects, &mut scheme_data.vts, vt);

        let handle = GraphicsResource::DrmHandle(DrmHandle::new(vt, false, None));

        Ok(ResourceOpenResult::ThisScheme {
            data: handle,
            flags: NewFdFlags::empty(),
        })
    }
}

struct Control<T>(PhantomData<T>);

impl<T> std::fmt::Debug for Control<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Control").finish()
    }
}

impl<T: GraphicsAdapter> ResourceSync for Control<T> {
    type SchemeData = GraphicsSchemeData<T>;
    type ResourceEnum = GraphicsResource<T>;

    fn openat(
        &mut self,
        scheme_data: &mut Self::SchemeData,
        path: &str,
        _flags: usize,
        _fcntl_flags: u32,
        ctx: &CallerCtx,
    ) -> Result<ResourceOpenResult<Self::ResourceEnum>> {
        if path.is_empty() {
            return Err(Error::new(EINVAL));
        }
        let vt = path.parse::<usize>().map_err(|_| Error::new(EINVAL))?;
        scheme_data.quota.acquire_control_handle()?;
        GraphicsSchemeData::get_or_create_vt(&scheme_data.objects, &mut scheme_data.vts, vt);
        let handle = GraphicsResource::DrmHandle(DrmHandle::new(vt, true, Some(ctx.pid)));
        Ok(ResourceOpenResult::ThisScheme {
            data: handle,
            flags: NewFdFlags::empty(),
        })
    }

    fn call(
        &mut self,
        scheme_data: &mut Self::SchemeData,
        payload: &mut [u8],
        _metadata: &[u64],
        _ctx: &CallerCtx,
    ) -> Result<usize> {
        let vt_event = unsafe { VtEvent::from_bytes(payload) }.ok_or_else(|| Error::new(EINVAL))?;
        match vt_event.kind {
            VtEventKind::Activate => scheme_data.activate_vt(vt_event.vt),
        }
        Ok(0)
    }
}

const MAP_FAKE_OFFSET_MULTIPLIER: usize = 0x10_000_000;
