use memmap2::MmapMut;
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use smallvec::SmallVec;
use std::io::Result;
use std::os::fd::AsFd;

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format, WlShm};

use super::Queue;
use crate::frame::{BgraImage, Rect, RowOrder};
use crate::server::Desktop;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    pub(super) bounds: Rect,
    stride: u32,
    format: Format,
}

impl Layout {
    pub(super) fn new(size: [u32; 2], stride: u32, format: Format) -> Option<Self> {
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

const MAX_DAMAGE_RECTS: usize = 16;
const MERGE_SLACK: i64 = 4096;

pub(super) struct ShmBuffer {
    pixels: MmapMut,
    pub(super) proxy: WlBuffer,
    pub(super) layout: Layout,
    damage: SmallVec<[Rect; MAX_DAMAGE_RECTS]>,
    pub(super) order: Option<RowOrder>,
}

impl ShmBuffer {
    pub(super) fn prepare<'a>(
        slot: &'a mut Option<Self>,
        layout: Layout,
        shm: &WlShm,
        queue: &Queue,
    ) -> Result<&'a mut Self> {
        if slot.as_ref().is_some_and(|buffer| buffer.layout == layout) {
            return Ok(slot.as_mut().unwrap());
        }
        let bounds = layout.bounds;
        let size = layout.stride * u32::from(bounds.height);
        let fd = memfd_create("capture", MemfdFlags::CLOEXEC)?;
        ftruncate(&fd, u64::from(size))?;
        let pixels = unsafe { MmapMut::map_mut(&fd)? };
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
        let buffer = Self {
            pixels,
            proxy,
            layout,
            damage: SmallVec::new(),
            order: None,
        };
        Ok(slot.insert(buffer))
    }

    pub(super) fn damage(&mut self, [x, y, w, h]: [i64; 4]) {
        let bounds = self.layout.bounds;
        let right = (x + w).min(i64::from(bounds.width));
        let bottom = (y + h).min(i64::from(bounds.height));
        let x = x.max(0);
        let y = y.max(0);
        if right <= x || bottom <= y {
            return;
        }
        let rect = Rect::new(x as u16, y as u16, (right - x) as u16, (bottom - y) as u16);
        let cost = |other: Rect| {
            other.union(rect).area() as i64 - other.area() as i64 - rect.area() as i64
        };
        let must_merge = self.damage.len() >= MAX_DAMAGE_RECTS;
        if let Some(other) = self.damage.iter_mut().min_by_key(|r| cost(**r))
            && (must_merge || cost(*other) <= MERGE_SLACK)
        {
            *other = other.union(rect);
        } else {
            self.damage.push(rect);
        }
    }

    pub(super) fn publish(&mut self, sink: &mut Desktop, order: RowOrder) -> Result<()> {
        let bounds = self.layout.bounds;
        let size = [bounds.width, bounds.height];
        let stride = self.layout.stride as usize;
        let image = BgraImage::new(&self.pixels, size, stride, order)?;
        if self.order != Some(order) {
            sink.publish(image, &[bounds]);
            self.order = Some(order);
        } else if !self.damage.is_empty() {
            sink.publish(image, &self.damage);
        }
        self.damage.clear();
        Ok(())
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.proxy.destroy();
    }
}
