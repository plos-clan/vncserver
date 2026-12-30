use std::io;
use std::ops::Range;

use super::{Columns, Rect, Rgba};

type Bgra = [u8; 4];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RowOrder {
    TopDown,
    BottomUp,
}

pub struct BgraImage<'a> {
    data: &'a [u8],
    pub(crate) bounds: Rect,
    stride: usize,
    order: RowOrder,
}

impl<'a> BgraImage<'a> {
    pub fn new(
        data: &'a [u8],
        [width, height]: [u16; 2],
        stride: usize,
        order: RowOrder,
    ) -> io::Result<Self> {
        let bounds = Rect::new(0, 0, width, height);
        let row = usize::from(width) * size_of::<Bgra>();
        if bounds.area() == 0 || stride < row {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let last = usize::from(height - 1);
        let start = last.checked_mul(stride);
        let end = start.and_then(|offset| offset.checked_add(row));
        let len = end
            .filter(|&n| n <= data.len())
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            data: &data[..len],
            bounds,
            stride,
            order,
        })
    }

    fn line(&self, y: u16, x: usize, width: usize) -> &[Bgra] {
        let row = match self.order {
            RowOrder::TopDown => y,
            RowOrder::BottomUp => self.bounds.height - 1 - y,
        };
        let start = usize::from(row) * self.stride + x * size_of::<Bgra>();
        self.data[start..start + width * size_of::<Bgra>()]
            .as_chunks()
            .0
    }

    pub(crate) fn into_rgba(self) -> Vec<Rgba> {
        let width = usize::from(self.bounds.width);
        let mut pixels = Vec::with_capacity(self.bounds.area());
        for y in 0..self.bounds.height {
            let line = self.line(y, 0, width);
            pixels.extend(line.iter().copied().map(Scanline::rgba));
        }
        pixels
    }

    pub(crate) fn rows<'b>(
        &'b self,
        rect: Rect,
        pixels: &'b mut [Rgba],
        previous: Option<&'b [Rgba]>,
    ) -> impl Iterator<Item = Scanline<'b>> {
        let stride = usize::from(self.bounds.width);
        let x = usize::from(rect.x);
        let width = usize::from(rect.width);
        let offset = usize::from(rect.y) * stride + x;
        let rows = pixels[offset..].chunks_mut(stride);
        let lines = (rect.y..rect.y + rect.height).zip(rows);
        lines.map(move |(y, dst)| {
            let source = self.line(y, x, width);
            let reference = previous.map(|old| {
                let i = usize::from(y) * stride + x;
                &old[i..i + width]
            });
            Scanline {
                source,
                target: &mut dst[..width],
                reference,
                x: rect.x,
                y,
            }
        })
    }
}

pub(crate) struct Scanline<'a> {
    source: &'a [Bgra],
    target: &'a mut [Rgba],
    reference: Option<&'a [Rgba]>,
    x: u16,
    y: u16,
}

impl Scanline<'_> {
    pub(crate) fn copy(self) -> Option<Rect> {
        let span = Self::copy_changed(self.source, self.target, self.reference)?;
        let left = self.x + span.start as u16;
        Some(Rect::new(left, self.y, span.len() as u16, 1))
    }

    pub(crate) fn columns(self, bands: &mut [Option<Rect>]) {
        let blocks = self.source.chunks(Columns::LANES);
        let output = self.target.chunks_mut(Columns::LANES);
        for (index, (src, dst)) in blocks.zip(output).enumerate() {
            let start = index * Columns::LANES;
            let range = start..start + src.len();
            let previous = self.reference.map(|pixels| &pixels[range]);
            let Some(span) = Self::copy_changed(src, dst, previous) else {
                continue;
            };
            let x = self.x + (start + span.start) as u16;
            let line = Rect::new(x, self.y, span.len() as u16, 1);
            let band = &mut bands[index];
            *band = Some(band.map_or(line, |r| r.union(line)));
        }
    }

    fn changed(
        src: &[Bgra],
        dst: &[Rgba],
        color: impl Fn(Bgra) -> Rgba + Copy,
    ) -> Option<Range<usize>> {
        let last = src.len() - 1;
        if color(src[0]) != dst[0] && color(src[last]) != dst[last] {
            return Some(0..src.len());
        }
        const BLOCK: usize = 8;
        let equal = |(a, b): &(&[Bgra; BLOCK], &[Rgba; BLOCK])| a.map(color) == **b;
        let blocks = src.as_chunks::<BLOCK>().0.iter();
        let previous = dst.as_chunks::<BLOCK>().0;
        let prefix = blocks.zip(previous).take_while(equal).count() * BLOCK;
        if prefix == src.len() {
            return None;
        }
        let differs = |(&a, &b): (&Bgra, &Rgba)| color(a) != b;
        let mut rest = src[prefix..].iter().zip(&dst[prefix..]);
        let first = prefix + rest.position(differs)?;
        let blocks = src.as_rchunks::<BLOCK>().1.iter();
        let previous = dst.as_rchunks::<BLOCK>().1;
        let suffix = blocks.zip(previous).rev().take_while(equal).count() * BLOCK;
        let tail = first..src.len() - suffix;
        let mut end = src[tail.clone()].iter().zip(&dst[tail]);
        let last = first + end.rposition(differs)?;
        Some(first..last + 1)
    }

    fn copy_changed(
        src: &[Bgra],
        dst: &mut [Rgba],
        previous: Option<&[Rgba]>,
    ) -> Option<Range<usize>> {
        if let Some(old) = previous {
            Self::convert(src, dst);
            return Self::changed(dst, old, std::convert::identity);
        }
        let span = Self::changed(src, dst, Self::rgba)?;
        Self::convert(&src[span.clone()], &mut dst[span.clone()]);
        Some(span)
    }

    fn rgba([b, g, r, _]: Bgra) -> Rgba {
        [r, g, b, 255]
    }

    fn convert(src: &[Bgra], dst: &mut [Rgba]) {
        let (blocks, tail) = src.as_chunks::<16>();
        let (out, rest) = dst.as_chunks_mut::<16>();
        for (block, to) in blocks.iter().zip(out) {
            *to = block.map(Self::rgba);
        }
        for (&pixel, to) in tail.iter().zip(rest) {
            *to = Self::rgba(pixel);
        }
    }
}
