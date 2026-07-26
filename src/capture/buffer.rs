use memmap2::MmapMut;
use rustix::fs::{MemfdFlags, ftruncate, memfd_create};
use std::os::fd::AsFd;

use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_shm::{Format, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{QueueHandle, delegate_noop};

use crate::capture::Capture;

pub struct ShmBuffer {
    pub mmap: MmapMut,
    pub pool: WlShmPool,
    pub buffer: WlBuffer,
    pub format: Format,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub size: usize,
}

impl ShmBuffer {
    pub fn new(
        shm: &WlShm,
        queue_handle: &QueueHandle<Capture>,
        width: u32,
        height: u32,
        stride: u32,
        format: Format,
    ) -> Self {
        let size = stride as usize * height as usize;
        let fd = memfd_create("capture", MemfdFlags::CLOEXEC).expect("memfd_create");
        ftruncate(&fd, size as u64).expect("ftruncate");
        let mmap = unsafe { MmapMut::map_mut(&fd).expect("mmap") };
        let pool = shm.create_pool(fd.as_fd(), size as i32, queue_handle, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            queue_handle,
            (),
        );
        Self {
            mmap,
            pool,
            buffer,
            format,
            width,
            height,
            stride,
            size,
        }
    }

    pub fn compatible(&self, width: u32, height: u32, stride: u32, format: Format) -> bool {
        self.width == width
            && self.height == height
            && self.stride == stride
            && self.format == format
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
    }
}

delegate_noop!(Capture: ignore WlShmPool);
delegate_noop!(Capture: ignore WlBuffer);
