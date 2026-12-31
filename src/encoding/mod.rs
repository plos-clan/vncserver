mod batch;
mod compression;
mod format;
mod h264;
mod layout;
mod palette;
mod planar;
mod selection;
mod surface;
mod tight;
mod zrle;

use crate::frame::{Image, ImageRegion, Rect, Rgba};
pub(crate) use batch::{Batch, BatchPlan, Encoded, Fidelity, History, JpegMode};
use compression::Algorithm;
pub(crate) use compression::{Effort, Level, ZstdFrame};
pub(crate) use format::PixelFormat;
pub(crate) use h264::{FrameKind, Progress, Video, VideoCost};
pub(crate) use h264::{Picture, VideoBudget, VideoFrame, VideoRegion};
use layout::{Analysis, Layout};
use planar::Planar;
pub(crate) use selection::Selection;
use selection::{Options, Still};
pub(crate) use surface::Surface;
use tight::TightEncoder;
use zrle::ZrleEncoder;

pub(crate) const ENCODING_COPY_RECT: i32 = 1;
const PLANAR: i32 = i32::from_be_bytes(*b"VPD1");
pub(crate) const PAGE: i32 = i32::from_be_bytes(*b"VPG2");
pub(crate) const ENCODING_H264: i32 = 50;

#[derive(Default)]
pub(crate) struct Encoder {
    pub(crate) video: Option<Video>,
    pub(crate) copy_rect: bool,
    pub(crate) pages: bool,
    planar: Planar,
    density: batch::Density,
    options: Options,
    format: PixelFormat,
    layout: Layout,
    crop: Vec<Rgba>,
    zrle: ZrleEncoder,
    tight: TightEncoder,
}

impl Encoder {
    pub(crate) fn configure(
        &mut self,
        pixel_format: Option<PixelFormat>,
        selection: Option<Selection>,
    ) {
        if let Some(format) = pixel_format {
            self.format = format;
        }
        if let Some(selected) = selection {
            self.options = selected.options;
            self.pages = selected.pages;
            self.copy_rect = selected.copy_rect;
            self.video = selected
                .video
                .then(|| Video::new(self.options.quality.unwrap_or(6)));
        }
        self.tight.reset = true;
    }

    pub(crate) fn invalidate(&mut self, region: Rect) {
        self.tight.reset = true;
        if let Some(video) = &mut self.video {
            video.invalidate(region);
        }
    }

    pub(crate) fn feedback(
        &mut self,
        image: Image<'_>,
        output: &mut bytes::BytesMut,
        generation: Option<u32>,
    ) -> std::io::Result<()> {
        use bytes::BufMut;
        if let Some(id) = generation {
            output.put_i32(PAGE);
            output.put_u32(id);
        } else {
            output.put_i32(PLANAR);
        }
        self.planar.encode(image.into(), Level::Fastest, output)
    }

    pub(crate) fn planar_enabled(&self) -> bool {
        self.options.planar
            && self.format == PixelFormat::RGBA32
            && self.options.primary == Still::Tight(Algorithm::Zstd)
    }

    pub(crate) fn tile_limit(&self) -> usize {
        if self.options.primary == Still::Raw && self.options.quality.is_none() {
            return usize::MAX;
        }
        192 * 1024
    }

    pub(crate) fn independent(&self) -> bool {
        !matches!(self.options.primary, Still::Zrle(_))
    }

    pub(crate) fn minimum_batch(&self) -> usize {
        match self.options.primary {
            Still::Raw => 128 + 4,
            Still::Tight(_) => 128 + 16 * 8 * 4,
            Still::Zrle(_) => 128 + 64 * 6,
        }
    }

    pub(crate) fn uniform(&self, image: Image<'_>) -> Option<Surface> {
        if !matches!(self.options.primary, Still::Tight(_)) {
            return None;
        }
        if image.pixels.first() != image.pixels.last() {
            return None;
        }
        ImageRegion::from(image).solid().map(Surface::Solid)
    }

    pub(crate) fn layout(&mut self, src: Image<'_>, native: bool) -> &[(Rect, Surface)] {
        let zstd = self.options.primary == Still::Tight(Algorithm::Zstd);
        let jpeg = self.options.jpeg_quality(self.format).is_some();
        let analysis = if jpeg && !native {
            Analysis::Multiscale
        } else if zstd || jpeg {
            Analysis::Spatial
        } else {
            Analysis::Whole
        };
        self.layout.split_zones(src, analysis)
    }
}
