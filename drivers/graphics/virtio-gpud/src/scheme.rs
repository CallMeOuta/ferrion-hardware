// SPDX-License-Identifier: GPL-2.0-only AND MIT
use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use common::dma::Dma;
use common::sgl;
use driver_graphics::kms::connector::{
    DRM_MODE_CONNECTOR_VIRTUAL, KmsConnectorDriver, KmsConnectorStatus,
};
use driver_graphics::kms::crtc::{KmsCrtc, KmsCrtcState};
use driver_graphics::kms::framebuffer::{FramebufferBacking, KmsFramebuffer};
use driver_graphics::kms::objects::{KmsObjectId, KmsObjects};
use driver_graphics::kms::plane::{KmsPlane, KmsPlaneDriver, KmsPlaneState};
use driver_graphics::kms::rc_object::KmsRcObjectRef;
use driver_graphics::{
    Buffer as DrmBuffer, Damage, DumbBufferConfig, FlipCompletion, GraphicsAdapter, GraphicsScheme,
    PendingFrame, RenderDevice, SharedBlob,
};
use syscall::{EINVAL, EIO, ENOMEM, PAGE_SIZE};
use virtio_core::spec::{Buffer, ChainBuilder, DescriptorFlags};
use virtio_core::transport::{Error, Queue, Transport};

use crate::*;

impl Into<GpuRect> for Damage {
    fn into(self) -> GpuRect {
        GpuRect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
}

/// The error a program gets when the device refuses a resource command.
pub(crate) fn refused(ty: CommandTy) -> Error {
    let errno = if ty == CommandTy::RespErrOutOfMemory {
        ENOMEM
    } else {
        EINVAL
    };
    Error::SyscallError(libredox::error::Error::new(errno))
}

#[derive(Debug)]
pub struct VirtGpuConnector {
    pub(crate) scanout_id: u32,
}

impl KmsConnectorDriver for VirtGpuConnector {
    type State = ();
}

#[derive(Debug)]
pub struct VirtGpuPlane {
    is_cursor: bool,
}

impl KmsPlaneDriver for VirtGpuPlane {
    type State = ();
}

pub struct VirtGpuFramebuffer {
    unref_tx: Sender<ResourceId>,
    pub(crate) id: ResourceId,
    sgl: sgl::Sgl,
    width: u32,
    height: u32,
}

impl fmt::Debug for VirtGpuFramebuffer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("VirtGpuFramebuffer")
            .field("id", &self.id)
            .field("sgl", &self.sgl)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl DrmBuffer for VirtGpuFramebuffer {
    fn size(&self) -> usize {
        (self.width as usize * self.height as usize * 4).next_multiple_of(syscall::PAGE_SIZE)
    }
}

impl Drop for VirtGpuFramebuffer {
    fn drop(&mut self) {
        let _ = self.unref_tx.send(self.id);
    }
}

#[derive(Debug, Clone)]
pub(crate) enum ActiveBacking {
    Dumb(#[allow(dead_code)] Arc<VirtGpuFramebuffer>),
    Blob(#[allow(dead_code)] SharedBlob),
}

#[derive(Debug, Clone)]
pub struct Display {
    width: u32,
    height: u32,
    edid: Vec<u8>,
    pub(crate) active_resource: Option<ResourceId>,
    pub(crate) active_backing: Option<ActiveBacking>,
}

pub struct VirtGpuAdapter<'a> {
    unique: String,
    pub config: &'a mut GpuConfig,
    pub(crate) control_queue: Arc<Queue>,
    cursor_queue: Arc<Queue>,
    transport: Arc<dyn Transport>,
    has_edid: bool,
    unref_tx: Sender<ResourceId>,
    unref_rx: Receiver<ResourceId>,
    pub(crate) displays: Vec<Display>,
    hidden_cursor: Option<Arc<VirtGpuFramebuffer>>,
    pub(crate) pending_frames: VecDeque<Pin<Box<dyn Future<Output = ()>>>>,
    frame_waker: Waker,
    pub(crate) render: Option<crate::render::VirtGpuRender>,
}

impl<'a> fmt::Debug for VirtGpuAdapter<'a> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VirtGpuAdapter")
            .field("displays", &self.displays)
            .finish_non_exhaustive()
    }
}

