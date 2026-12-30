use super::compression::{Algorithm, Compression, Level, Window};
use super::format::Width;
use super::{Effort, PixelFormat, Surface};
use crate::frame::Rect;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Still {
    #[default]
    Raw,
    Tight(Algorithm),
    Zrle(Algorithm),
}

impl Still {
    const ENCODINGS: [(i32, Self); 5] = [
        (0, Self::Raw),
        (7, Self::Tight(Algorithm::Zlib)),
        (16, Self::Zrle(Algorithm::Zlib)),
        (26, Self::Tight(Algorithm::Zstd)),
        (28, Self::Zrle(Algorithm::Zstd)),
    ];

    pub(super) fn id(self) -> i32 {
        let &(id, _) = Self::ENCODINGS
            .iter()
            .find(|&&(_, codec)| codec == self)
            .unwrap();
        id
    }
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub(super) quality: Option<u8>,
    compression: u8,
    pub(super) primary: Still,
    alternate: Option<Algorithm>,
    pub(super) planar: bool,
}

impl Options {
    pub(super) fn compression(
        self,
        algorithm: Algorithm,
        effort: Effort,
        surface: Surface,
    ) -> Compression {
        if algorithm == Algorithm::Zlib {
            return Compression::Zlib(self.compression);
        }
        let profile = self.quality.is_none().then_some(surface);
        let level = match (effort, profile) {
            (Effort::Fastest, _) => Level::Fastest,
            (Effort::Fast, _) => Level::Fast,
            (Effort::Compact, None) => Level::Compact,
            (Effort::Balanced, Some(Surface::Flat | Surface::Text)) => Level::Light,
            _ => Level::Balanced,
        };
        Compression::Zstd(level, Window::Tile)
    }

    pub(super) fn jpeg_quality(&self, format: PixelFormat) -> Option<u8> {
        const LEVELS: [u8; 10] = [15, 29, 41, 42, 62, 77, 86, 89, 92, 100];
        if !matches!(self.primary, Still::Tight(_)) {
            return None;
        }
        if format.width == Width::Byte {
            return None;
        }
        LEVELS.get(usize::from(self.quality?)).copied()
    }

    pub(super) fn zrle(self, surface: Surface) -> Option<Algorithm> {
        match self.primary {
            Still::Zrle(codec) => Some(codec),
            Still::Tight(_) if surface == Surface::Flat => self.alternate,
            _ => None,
        }
    }

    pub(super) fn tile_size(&self, bounds: Rect, limit: usize) -> (u16, u16) {
        let bytes = if matches!(self.primary, Still::Zrle(_)) {
            6
        } else {
            4
        };
        self.dimensions(bounds, (limit - 128) / bytes)
    }

    pub(super) fn dimensions(&self, bounds: Rect, area: usize) -> (u16, u16) {
        let width = match self.primary {
            Still::Tight(_) => bounds.width.min(2048),
            _ => bounds.width,
        };
        let width = area.min(usize::from(width)) as u16;
        let rows = area / usize::from(width);
        let height = rows.min(usize::from(bounds.height)) as u16;
        (width, height)
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            quality: None,
            compression: 6,
            primary: Still::Raw,
            alternate: None,
            planar: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct Selection {
    pub(super) options: Options,
    pub(super) pages: bool,
    pub(super) copy_rect: bool,
    pub(super) video: bool,
}

impl FromIterator<i32> for Selection {
    fn from_iter<I: IntoIterator<Item = i32>>(ids: I) -> Self {
        let mut selected = Self::default();
        let mut primary = None;
        let options = &mut selected.options;
        for id in ids {
            let encoding = Still::ENCODINGS.iter().find(|&&(code, _)| code == id);
            if let Some(&(_, codec)) = encoding {
                primary.get_or_insert(codec);
            }
            if let Some(&(_, Still::Zrle(algorithm))) = encoding {
                options.alternate.get_or_insert(algorithm);
            }
            match id {
                super::PAGE => selected.pages = true,
                super::PLANAR => options.planar = true,
                super::ENCODING_COPY_RECT => selected.copy_rect = true,
                super::ENCODING_H264 => selected.video = true,
                -32..=-23 => options.quality = Some((id + 32) as u8),
                -256..=-247 => options.compression = (id + 256) as u8,
                _ => {}
            }
        }
        options.primary = primary.unwrap_or_default();
        selected
    }
}
