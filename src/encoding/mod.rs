mod batch;
mod compression;
mod format;
mod h264;
mod image;
mod layout;
mod palette;
mod planar;
mod selection;
mod tight;
mod zrle;

use crate::rect::Rect;
pub(crate) use batch::{Batch, BatchPlan, Encoded, Fidelity, Route, TileKind};
use compression::Algorithm;
pub(crate) use compression::Effort;
pub use format::PixelFormat;
use h264::Video;
pub(crate) use h264::{Picture, VideoBudget};
use image::Region;
pub(crate) use image::{Image, Rgba};
use layout::Layout;
pub(crate) use layout::Surface;
use planar::Planar;
pub(crate) use selection::Selection;
use selection::{Options, Still};
use tight::{JpegSettings, TightEncoder};
use zrle::ZrleEncoder;

pub(crate) const ENCODING_COPY_RECT: i32 = 1;
const PLANAR: i32 = i32::from_be_bytes(*b"VPD1");
pub(crate) const PAGE: i32 = i32::from_be_bytes(*b"VPG1");
pub(crate) const ENCODING_H264: i32 = 50;

#[derive(Default)]
pub(crate) struct Encoder {
    pub(crate) video: Option<Video>,
    pub(crate) copy_rect: bool,
    pub(crate) pages: bool,
    planar: Planar,
    options: Options,
    format: PixelFormat,
    layout: Layout,
    crop: Vec<Rgba>,
    zrle: ZrleEncoder,
    tight: TightEncoder,
}

impl Encoder {
    pub fn configure(&mut self, format: Option<PixelFormat>, codecs: Option<Selection>) {
        if let Some(format) = format {
            self.format = format;
        }
        if let Some(selected) = codecs {
            self.options = selected.options;
            self.pages = selected.pages;
            self.copy_rect = selected.copy_rect;
            self.video = selected
                .video
                .then(|| Video::new(self.options.quality.unwrap_or(6)));
        }
        self.tight.reset = true;
    }

    pub fn refresh_limit(&self) -> usize {
        if self.options.primary == Still::Raw && self.options.quality.is_none() {
            return usize::MAX;
        }
        let quality = self.options.quality.unwrap_or(6);
        usize::from(quality.clamp(3, 6)) * 32 * 1024
    }

    pub fn independent(&self) -> bool {
        !matches!(self.options.primary, Still::Zrle(_))
    }

    pub fn minimum_batch(&self) -> usize {
        match self.options.primary {
            Still::Raw => 128 + 4,
            Still::Tight(_) => 128 + 16 * 8 * 4,
            Still::Zrle(_) => 128 + 64 * 6,
        }
    }

    pub fn tiles(
        &mut self,
        image: Image<'_>,
        crop: Rect,
        limit: usize,
    ) -> impl Iterator<Item = (Rect, Surface)> + '_ {
        let options = self.options;
        let photo_area = options.jpeg_quality(self.format).map(|_| {
            let estimated = self.tight.entropy.tile_area(limit / 2);
            estimated.max((limit - 128) / 4)
        });
        let zstd = options.primary == Still::Tight(Algorithm::Zstd);
        let split = photo_area.is_some() || zstd;
        let region = Region { image, rect: crop };
        let zones = self.layout.divide(region, split);
        zones.iter().flat_map(move |&(bounds, surface)| {
            let (width, height) = match (surface, photo_area) {
                (Surface::Photo, Some(area)) => JpegSettings::size(bounds, area),
                _ => options.tile_size(bounds, limit),
            };
            bounds.tiles(width, height).map(move |tile| (tile, surface))
        })
    }
}