impl<'a> VirtGpuAdapter<'a> {
    fn finish_pending_frames(&mut self) {
        while let Some(frame) = self.pending_frames.pop_front() {
            futures::executor::block_on(frame);
        }
    }

    pub async fn update_displays(&mut self) -> Result<(), Error> {
        let display_info = self.get_display_info().await?;
        let raw_displays = &display_info.display_info[..self.config.num_scanouts() as usize];

        self.displays.resize(
            raw_displays.len(),
            Display {
                width: 0,
                height: 0,
                edid: vec![],
                active_resource: None,
                active_backing: None,
            },
        );
        for (i, info) in raw_displays.iter().enumerate() {
            log::info!(
                "virtio-gpu: display {i} ({}x{}px)",
                info.rect.width,
                info.rect.height
            );

            let display = &mut self.displays[i];
            display.edid.clear();
            if info.enabled == 0 || info.rect.width == 0 || info.rect.height == 0 {
                display.width = 0;
                display.height = 0;
                continue;
            }
            display.width = info.rect.width;
            display.height = info.rect.height;

            if self.has_edid {
                let edid = self.get_edid(i as u32).await?;
                let size = (edid.size as usize).min(edid.edid.len());
                self.displays[i].edid = edid.edid[..size].to_vec();
            }
        }

        Ok(())
    }

