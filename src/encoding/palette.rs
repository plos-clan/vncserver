use bytes::BytesMut;

use super::Image;

pub(super) type IndexedPalette = ColorTable<512>;

impl IndexedPalette {
    pub fn index<const N: usize>(
        &mut self,
        pixels: impl ExactSizeIterator<Item = [u8; N]>,
        limit: usize,
        output: &mut BytesMut,
    ) -> Option<usize> {
        const { assert!(N > 0 && N <= 4) };
        let mut colors = pixels.map(|pixel| {
            let mut color = [0; 4];
            color[..N].copy_from_slice(&pixel);
            color
        });
        output.clear();
        let len = colors.len();
        let first = colors.next()?;
        self.clear();
        self.insert(first)?;
        let Some(second) = colors.find(|&color| color != first) else {
            return Some(1);
        };
        self.insert(second)?;
        let prefix = len - colors.len();
        output.resize(len, 0);
        output[prefix - 1] = 1;
        let mut last = second;
        let mut index = 1;
        for (color, slot) in colors.zip(&mut output[prefix..]) {
            if color != last {
                let next = self.insert(color).filter(|&id| id < limit)?;
                last = color;
                index = next as u8;
            }
            *slot = index;
        }
        Some(self.colors.len())
    }
}

pub(super) struct ColorTable<const N: usize> {
    pub colors: Vec<[u8; 4]>,
    slots: [u16; N],
}

impl<const N: usize> Default for ColorTable<N> {
    fn default() -> Self {
        const { assert!(N >= 2 && N.is_power_of_two() && N <= 1 << u16::BITS) };
        Self {
            colors: Vec::new(),
            slots: [0; N],
        }
    }
}

impl<const N: usize> ColorTable<N> {
    const CAPACITY: usize = N / 2;

    fn clear(&mut self) {
        self.slots.fill(0);
        self.colors.clear();
    }

    fn insert(&mut self, color: [u8; 4]) -> Option<usize> {
        let hash = u32::from_le_bytes(color).wrapping_mul(0x9e37_79b9);
        let mut slot = (hash >> (u32::BITS - N.ilog2())) as usize;
        loop {
            let id = usize::from(self.slots[slot]);
            if id == 0 {
                break;
            }
            if self.colors[id - 1] == color {
                return Some(id - 1);
            }
            slot = (slot + 1) % N;
        }
        let index = self.colors.len();
        if index == Self::CAPACITY {
            return None;
        }
        self.slots[slot] = (index + 1) as u16;
        self.colors.push(color);
        Some(index)
    }
}

#[derive(Default, Clone, Copy)]
struct Sample {
    mapped: [u8; 4],
    count: u32,
    solid: bool,
}

impl Sample {
    fn distance(&self, [x, y, z, _]: [u8; 4]) -> u8 {
        let [r, g, b, _] = self.mapped;
        r.abs_diff(x).max(g.abs_diff(y)).max(b.abs_diff(z))
    }
}

type ShadeTable = ColorTable<4096>;

pub(super) enum Reduction {
    Original,
    Indexed,
    Split(u16, u16),
}

#[derive(Default)]
pub(super) struct Shades {
    table: ShadeTable,
    samples: Vec<Sample>,
    palette: Vec<[u8; 4]>,
    order: Vec<usize>,
    indices: Vec<u16>,
}

impl Shades {
    const RUN: usize = 8;

    fn subdivision(tile: Image<'_>) -> Reduction {
        let area = ShadeTable::CAPACITY * 4;
        if tile.pixels.len() <= area {
            return Reduction::Original;
        }
        let width = usize::from(tile.width).min(area / (2 * Self::RUN));
        Reduction::Split(width as u16, (area / width) as u16)
    }

    fn analyze(&mut self, image: Image<'_>) -> Option<()> {
        self.table.clear();
        self.samples.clear();
        self.indices.clear();
        let pixels = image.pixels;
        self.indices.reserve(pixels.len());
        for run in pixels.chunk_by(|a, b| a[..3] == b[..3]) {
            let [r, g, b, _] = run[0];
            let index = self.table.insert([r, g, b, 0])?;
            if index == self.samples.len() {
                self.samples.push(Sample::default());
            }
            let color = &mut self.samples[index];
            color.count += run.len() as u32;
            color.solid |= run.len() >= Self::RUN;
            self.indices
                .resize(self.indices.len() + run.len(), index as u16);
        }
        Some(())
    }

    fn preserve_columns(&mut self, width: usize) {
        for group in self.indices.chunks_exact(width * Self::RUN) {
            let (top, rest) = group.split_at(width);
            for (x, &index) in top.iter().enumerate() {
                let color = &mut self.samples[usize::from(index)];
                let mut column = rest[x..].iter().step_by(width);
                color.solid = color.solid || column.all(|&id| id == index);
            }
        }
    }

    fn select(&mut self, tolerance: u8) -> bool {
        self.palette.clear();
        let frequent = self.indices.len().div_ceil(16) as u32;
        for (color, rgb) in self.samples.iter_mut().zip(&self.table.colors) {
            color.mapped = *rgb;
            color.solid |= color.count >= frequent;
            if color.solid {
                self.palette.push(color.mapped);
            }
        }
        if self.palette.len() > IndexedPalette::CAPACITY {
            return false;
        }
        let order = &mut self.order;
        order.clear();
        let colors = &self.samples;
        order.extend((0..colors.len()).filter(|&i| !colors[i].solid));
        order.sort_unstable_by_key(|&i| {
            let color = &colors[i];
            (std::cmp::Reverse(color.count), color.mapped)
        });
        for &index in order.iter() {
            let color = &mut self.samples[index];
            let nearest = self
                .palette
                .iter()
                .map(|&rgb| (color.distance(rgb), rgb))
                .min();
            if let Some((distance, rgb)) = nearest
                && distance <= tolerance
            {
                color.mapped = rgb;
            } else if self.palette.len() < IndexedPalette::CAPACITY {
                self.palette.push(color.mapped);
            } else {
                return false;
            }
        }
        true
    }

    pub fn reduce(
        &mut self,
        image: Image<'_>,
        tolerance: u8,
        palette: &mut IndexedPalette,
        data: &mut BytesMut,
    ) -> Reduction {
        if self.analyze(image).is_none() {
            return Self::subdivision(image);
        }
        self.preserve_columns(usize::from(image.width));
        if !self.select(tolerance) {
            return Reduction::Original;
        }
        palette.clear();
        self.order.clear();
        for color in &self.samples {
            let index = palette.insert(color.mapped).expect("bounded palette");
            self.order.push(index);
        }
        data.clear();
        let indices = self
            .indices
            .iter()
            .map(|&id| self.order[usize::from(id)] as u8);
        data.extend(indices);
        Reduction::Indexed
    }
}
