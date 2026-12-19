use memmap2::MmapMut;
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use std::os::fd::AsFd;
use vncserver::rect::Rect;
use vncserver::server::{Framebuffer, framebuffer::BgraImage};

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{QueueHandle, delegate_noop};

use super::Capture;
use super::damage::DamageTracker;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub bounds: Rect,
    stride: u32,
    format: Format,
}

impl Layout {
    pub fn new(size: [u32; 2], stride: u32, format: Format) -> Option<Self> {
        let [w, h] = size;
        let width = u16::try_from(w).ok()?;
        let height = u16::try_from(h).ok()?;
        if width == 0 || height == 0 || stride < w * 4 {
            return None;
        }
        i32::try_from(stride.checked_mul(h)?).ok()?;
        Some(Self {
            bounds: Rect::new(0, 0, width, height),
            stride,
            format,
        })
    }
}

pub(super) struct ShmBuffer {
    pixels: MmapMut,
    pub proxy: WlBuffer,
    pub layout: Layout,
    pub damage: DamageTracker,
    pub orientation: Option<bool>,
}

impl ShmBuffer {
    pub fn prepare<'a>(
        slot: &'a mut Option<Self>,
        layout: Layout,
        shm: &WlShm,
        queue: &QueueHandle<Capture>,
    ) -> &'a mut Self {
        let slot = match slot {
            Some(buffer) if buffer.layout == layout => return buffer,
            slot => slot,
        };
        let bounds = layout.bounds;
        let size = layout.stride * u32::from(bounds.height);
        let fd = memfd_create("capture", MemfdFlags::CLOEXEC).expect("memfd_create");
        ftruncate(&fd, u64::from(size)).expect("ftruncate");
        let pixels = unsafe { MmapMut::map_mut(&fd).expect("mmap") };
        let pool = shm.create_pool(fd.as_fd(), size as i32, queue, ());
        let proxy = pool.create_buffer(
            0,
            i32::from(bounds.width),
            i32::from(bounds.height),
            layout.stride as i32,
            layout.format,
            queue,
            (),
        );
        pool.destroy();
        slot.insert(Self {
            pixels,
            proxy,
            layout,
            damage: DamageTracker::default(),
            orientation: None,
        })
    }

    pub fn publish(&mut self, framebuffer: &Framebuffer, inverted: bool) {
        let bounds = self.layout.bounds;
        let image = BgraImage {
            data: &self.pixels,
            width: bounds.width,
            height: bounds.height,
            stride: self.layout.stride as usize,
            inverted,
        };
        let full = self.orientation.replace(inverted) != Some(inverted);
        self.damage.publish(full.then_some(bounds), |regions| {
            framebuffer
                .publish_bgra(image, regions)
                .expect("publish capture");
        });
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}

delegate_noop!(Capture: ignore WlShmPool);
delegate_noop!(Capture: ignore WlBuffer);
