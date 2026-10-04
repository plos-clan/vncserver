// Copyright 2025 Dustin McAfee
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Notify, RwLock, RwLockReadGuard};

use crate::rect::Rect;

#[derive(Default)]
struct PendingRegions {
    regions: Vec<Rect>,
    spare: Vec<Rect>,
}

#[derive(Default)]
pub(crate) struct DamageQueue {
    pending: Mutex<PendingRegions>,
    pub notify: Notify,
}

impl DamageQueue {
    pub fn add(&self, mut region: Rect) {
        if region.area() == 0 {
            return;
        }
        let mut pending = self.pending.lock().expect("damage regions");
        let regions = &mut pending.regions;
        let mut index = 0;
        while index < regions.len() {
            let existing = regions[index];
            let union = region.union(existing);
            if union.area() <= region.area() + existing.area() {
                region = union;
                regions.swap_remove(index);
                index = 0;
            } else {
                index += 1;
            }
        }
        if regions.len() < 16 {
            regions.push(region);
        } else {
            let closest = regions
                .iter_mut()
                .min_by_key(|existing| existing.union(region).area() - existing.area())
                .expect("pending regions");
            *closest = closest.union(region);
        }
        drop(pending);
        self.notify.notify_one();
    }

    pub fn take(&self, request: Rect, output: &mut Vec<Rect>) {
        output.clear();
        let mut pending = self.pending.lock().expect("damage regions");
        let PendingRegions { regions, spare } = &mut *pending;
        spare.clear();
        for region in regions.drain(..) {
            if let Some(overlap) = region.intersect(request) {
                output.push(overlap);
            }
            region.subtract(request, spare);
        }
        std::mem::swap(regions, spare);
    }

    pub fn reset(&self, bounds: Rect) {
        self.pending.lock().expect("damage regions").regions.clear();
        self.add(bounds);
    }
}

struct Shared {
    size: AtomicU32,
    pixels: RwLock<Vec<u8>>,
    receivers: Mutex<Vec<Weak<DamageQueue>>>,
}

#[derive(Clone)]
pub struct Framebuffer {
    shared: Arc<Shared>,
}

pub(crate) struct Frame<'a> {
    pixels: RwLockReadGuard<'a, Vec<u8>>,
    pub bounds: Rect,
}

impl Frame<'_> {
    pub fn copy_rect(&self, rect: Rect, output: &mut Vec<u8>) {
        assert_eq!(rect.intersect(self.bounds), Some(rect));
        output.clear();
        output.reserve(rect.area() * 4);
        let stride = usize::from(self.bounds.width) * 4;
        let row_bytes = usize::from(rect.width) * 4;
        let start = usize::from(rect.y) * stride + usize::from(rect.x) * 4;
        for row in 0..usize::from(rect.height) {
            let offset = start + row * stride;
            output.extend_from_slice(&self.pixels[offset..offset + row_bytes]);
        }
    }
}

impl Framebuffer {
    pub fn new(width: u16, height: u16) -> Self {
        assert!(width > 0 && height > 0);
        let shared = Shared {
            size: AtomicU32::new(u32::from(width) << 16 | u32::from(height)),
            pixels: RwLock::new(vec![0; usize::from(width) * usize::from(height) * 4]),
            receivers: Mutex::new(Vec::new()),
        };
        Self {
            shared: Arc::new(shared),
        }
    }

    pub fn width(&self) -> u16 {
        (self.shared.size.load(Ordering::Acquire) >> 16) as u16
    }

    pub fn height(&self) -> u16 {
        self.shared.size.load(Ordering::Acquire) as u16
    }

