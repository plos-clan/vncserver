use vncserver::rect::Rect;

const MAX_DAMAGE_RECTS: usize = 16;
const MERGE_SLACK: i64 = 4096;

#[derive(Default)]
pub(super) struct DamageTracker {
    rects: Vec<Rect>,
}

impl DamageTracker {
    pub fn add(&mut self, bounds: Rect, [x, y, w, h]: [i64; 4]) {
        let right = (x + w).min(i64::from(bounds.width));
        let bottom = (y + h).min(i64::from(bounds.height));
        let x = x.max(0);
        let y = y.max(0);
        if right <= x || bottom <= y {
            return;
        }
        let rect = Rect::new(x as u16, y as u16, (right - x) as u16, (bottom - y) as u16);
        let cost = |other: Rect| {
            other.union(rect).area() as i64 - other.area() as i64 - rect.area() as i64
        };
        let must_merge = self.rects.len() >= MAX_DAMAGE_RECTS;
        if let Some(other) = self.rects.iter_mut().min_by_key(|r| cost(**r))
            && (must_merge || cost(*other) <= MERGE_SLACK)
        {
            *other = other.union(rect);
        } else {
            self.rects.push(rect);
        }
    }

    pub fn publish(&mut self, full: Option<Rect>, send: impl FnOnce(&[Rect])) {
        if let Some(bounds) = full {
            send(std::slice::from_ref(&bounds));
        } else if !self.rects.is_empty() {
            send(&self.rects);
        }
        self.rects.clear();
    }
}
