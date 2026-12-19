use bytes::{BufMut, BytesMut};

pub(super) fn rgb24_pixels(data: &[u8]) -> impl ExactSizeIterator<Item = u32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|pixel| u32::from_le_bytes(*pixel) & 0x00ff_ffff)
}

pub(super) type IndexedPalette = ColorTable<512>;

#[derive(Default)]
pub(super) struct ColorTable<const N: usize> {
    pub colors: Vec<u32>,
    slots: Vec<u16>,
}

impl<const N: usize> ColorTable<N> {
    pub const CAPACITY: usize = N / 2;

    pub fn clear(&mut self) {
        self.slots.clear();
        self.slots.resize(N, 0);
        self.colors.clear();
    }

    pub fn insert(&mut self, color: u32) -> Option<usize> {
        let hash = color.wrapping_mul(0x9e37_79b9);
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

impl IndexedPalette {
    pub fn index(
        &mut self,
        colors: impl ExactSizeIterator<Item = u32>,
        limit: usize,
        output: &mut BytesMut,
    ) -> bool {
        self.clear();
        output.clear();
        output.reserve(colors.len());
        let mut last = None;
        let mut index = 0;
        for color in colors {
            if last == Some(color) {
                output.put_u8(index);
                continue;
            }
            let Some(next) = self.insert(color).filter(|&id| id < limit) else {
                return false;
            };
            last = Some(color);
            index = next as u8;
            output.put_u8(index);
        }
        true
    }
}
