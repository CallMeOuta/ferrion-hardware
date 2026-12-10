// SPDX-License-Identifier: GPL-2.0-only AND MIT
use std::convert::TryInto;
use std::ptr::{self, NonNull};

use driver_graphics::kms::connector::{KmsConnectorDriver, KmsConnectorStatus};
use driver_graphics::kms::crtc::{KmsCrtc, KmsCrtcState};
use driver_graphics::kms::objects::{KmsObjectId, KmsObjects};
use driver_graphics::kms::plane::{KmsPlane, KmsPlaneState};
use driver_graphics::{Buffer, Damage, DumbBufferConfig, GraphicsAdapter};
use libredox::call::MmapArgs;
use libredox::flag::{MAP_PRIVATE, PROT_READ, PROT_WRITE};
use syscall::{Error, EINVAL, ENOMEM, PAGE_SIZE};

#[derive(Debug)]
pub struct FbAdapter {
    pub framebuffers: Vec<FrameBuffer>,
}

#[derive(Debug)]
pub struct Connector {
    width: u32,
    height: u32,
    framebuffer_id: usize,
}

impl KmsConnectorDriver for Connector {
    type State = ();
}

impl GraphicsAdapter for FbAdapter {
    type Connector = Connector;
    type Crtc = ();
    type Plane = ();

    type Buffer = GraphicScreen;
    type Framebuffer = ();

    fn name(&self) -> &'static [u8] {
        b"vesad"
    }

    fn desc(&self) -> &'static [u8] {
        b"VESA"
    }

    fn init(&mut self, objects: &mut KmsObjects<Self>) {
        for (framebuffer_id, framebuffer) in self.framebuffers.iter().enumerate() {
            let (crtc, _primary_plane_id) = objects.add_crtc((), (), (), (), None);

            objects.add_connector(
                driver_graphics::kms::connector::DRM_MODE_CONNECTOR_Unknown,
                Connector {
                    width: framebuffer.width as u32,
                    height: framebuffer.height as u32,
                    framebuffer_id,
                },
                (),
                &[crtc],
            );
        }
    }

    fn get_unique(&self) -> String {
        format!("vesad:{:x}", self.framebuffers[0].phys)
    }

    fn min_max_fb_size(&self) -> (u32, u32, u32, u32) {
        (0, 16384, 0, 16384)
    }

    fn dumb_buffer_config(&self) -> Option<DumbBufferConfig> {
        Some(DumbBufferConfig {
            preferred_depth: 24,
            prefer_shadow: false,
        })
    }

    fn cursor_size(&self) -> Option<(u64, u64)> {
        None
    }

    fn probe_connector(
        &mut self,
        objects: &mut KmsObjects<Self>,
        id: KmsObjectId,
    ) -> syscall::Result<()> {
        let mut connector = objects.get_connector(id)?.lock().unwrap();
        let connector = &mut *connector;
        connector.connection = KmsConnectorStatus::Connected;
        connector.update_from_size(connector.driver_data.width, connector.driver_data.height);
        Ok(())
    }

    fn create_dumb_buffer(
        &mut self,
        width: u32,
        height: u32,
    ) -> syscall::Result<(Self::Buffer, u32)> {
        Ok((
            GraphicScreen::new(width as usize, height as usize)?,
            width * 4,
        ))
    }

    fn map_dumb_buffer(&mut self, framebuffer: &Self::Buffer) -> *mut u8 {
        framebuffer.ptr.as_ptr().cast::<u8>()
    }

    fn create_framebuffer(&mut self, _buffer: &Self::Buffer) -> Self::Framebuffer {
        ()
    }

    fn set_crtc(
        &mut self,
        _objects: &KmsObjects<Self>,
        crtc: &KmsCrtc<Self>,
        state: KmsCrtcState<Self>,
        _connector_ids: &[KmsObjectId],
    ) -> syscall::Result<()> {
        *crtc.state.lock().unwrap() = state;
        Ok(())
    }

    fn set_plane(
        &mut self,
        objects: &KmsObjects<Self>,
        plane: &KmsPlane<Self>,
        new_plane_state: KmsPlaneState<Self>,
        damage: Option<Damage>,
    ) -> syscall::Result<()> {
        let Some(crtc_id) = new_plane_state.crtc_id else {
            return Ok(());
        };

        for connector in objects.connectors() {
            let connector = connector.lock().unwrap();

            if connector.state.crtc_id != crtc_id {
                continue;
            }

            let framebuffer_id = connector.driver_data.framebuffer_id;
            let framebuffer = &mut self.framebuffers[framebuffer_id];

            if let Some(buffer) = &new_plane_state.fb {
                if let Some(dumb) = buffer.dumb_buffer() {
                    dumb.sync(framebuffer, damage);
                }
            } else {
                let onscreen_ptr = framebuffer.onscreen as *mut u32; // FIXME use as_mut_ptr once stable
                for row in 0..framebuffer.height {
                    unsafe {
                        ptr::write_bytes(
                            onscreen_ptr.add(row * framebuffer.stride),
                            0,
                            framebuffer.width,
                        );
                    }
                }
            }
        }

        *plane.state.lock().unwrap() = new_plane_state;

        Ok(())
    }
}