    async fn send_request<T: Send + 'static>(
        &self,
        request: Dma<T>,
    ) -> Result<Dma<ControlHeader>, Error> {
        Self::send_control(&self.control_queue, request).await
    }

    pub(crate) async fn send_control<T: Send + 'static>(
        queue: &Queue,
        request: Dma<T>,
    ) -> Result<Dma<ControlHeader>, Error> {
        let header = Dma::new(ControlHeader::default())?;
        let command = ChainBuilder::new()
            .chain(Buffer::new(request))
            .chain(Buffer::new(header).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        let (_, [_, header]) = queue.send(command).await.into_parts();
        Ok(header.into_inner())
    }

    async fn send_request_cursor<T: Send + 'static>(&self, request: Dma<T>) -> Result<(), Error> {
        let command = ChainBuilder::new().chain(Buffer::new(request)).build();
        self.cursor_queue.send(command).await;
        Ok(())
    }

    pub(crate) async fn unref_all_delayed(&mut self) {
        if let Some(render) = self.render.as_mut() {
            render.release_dropped_blobs_async().await;
        }
        while let Ok(resource_id) = self.unref_rx.try_recv() {
            let request = Dma::new(ResourceUnref::new(resource_id)).unwrap();

            let header = Dma::new(ControlHeader::default()).unwrap();
            let command = ChainBuilder::new()
                .chain(Buffer::new(request))
                .chain(Buffer::new(header).flags(DescriptorFlags::WRITE_ONLY))
                .build();

            self.control_queue.send(command).await;
        }
    }

    async fn get_display_info(&self) -> Result<Dma<GetDisplayInfo>, Error> {
        let header = Dma::new(ControlHeader::with_ty(CommandTy::GetDisplayInfo))?;

        let response = Dma::new(GetDisplayInfo::default())?;
        let command = ChainBuilder::new()
            .chain(Buffer::new(header))
            .chain(Buffer::new(response).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        let (_, [_, response]) = self.control_queue.send(command).await.into_parts();
        let response: Dma<GetDisplayInfo> = response.into_inner();
        assert!(response.header.ty == CommandTy::RespOkDisplayInfo);

        Ok(response)
    }

    async fn get_edid(&self, scanout_id: u32) -> Result<Dma<GetEdidResp>, Error> {
        let header = Dma::new(GetEdid::new(scanout_id))?;

        let response = Dma::new(GetEdidResp::new())?;
        let command = ChainBuilder::new()
            .chain(Buffer::new(header))
            .chain(Buffer::new(response).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        let (_, [_, response]) = self.control_queue.send(command).await.into_parts();
        let response: Dma<GetEdidResp> = response.into_inner();
        assert!(response.header.ty == CommandTy::RespOkEdid);

        Ok(response)
    }

    async fn resource_create_2d(&mut self, width: u32, height: u32) -> Result<ResourceId, Error> {
        let res_id = ResourceId::alloc();

        let request = Dma::new(ResourceCreate2d::new(
            res_id,
            ResourceFormat::Bgrx,
            width,
            height,
        ))?;
        let header = self.send_request(request).await?;
        if header.ty != CommandTy::RespOkNodata {
            return Err(refused(header.ty));
        }
        Ok(res_id)
    }

    async fn resource_attach_backing(
        &mut self,
        res_id: ResourceId,
        sgl: &sgl::Sgl,
    ) -> Result<(), Error> {
        let mut mem_entries = unsafe { Dma::zeroed_slice(sgl.chunks().len())?.assume_init() };
        for (entry, chunk) in mem_entries.iter_mut().zip(sgl.chunks().iter()) {
            *entry = MemEntry {
                address: chunk.phys as u64,
                length: chunk.length.next_multiple_of(PAGE_SIZE) as u32,
                padding: 0,
            };
        }

        let attach_request = Dma::new(AttachBacking::new(res_id, mem_entries.len() as u32))?;
        let header = Dma::new(ControlHeader::default())?;
        let command = ChainBuilder::new()
            .chain(Buffer::new(attach_request))
            .chain(Buffer::new(mem_entries))
            .chain(Buffer::new(header).flags(DescriptorFlags::WRITE_ONLY))
            .build();

        let (_, [_, _, header]) = self.control_queue.send(command).await.into_parts();
        let header: Dma<ControlHeader> = header.into_inner();
        if header.ty != CommandTy::RespOkNodata {
            return Err(refused(header.ty));
        }
        Ok(())
    }

    async fn create_dumb_buffer_inner(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<(VirtGpuFramebuffer, u32), Error> {
        let bpp = 32;
        let fb_size = width as usize * height as usize * bpp / 8;
        let sgl = sgl::Sgl::new(fb_size)?;

        unsafe {
            core::ptr::write_bytes(sgl.as_ptr() as *mut u8, 0, fb_size);
        }

        // Create a host resource using `VIRTIO_GPU_CMD_RESOURCE_CREATE_2D`.
        let res_id = self.resource_create_2d(width, height).await?;
        // Owned before the backing is attached, so that dropping it on failure unrefs the
        // resource.
        let framebuffer = VirtGpuFramebuffer {
            unref_tx: self.unref_tx.clone(),
            id: res_id,
            sgl,
            width,
            height,
        };

        // Use the allocated framebuffer from the guest ram, and attach it as backing
        // storage to the resource just created, using `VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING`.
        self.resource_attach_backing(res_id, &framebuffer.sgl)
            .await?;

        Ok((framebuffer, width * 4))
    }

    async fn update_cursor(
        &mut self,
        cursor: &VirtGpuFramebuffer,
        scanout_id: u32,
        x: i32,
        y: i32,
        hot_x: i32,
        hot_y: i32,
    ) {
        //Transfering cursor resource to host
        let mut transfer = XferToHost2d::new(
            cursor.id,
            GpuRect {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            0,
        );
        transfer.header.flags |= VIRTIO_GPU_FLAG_FENCE;
        let header = self
            .send_request(Dma::new(transfer).unwrap())
            .await
            .unwrap();
        assert_eq!(header.ty, CommandTy::RespOkNodata);

        //Update the cursor position
        self.send_request_cursor(
            Dma::new(UpdateCursor::update_cursor(
                scanout_id, x, y, hot_x, hot_y, cursor.id,
            ))
            .unwrap(),
        )
        .await
        .unwrap();
    }

    async fn move_cursor(&mut self, cursor: &VirtGpuFramebuffer, scanout_id: u32, x: i32, y: i32) {
        self.send_request_cursor(
            Dma::new(MoveCursor::move_cursor(scanout_id, x, y, cursor.id)).unwrap(),
        )
        .await
        .unwrap();
    }

    async fn disable_cursor(&mut self, scanout_id: u32) {
        if self.hidden_cursor.is_none() {
            let (width, height) = (64, 64);
            let (cursor, stride) = self.create_dumb_buffer_inner(width, height).await.unwrap();
            unsafe {
                core::ptr::write_bytes(
                    cursor.sgl.as_ptr() as *mut u8,
                    0,
                    (stride * height) as usize,
                );
            }
            self.hidden_cursor = Some(Arc::new(cursor));
        }
        let hidden_cursor = self.hidden_cursor.as_ref().unwrap().clone();

        self.update_cursor(&hidden_cursor, scanout_id, 0, 0, 0, 0)
            .await;
    }
}

impl<'a> GraphicsAdapter for VirtGpuAdapter<'a> {
    type Connector = VirtGpuConnector;
    type Crtc = ();
    type Plane = VirtGpuPlane;

    type Buffer = VirtGpuFramebuffer;
    type Framebuffer = ();

    fn name(&self) -> &'static [u8] {
        b"virtio-gpud"
    }

    fn desc(&self) -> &'static [u8] {
        b"VirtIO GPU"
    }

    fn init(&mut self, objects: &mut KmsObjects<Self>) {
        futures::executor::block_on(async {
            self.update_displays().await.unwrap();
        });

        for scanout_id in 0..self.config.num_scanouts.get() {
            let (crtc, _primary_plane_id) = objects.add_crtc(
                (),
                (),
                VirtGpuPlane { is_cursor: false },
                (),
                Some((VirtGpuPlane { is_cursor: true }, ())),
            );

            objects.add_connector(
                DRM_MODE_CONNECTOR_VIRTUAL,
                VirtGpuConnector { scanout_id },
                (),
                &[crtc],
            );
        }
    }

    fn get_unique(&self) -> String {
        self.unique.clone()
    }

    fn min_max_fb_size(&self) -> (u32, u32, u32, u32) {
        // Linux probably uses this value because an 8192x8192 framebuffer takes 256MiB,
        // which is the max total VRAM usage allowed by QEMU's virtio-gpu device by default.
        (32, 8192, 32, 8192)
    }

    fn dumb_buffer_config(&self) -> Option<DumbBufferConfig> {
        Some(DumbBufferConfig {
            preferred_depth: 24,
            prefer_shadow: false,
        })
    }

    fn cursor_size(&self) -> Option<(u64, u64)> {
        Some((64, 64))
    }

    fn cursor_plane_needs_hotspot(&self) -> bool {
        true
    }

    fn probe_connector(
        &mut self,
        objects: &mut KmsObjects<Self>,
        id: KmsObjectId,
    ) -> syscall::Result<()> {
        futures::executor::block_on(async {
            let scanout = objects.get_connector(id)?.lock().unwrap().driver_data.scanout_id;
            let display = &self.displays[scanout as usize];

            if display.width == 0 || display.height == 0 {
                let mut connector = objects.get_connector(id)?.lock().unwrap();
                connector.connection = KmsConnectorStatus::Disconnected;
                connector.modes.clear();
                return Ok(());
            }

            let override_applied = objects.apply_connector_edid_override(id);
            if !override_applied && !display.edid.is_empty() {
                objects.set_connector_edid(id, display.edid.clone());
            }
            let mut connector = objects.get_connector(id)?.lock().unwrap();
            connector.connection = KmsConnectorStatus::Connected;
            if override_applied {
            } else if display.edid.is_empty() {
                connector.update_from_size(display.width, display.height);
            } else {
                connector.prefer_size(display.width, display.height);
            }
            Ok(())
        })
    }

    fn create_dumb_buffer(
        &mut self,
        width: u32,
        height: u32,
    ) -> syscall::Result<(Self::Buffer, u32)> {
        futures::executor::block_on(self.create_dumb_buffer_inner(width, height)).map_err(|err| {
            syscall::Error::new(match err {
                Error::SyscallError(err) => err.errno(),
                Error::InCapable(_) => EIO,
            })
        })
    }

    fn map_dumb_buffer(&mut self, buffer: &Self::Buffer) -> *mut u8 {
        buffer.sgl.as_ptr()
    }

    fn create_framebuffer(&mut self, _buffer: &Self::Buffer) -> Self::Framebuffer {
        ()
    }

    fn supports_blob_scanout(&self) -> bool {
        self.render
            .as_ref()
            .is_some_and(|render| render.features().resource_blob)
    }

    fn create_blob_framebuffer(&mut self, _blob: &SharedBlob) -> syscall::Result<Self::Framebuffer> {
        if self.supports_blob_scanout() {
            Ok(())
        } else {
            Err(syscall::Error::new(EINVAL))
        }
    }

    fn set_crtc(
        &mut self,
        _objects: &KmsObjects<Self>,
        crtc: &KmsCrtc<Self>,
        state: KmsCrtcState<Self>,
        _connector_ids: &[KmsObjectId],
    ) -> syscall::Result<()> {
        self.finish_pending_frames();
        *crtc.state.lock().unwrap() = state;
        Ok(())
    }

    fn dirty_framebuffer(
        &mut self,
        objects: &KmsObjects<Self>,
        fb: &KmsRcObjectRef<KmsFramebuffer<Self>>,
        damage: Damage,
    ) -> syscall::Result<Option<PendingFrame>> {
        // A bounded FIFO keeps transfer/flush pairs in submission order. The
        // ioctl stays pending until the device finishes, preserving buffer reuse.
        if self.pending_frames.len() == 16 {
            return Err(syscall::Error::new(syscall::EWOULDBLOCK));
        }
        let mut primary = false;
        for plane in objects.planes() {
            let state = plane.state.lock().unwrap().clone();
            if state.fb.as_ref() != Some(fb) {
                continue;
            }
            if plane.driver_data.is_cursor {
                self.set_plane(objects, plane, state, Some(damage))?;
            } else if state.crtc_id.is_some() {
                primary = true;
            }
        }
        if !primary {
            return Ok(None);
        }
        let queue = self.control_queue.clone();
        let (width, height) = (fb.width, fb.height);
        let pending = PendingFrame::new(self.frame_waker.clone());
        let done = pending.clone();
        match &fb.backing {
            FramebufferBacking::Dumb(buffer) => {
                let buffer = buffer.clone();
                self.pending_frames.push_back(Box::pin(async move {
                    let result = async {
                        let transfer = Dma::new(XferToHost2d::new(
                            buffer.id,
                            GpuRect::new(0, 0, width, height),
                            0,
                        ))?;
                        let header = Self::send_control(&queue, transfer).await?;
                        if header.ty != CommandTy::RespOkNodata {
                            return Err(refused(header.ty));
                        }
                        let flush = Dma::new(ResourceFlush::new(buffer.id, damage.into()))?;
                        let header = Self::send_control(&queue, flush).await?;
                        if header.ty != CommandTy::RespOkNodata {
                            return Err(refused(header.ty));
                        }
                        Ok(0)
                    }
                    .await
                    .map_err(|error| {
                        syscall::Error::new(match error {
                            Error::SyscallError(error) => error.errno(),
                            _ => EIO,
                        })
                    });
                    done.complete(result);
                }));
            }
            FramebufferBacking::Blob { blob, .. } => {
                if let Some(render) = self.render.as_mut() {
                    render.flush_submits();
                }
                let blob = blob.clone();
                let res_id = ResourceId::from_raw(blob.res_id());
                self.pending_frames.push_back(Box::pin(async move {
                    let result = async {
                        let _keep = &blob;
                        let flush = Dma::new(ResourceFlush::new(res_id, damage.into()))?;
                        let header = Self::send_control(&queue, flush).await?;
                        if header.ty != CommandTy::RespOkNodata {
                            return Err(refused(header.ty));
                        }
                        Ok(0)
                    }
                    .await
                    .map_err(|error| {
                        syscall::Error::new(match error {
                            Error::SyscallError(error) => error.errno(),
                            _ => EIO,
                        })
                    });
                    done.complete(result);
                }));
            }
        }
        Ok(Some(pending))
    }

    fn render_device(&mut self) -> Option<&mut dyn RenderDevice> {
        self.render
            .as_mut()
            .map(|render| render as &mut dyn RenderDevice)
    }

    fn supports_page_flip(&self) -> bool {
        true
    }

    fn page_flip(
        &mut self,
        objects: &KmsObjects<Self>,
        crtc_id: KmsObjectId,
        _plane: &KmsPlane<Self>,
        fb: &KmsRcObjectRef<KmsFramebuffer<Self>>,
        completion: FlipCompletion,
    ) -> syscall::Result<()> {
        crate::flip::queue_page_flip(self, objects, crtc_id, fb, completion)
    }

    fn poll_pending(&mut self, cx: &mut Context<'_>) {
        while let Some(frame) = self.pending_frames.front_mut() {
            if frame.as_mut().poll(cx) == Poll::Pending {
                break;
            }
            self.pending_frames.pop_front();
        }
        if let Some(render) = self.render.as_mut() {
            render.poll_pending(cx);
        }
    }

    fn set_plane(
        &mut self,
        objects: &KmsObjects<Self>,
        plane: &KmsPlane<Self>,
        new_plane_state: KmsPlaneState<Self>,
        damage: Option<Damage>,
    ) -> syscall::Result<()> {
        if !plane.driver_data.is_cursor {
            self.finish_pending_frames();
        }
        futures::executor::block_on(async {
            let Some(crtc_id) = new_plane_state.crtc_id else {
                if plane.driver_data.is_cursor {
                    let (old_crtc_id, had_fb) = {
                        let old = plane.state.lock().unwrap();
                        (old.crtc_id, old.fb.is_some())
                    };
                    if let Some(old_crtc_id) = old_crtc_id {
                        if had_fb {
                            for connector in objects.connectors() {
                                let scanout_id = {
                                    let connector = connector.lock().unwrap();
                                    if connector.state.crtc_id != old_crtc_id {
                                        continue;
                                    }
                                    connector.driver_data.scanout_id
                                };
                                self.disable_cursor(scanout_id).await;
                            }
                        }
                    }
                    *plane.state.lock().unwrap() = new_plane_state;
                }
                return Ok(());
            };

            for connector in objects.connectors() {
                let connector = connector.lock().unwrap();

                if connector.state.crtc_id != crtc_id {
                    continue;
                }

                let scanout_id = connector.driver_data.scanout_id;

                if plane.driver_data.is_cursor {
                    if let Some(new_fb) = &new_plane_state.fb {
                        let Some(cursor_buf) = new_fb.dumb_buffer() else {
                            return Err(syscall::Error::new(EINVAL));
                        };
                        if damage.map_or(true, |damage| damage.width != 0 && damage.height != 0)
                            || plane.state.lock().unwrap().fb.as_ref() != Some(new_fb)
                        {
                            self.update_cursor(
                                cursor_buf,
                                scanout_id,
                                new_plane_state.crtc_rect.x,
                                new_plane_state.crtc_rect.y,
                                new_plane_state.hotspot.unwrap().0,
                                new_plane_state.hotspot.unwrap().1,
                            )
                            .await;
                        } else {
                            self.move_cursor(
                                cursor_buf,
                                scanout_id,
                                new_plane_state.crtc_rect.x,
                                new_plane_state.crtc_rect.y,
                            )
                            .await;
                        }
                    } else {
                        if plane.state.lock().unwrap().fb.is_some() {
                            self.disable_cursor(scanout_id).await;
                        }
                    }

                    continue;
                }

                let Some(framebuffer) = &new_plane_state.fb else {
                    let scanout_request = Dma::new(SetScanout::new(
                        scanout_id,
                        ResourceId::NONE,
                        GpuRect::new(0, 0, 0, 0),
                    ))
                    .unwrap();
                    let header = self.send_request(scanout_request).await.unwrap();
                    assert_eq!(header.ty, CommandTy::RespOkNodata);
                    self.displays[scanout_id as usize].active_resource = None;
                    self.displays[scanout_id as usize].active_backing = None;
                    continue;
                };

                let flush_rect: GpuRect = damage
                    .unwrap_or(Damage {
                        x: 0,
                        y: 0,
                        width: framebuffer.width,
                        height: framebuffer.height,
                    })
                    .into();
                match &framebuffer.backing {
                    FramebufferBacking::Dumb(buf) => {
                        let req = Dma::new(XferToHost2d::new(
                            buf.id,
                            GpuRect {
                                x: 0,
                                y: 0,
                                width: framebuffer.width,
                                height: framebuffer.height,
                            },
                            0,
                        ))
                        .unwrap();
                        let header = self.send_request(req).await.unwrap();
                        assert_eq!(header.ty, CommandTy::RespOkNodata);

                        if self.displays[scanout_id as usize].active_resource != Some(buf.id) {
                            let scanout_request = Dma::new(SetScanout::new(
                                scanout_id,
                                buf.id,
                                GpuRect::new(0, 0, framebuffer.width, framebuffer.height),
                            ))
                            .unwrap();
                            let header = self.send_request(scanout_request).await.unwrap();
                            assert_eq!(header.ty, CommandTy::RespOkNodata);
                            self.displays[scanout_id as usize].active_resource = Some(buf.id);
                            self.displays[scanout_id as usize].active_backing =
                                Some(ActiveBacking::Dumb(buf.clone()));
                        }

                        let flush = ResourceFlush::new(buf.id, flush_rect);
                        let header = self.send_request(Dma::new(flush).unwrap()).await.unwrap();
                        assert_eq!(header.ty, CommandTy::RespOkNodata);
                    }
                    FramebufferBacking::Blob { blob, offset, .. } => {
                        let format = crate::flip::virtio_gpu_format(framebuffer.pixel_format)
                            .ok_or(syscall::Error::new(EINVAL))?;
                        if let Some(render) = self.render.as_mut() {
                            render.flush_submits_async().await;
                        }
                        let res_id = ResourceId::from_raw(blob.res_id());
                        let rect = GpuRect::new(0, 0, framebuffer.width, framebuffer.height);
                        let scanout_request = Dma::new(SetScanoutBlob::new(
                            scanout_id,
                            res_id,
                            rect,
                            framebuffer.width,
                            framebuffer.height,
                            format,
                            framebuffer.pitch,
                            *offset,
                        ))
                        .unwrap();
                        let header = self.send_request(scanout_request).await.unwrap();
                        if header.ty != CommandTy::RespOkNodata {
                            return Err(syscall::Error::new(
                                if header.ty == CommandTy::RespErrOutOfMemory {
                                    ENOMEM
                                } else {
                                    EINVAL
                                },
                            ));
                        }
                        self.displays[scanout_id as usize].active_resource = Some(res_id);
                        self.displays[scanout_id as usize].active_backing =
                            Some(ActiveBacking::Blob(blob.clone()));

                        let flush = ResourceFlush::new(res_id, flush_rect);
                        let header = self.send_request(Dma::new(flush).unwrap()).await.unwrap();
                        if header.ty != CommandTy::RespOkNodata {
                            return Err(syscall::Error::new(EIO));
                        }
                    }
                }
            }

            *plane.state.lock().unwrap() = new_plane_state;

            Ok(())
        })
    }
}

pub struct GpuScheme {}

impl<'a> GpuScheme {
    pub fn new(
        unique: String,
        config: &'a mut GpuConfig,
        control_queue: Arc<Queue>,
        cursor_queue: Arc<Queue>,
        transport: Arc<dyn Transport>,
        has_edid: bool,
        features: crate::render::Features,
        host_visible_window: Option<virtio_core::SharedMemoryRegion>,
        waker: Waker,
    ) -> Result<GraphicsScheme<VirtGpuAdapter<'a>>, Error> {
        let (unref_tx, unref_rx) = mpsc::channel();
        let render = crate::render::VirtGpuRender::new(
            control_queue.clone(),
            features,
            config.num_capsets.get(),
            host_visible_window,
            waker.clone(),
        );
        let adapter = VirtGpuAdapter {
            unique,
            config,
            control_queue,
            cursor_queue,
            transport,
            has_edid,
            unref_tx,
            unref_rx,
            displays: vec![],
            hidden_cursor: None,
            pending_frames: VecDeque::new(),
            frame_waker: waker.clone(),
            render,
        };

        Ok(GraphicsScheme::new_with_waker(
            adapter,
            "display.virtio-gpu".to_owned(),
            false,
            waker,
        ))
    }
}
