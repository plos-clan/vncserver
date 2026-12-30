use std::io::{ErrorKind, Result};
use std::sync::Arc;

use super::{Image, Rect, Rgba};

#[derive(Default)]
pub(crate) struct Snapshot {
    packed: Vec<Rgba>,
    shared: Option<(Arc<Vec<Rgba>>, u16)>,
}

impl Snapshot {
    pub(crate) fn share(&mut self, pixels: &Arc<Vec<Rgba>>, pitch: u16) {
        self.packed.clear();
        self.shared = Some((Arc::clone(pixels), pitch));
    }

    pub(crate) fn reset(&mut self) -> &mut Vec<Rgba> {
        self.shared = None;
        self.packed.clear();
        &mut self.packed
    }

    pub(crate) fn revise(&mut self, rect: Rect, image: Image<'_>, regions: &[Rect]) {
        let mut pixels = self.packed.as_mut_slice();
        for &area in regions {
            let (target, rest) = pixels.split_at_mut(area.area());
            pixels = rest;
            let Some(overlap) = area.intersect(rect) else {
                continue;
            };
            let to = overlap.relative_to(area);
            let stride = usize::from(area.width);
            let start = usize::from(to.y) * stride + usize::from(to.x);
            let rows = image.rows(overlap.relative_to(rect));
            for (source, row) in rows.zip(target[start..].chunks_mut(stride)) {
                row[..source.len()].copy_from_slice(source);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FrameSource {
    pub(crate) rect: Rect,
    offset: usize,
}

impl FrameSource {
    pub(crate) fn regions(rects: &[Rect]) -> impl Iterator<Item = Self> {
        let mut offset = 0;
        rects.iter().map(move |&rect| {
            let source = Self { rect, offset };
            offset += rect.area();
            source
        })
    }

    pub(crate) fn image(self, pixels: &Snapshot) -> Result<Image<'_>> {
        if let Some((data, pitch)) = &pixels.shared {
            return Image::window(data, *pitch, self.rect);
        }
        let end = self.offset + self.rect.area();
        let data = pixels
            .packed
            .get(self.offset..end)
            .ok_or(ErrorKind::InvalidInput)?;
        Image::new(data, self.rect.width, self.rect.height)
    }
}
