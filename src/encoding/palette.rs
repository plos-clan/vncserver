use bytes::BytesMut;

const SLOTS: usize = 2 * (u8::MAX as usize + 1);

pub(super) struct IndexedPalette {
    pub(super) colors: Vec<[u8; 4]>,
    slots: [u16; SLOTS],
}

impl Default for IndexedPalette {
    fn default() -> Self {
        Self {
            colors: Vec::new(),
            slots: [0; SLOTS],
        }
    }
}

impl IndexedPalette {
    pub(super) fn index<const N: usize>(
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
        self.colors.clear();
        self.slots.fill(0);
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

    fn insert(&mut self, color: [u8; 4]) -> Option<usize> {
        let hash = u32::from_le_bytes(color).wrapping_mul(0x9e37_79b9);
        let mut slot = (hash >> (u32::BITS - SLOTS.ilog2())) as usize;
        loop {
            let id = usize::from(self.slots[slot]);
            if id == 0 {
                break;
            }
            if self.colors[id - 1] == color {
                return Some(id - 1);
            }
            slot = (slot + 1) % SLOTS;
        }
        let index = self.colors.len();
        if index == SLOTS / 2 {
            return None;
        }
        self.slots[slot] = (index + 1) as u16;
        self.colors.push(color);
        Some(index)
    }
}
