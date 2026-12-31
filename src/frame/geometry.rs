#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl Rect {
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn area(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }

    pub fn right(self) -> u32 {
        u32::from(self.x) + u32::from(self.width)
    }

    pub fn bottom(self) -> u32 {
        u32::from(self.y) + u32::from(self.height)
    }

    pub(crate) fn offset(self, stride: usize) -> usize {
        usize::from(self.y) * stride + usize::from(self.x)
    }

    pub(crate) fn relative_to(self, parent: Self) -> Self {
        Self {
            x: self.x - parent.x,
            y: self.y - parent.y,
            ..self
        }
    }

    pub(crate) fn translated(self, parent: Self) -> Self {
        Self {
            x: self.x + parent.x,
            y: self.y + parent.y,
            ..self
        }
    }

    pub fn contains(self, x: u16, y: u16) -> bool {
        let horizontal = x >= self.x && u32::from(x) < self.right();
        let vertical = y >= self.y && u32::from(y) < self.bottom();
        horizontal && vertical
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = self.right().min(other.right()).checked_sub(u32::from(x))?;
        let height = self
            .bottom()
            .min(other.bottom())
            .checked_sub(u32::from(y))?;
        if width == 0 || height == 0 {
            return None;
        }
        Some(Self::new(x, y, width as u16, height as u16))
    }

    pub fn union(self, other: Self) -> Self {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = self.right().max(other.right());
        let bottom = self.bottom().max(other.bottom());
        let width = u16::try_from(right - u32::from(x)).expect("rect width");
        let height = u16::try_from(bottom - u32::from(y)).expect("rect height");
        Self::new(x, y, width, height)
    }

    pub(crate) fn tiles(
        self,
        width: u16,
        height: u16,
    ) -> impl ExactSizeIterator<Item = Self> + DoubleEndedIterator {
        let columns = usize::from(self.width.div_ceil(width));
        let rows = usize::from(self.height.div_ceil(height));
        (0..columns * rows).map(move |index| {
            let x = (index % columns) as u16 * width;
            let y = (index / columns) as u16 * height;
            let w = width.min(self.width - x);
            let h = height.min(self.height - y);
            Self::new(self.x + x, self.y + y, w, h)
        })
    }

    pub(crate) fn without(self, overlap: Self) -> impl DoubleEndedIterator<Item = Self> {
        let left = overlap.x - self.x;
        let top = overlap.y - self.y;
        let right = (self.right() - overlap.right()) as u16;
        let bottom = (self.bottom() - overlap.bottom()) as u16;
        let pieces = [
            Self::new(self.x, self.y, self.width, top),
            Self::new(self.x, overlap.bottom() as u16, self.width, bottom),
            Self::new(self.x, overlap.y, left, overlap.height),
            Self::new(overlap.right() as u16, overlap.y, right, overlap.height),
        ];
        pieces.into_iter().filter(|rect| rect.area() != 0)
    }
}