#[derive(Debug)]
pub struct FrameBuffer {
    pub onscreen: *mut [u32],
    pub phys: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

impl FrameBuffer {
    pub unsafe fn new(phys: usize, width: usize, height: usize, stride: usize) -> Self {
        let size = stride * height;
        let virt = common::physmap(
            phys,
            size * 4,
            common::Prot {
                read: true,
                write: true,
            },
            common::MemoryType::WriteCombining,
        )
        .expect("vesad: failed to map framebuffer") as *mut u32;

        let onscreen = ptr::slice_from_raw_parts_mut(virt, size);

        Self {
            onscreen,
            phys,
            width,
            height,
            stride,
        }
    }

    pub unsafe fn parse(var: &str) -> Option<Self> {
        fn parse_number(part: &str) -> Option<usize> {
            let (start, radix) = if part.starts_with("0x") {
                (2, 16)
            } else {
                (0, 10)
            };
            match usize::from_str_radix(&part[start..], radix) {
                Ok(ok) => Some(ok),
                Err(err) => {
                    eprintln!("vesad: failed to parse '{}': {}", part, err);
                    None
                }
            }
        }

        let mut parts = var.split(',');
        let phys = parse_number(parts.next()?)?;
        let width = parse_number(parts.next()?)?;
        let height = parse_number(parts.next()?)?;
        let stride = parse_number(parts.next()?)?;
        Some(Self::new(phys, width, height, stride))
    }
}

#[derive(Debug)]
pub struct GraphicScreen {
    width: usize,
    height: usize,
    ptr: NonNull<[u32]>,
    mapped_len: usize,
}

impl GraphicScreen {
    fn new(width: usize, height: usize) -> syscall::Result<GraphicScreen> {
        let len = width.checked_mul(height).ok_or(Error::new(EINVAL))?;
        let byte_len = len
            .checked_mul(size_of::<u32>())
            .ok_or(Error::new(EINVAL))?;
        if byte_len == 0 {
            return Err(Error::new(EINVAL));
        }
        let mapped_len = byte_len
            .checked_next_multiple_of(PAGE_SIZE)
            .ok_or(Error::new(EINVAL))?;
        assert!(mapped_len >= byte_len);
        assert!(mapped_len % PAGE_SIZE == 0);
        let raw = unsafe {
            libredox::call::mmap(MmapArgs {
                addr: ptr::null_mut(),
                length: mapped_len,
                prot: PROT_READ | PROT_WRITE,
                flags: MAP_PRIVATE,
                fd: !0,
                offset: 0,
            })
        }
        .map_err(|err| Error::new(err.errno()))?;
        let ptr = ptr::slice_from_raw_parts_mut(raw.cast::<u32>(), len);
        let ptr = NonNull::new(ptr).ok_or(Error::new(ENOMEM))?;

        Ok(GraphicScreen {
            width,
            height,
            ptr,
            mapped_len,
        })
    }
}

impl Drop for GraphicScreen {
    fn drop(&mut self) {
        assert!(self.mapped_len % PAGE_SIZE == 0);
        unsafe {
            let _ = libredox::call::munmap(self.ptr.as_ptr().cast(), self.mapped_len);
        }
    }
}

impl Buffer for GraphicScreen {
    fn size(&self) -> usize {
        self.width * self.height * 4
    }
}

impl GraphicScreen {
    fn sync(&self, framebuffer: &mut FrameBuffer, sync_rect: Option<Damage>) {
        let sync_rect = sync_rect.unwrap_or(Damage {
            x: 0,
            y: 0,
            width: self.width.try_into().unwrap(),
            height: self.height.try_into().unwrap(),
        });

        let start_x: usize = sync_rect.x.try_into().unwrap();
        let start_y: usize = sync_rect.y.try_into().unwrap();
        let w: usize = sync_rect.width.try_into().unwrap();
        let h: usize = sync_rect.height.try_into().unwrap();

        let offscreen_ptr = self.ptr.as_ptr() as *mut u32;
        let onscreen_ptr = framebuffer.onscreen as *mut u32; // FIXME use as_mut_ptr once stable

        for row in start_y..start_y + h {
            unsafe {
                ptr::copy(
                    offscreen_ptr.add(row * self.width + start_x),
                    onscreen_ptr.add(row * framebuffer.stride + start_x),
                    w,
                );
            }
        }
    }
}
