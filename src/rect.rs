#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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

    pub(crate) fn subtract(self, cut: Self, output: &mut Vec<Self>) {
        let Some(overlap) = self.intersect(cut) else {
            output.push(self);
            return;
        };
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
        output.extend(pieces.into_iter().filter(|rect| rect.area() != 0));
    }
}