    pub(crate) async fn read(&self) -> Frame<'_> {
        let pixels = self.shared.pixels.read().await;
        let bounds = Rect::new(0, 0, self.width(), self.height());
        Frame { pixels, bounds }
    }

    pub(crate) fn subscribe(&self) -> Arc<DamageQueue> {
        let queue = Arc::new(DamageQueue::default());
        let mut receivers = self.shared.receivers.lock().expect("receivers");
        receivers.retain(|receiver| receiver.strong_count() != 0);
        receivers.push(Arc::downgrade(&queue));
        queue
    }

    fn publish(&self, region: Rect, resized: bool) {
        let mut receivers = self.shared.receivers.lock().expect("receivers");
        receivers.retain(|receiver| {
            let Some(queue) = receiver.upgrade() else {
                return false;
            };
            if resized {
                queue.reset(region);
            } else {
                queue.add(region);
            }
            true
        });
    }

    pub async fn update_cropped(
        &self,
        data: &[u8],
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        let region = Rect::new(x, y, width, height);
        if data.len() != region.area() * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "crop size"));
        }
        let mut pixels = self.shared.pixels.write().await;
        let bounds = Rect::new(0, 0, self.width(), self.height());
        if region.right() > bounds.right() || region.bottom() > bounds.bottom() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "crop bounds"));
        }
        if region.area() == 0 {
            return Ok(());
        }
        let stride = usize::from(bounds.width) * 4;
        let row_bytes = usize::from(width) * 4;
        let start = usize::from(y) * stride + usize::from(x) * 4;
        for (row, source) in data.chunks_exact(row_bytes).enumerate() {
            let offset = start + row * stride;
            pixels[offset..offset + row_bytes].copy_from_slice(source);
        }
        self.publish(region, false);
        Ok(())
    }

    pub async fn resize(&self, width: u16, height: u16) -> io::Result<()> {
        if width == 0 || height == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty size"));
        }
        let mut pixels = self.shared.pixels.write().await;
        let old_width = usize::from(self.width());
        let old_height = usize::from(self.height());
        if (old_width, old_height) == (usize::from(width), usize::from(height)) {
            return Ok(());
        }
        let bounds = Rect::new(0, 0, width, height);
        let mut resized = vec![0; bounds.area() * 4];
        let row_bytes = old_width.min(usize::from(width)) * 4;
        for row in 0..old_height.min(usize::from(height)) {
            let source = row * old_width * 4;
            let target = row * usize::from(width) * 4;
            resized[target..target + row_bytes]
                .copy_from_slice(&pixels[source..source + row_bytes]);
        }
        *pixels = resized;
        let size = u32::from(width) << 16 | u32::from(height);
        self.shared.size.store(size, Ordering::Release);
        self.publish(bounds, true);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    #[test]
    fn clipped_requests_keep_unsent_damage() {
        let queue = DamageQueue::default();
        let full = Rect::new(0, 0, 10, 10);
        let center = Rect::new(2, 2, 6, 6);
        queue.add(full);
        let mut sent = Vec::new();
        queue.take(center, &mut sent);
        assert_eq!(sent, [center]);
        queue.take(center, &mut sent);
        assert!(sent.is_empty());
        queue.take(full, &mut sent);
        assert_eq!(sent.iter().map(|rect| rect.area()).sum::<usize>(), 64);
        assert!(sent.iter().all(|rect| rect.intersect(center).is_none()));
        queue.take(full, &mut sent);
        assert!(sent.is_empty());
    }

    #[test]
    fn merging_is_transitive_and_bounds_pending_rectangles() {
        let queue = DamageQueue::default();
        queue.add(Rect::new(0, 0, 2, 1));
        queue.add(Rect::new(4, 0, 2, 1));
        queue.add(Rect::new(2, 0, 2, 1));
        let mut sent = Vec::new();
        queue.take(Rect::new(0, 0, 6, 1), &mut sent);
        assert_eq!(sent, [Rect::new(0, 0, 6, 1)]);
        for x in (0..100).step_by(2) {
            queue.add(Rect::new(x, 0, 1, 1));
        }
        let pending = queue.pending.lock().unwrap();
        assert!(pending.regions.len() <= 16);
    }

    #[test]
    fn randomized_damage_and_partial_requests_never_lose_pixels() {
        let queue = DamageQueue::default();
        let mut expected = [false; 32 * 32];
        let mut sent = Vec::new();
        let mut rng = StdRng::seed_from_u64(5);
        for step in 0..1000 {
            let x = rng.random_range(0..32);
            let y = rng.random_range(0..32);
            let width = rng.random_range(1..=32 - x);
            let height = rng.random_range(1..=32 - y);
            let region = Rect::new(x, y, width, height);
            if step % 2 == 0 {
                queue.add(region);
                for (index, dirty) in expected.iter_mut().enumerate() {
                    let pixel = Rect::new((index % 32) as u16, (index / 32) as u16, 1, 1);
                    *dirty |= region.intersect(pixel).is_some();
                }
                continue;
            }
            queue.take(region, &mut sent);
            for (index, dirty) in expected.iter_mut().enumerate() {
                let pixel = Rect::new((index % 32) as u16, (index / 32) as u16, 1, 1);
                if *dirty && region.intersect(pixel).is_some() {
                    assert!(sent.iter().any(|rect| rect.intersect(pixel).is_some()));
                    *dirty = false;
                }
            }
        }
        queue.take(Rect::new(0, 0, 32, 32), &mut sent);
        for (index, dirty) in expected.into_iter().enumerate() {
            let pixel = Rect::new((index % 32) as u16, (index / 32) as u16, 1, 1);
            assert!(!dirty || sent.iter().any(|rect| rect.intersect(pixel).is_some()));
        }
    }

    #[tokio::test]
    async fn cropped_updates_validate_bounds_and_exact_lengths() {
        let framebuffer = Framebuffer::new(2, 2);
        let queue = framebuffer.subscribe();
        assert!(
            framebuffer
                .update_cropped(&[1; 3], 0, 0, 1, 1)
                .await
                .is_err()
        );
        assert!(
            framebuffer
                .update_cropped(&[1; 4], 2, 0, 1, 1)
                .await
                .is_err()
        );
        framebuffer
            .update_cropped(&[1, 2, 3, 4], 1, 1, 1, 1)
            .await
            .unwrap();
        let mut sent = Vec::new();
        queue.take(Rect::new(0, 0, 2, 2), &mut sent);
        assert_eq!(sent, [Rect::new(1, 1, 1, 1)]);
        let mut pixels = Vec::new();
        let frame = framebuffer.read().await;
        frame.copy_rect(frame.bounds, &mut pixels);
        let expected = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3, 4];
        assert_eq!(pixels, expected);
    }

    #[tokio::test]
    async fn resizing_preserves_pixels_and_replaces_old_damage() {
        let framebuffer = Framebuffer::new(2, 2);
        let queue = framebuffer.subscribe();
        framebuffer
            .update_cropped(&[1; 16], 0, 0, 2, 2)
            .await
            .unwrap();
        framebuffer.resize(1, 3).await.unwrap();
        let frame = framebuffer.read().await;
        assert_eq!(frame.bounds, Rect::new(0, 0, 1, 3));
        assert_eq!(&*frame.pixels, &[1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0]);
        let mut sent = Vec::new();
        queue.take(frame.bounds, &mut sent);
        assert_eq!(sent, [frame.bounds]);
    }
}
