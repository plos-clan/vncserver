use super::*;
use crate::encoding::Image;

struct Scene {
    bounds: Rect,
    delta: Delta,
    data: Vec<u8>,
}

impl Scene {
    fn new(w: u16, h: u16) -> Self {
        let bounds = Rect::new(0, 0, w, h);
        let mut delta = Delta::default();
        delta.prepare(bounds);
        let mut data = vec![0; bounds.area() * 4];
        for (i, p) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let key = (i as u32).wrapping_mul(0x9e37_79b9);
            let [r, g, b, _] = key.to_le_bytes();
            *p = [r, g, b, 255];
        }
        let mut scene = Self {
            bounds,
            delta,
            data,
        };
        scene.record(bounds, Fidelity::Exact);
        scene
    }

    fn record(&mut self, area: Rect, mode: Fidelity) {
        let size = self.bounds;
        let image = Image::new(&self.data, size.width, size.height).unwrap();
        self.delta.remember(area, image.rows(area), mode);
    }

    fn scan(&self) -> Scan<'_> {
        let region = self.bounds;
        let image = Image::new(&self.data, region.width, region.height).unwrap();
        Scan::new(&self.delta, region, image)
    }

    fn change(&mut self, area: Rect) {
        let stride = usize::from(self.bounds.width) * 4;
        for row in self
            .data
            .chunks_exact_mut(stride)
            .skip(area.y.into())
            .take(area.height.into())
        {
            let x = usize::from(area.x) * 4;
            let pixels = &mut row[x..area.right() as usize * 4];
            for p in pixels.as_chunks_mut::<4>().0 {
                p[0] ^= 1;
            }
        }
    }
}

#[test]
fn separates_fixed_bands_and_preserves_odd_edges() {
    let mut scene = Scene::new(319, 189);
    let left = Rect::new(1, 14, 7, 151);
    let top = Rect::new(81, 0, 158, 49);
    let bottom = Rect::new(81, 128, 158, 61);
    let right = Rect::new(317, 134, 2, 10);
    let expected = [left, top, bottom, right];
    for area in expected {
        scene.change(area)
    }
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let zones: Vec<_> = map.map(|zone| zone.rect).collect();
    assert_eq!(zones, expected);
}

#[test]
fn locates_unaligned_static_pixels_inside_a_moving_surface() {
    let mut scene = Scene::new(163, 117);
    scene.change(scene.bounds);
    let label = Rect::new(47, 29, 8, 8);
    let line = Rect::new(17, 65, 121, 5);
    scene.change(label);
    scene.change(line);
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let zone = map.next().unwrap();
    assert_eq!(zone.rect, scene.bounds);
    assert!(zone.continuous);
    let protected = map.protect(zone.rect).unwrap();
    assert_eq!(protected.as_slice(), [label, line]);
    assert!(map.next().is_none());
}

#[test]
fn exact_scroll_rejects_any_untrusted_origin() {
    let mut scene = Scene::new(113, 91);
    let source = Rect::new(0, 21, 113, 70);
    let pixel = Rect::new(78, 32, 1, 1);
    let mut scroll = scene.data.clone();
    let stride = usize::from(scene.bounds.width) * 4;
    scroll.copy_within(21 * stride.., 0);
    let region = scene.bounds;
    let image = Image::new(&scroll, region.width, region.height).unwrap();
    let find = |delta: &Delta| {
        let scan = Scan::new(delta, region, image);
        let search = scan.search(region);
        let candidate = search.candidate().unwrap();
        let verified = search.find(candidate).map(|(copy, _)| copy.source);
        assert_eq!(search.exact(candidate).map(|copy| copy.source), verified);
        verified
    };
    assert_eq!(find(&scene.delta), Some(source));
    for mode in [Fidelity::Approximate, Fidelity::Video] {
        scene.record(pixel, mode);
        assert_eq!(find(&scene.delta), None);
    }
    scene.delta.forget(pixel);
    assert_eq!(find(&scene.delta), None);
    scene.record(pixel, Fidelity::Exact);
    assert_eq!(find(&scene.delta), Some(source));
}

#[test]
fn repair_excludes_newer_exact_pixels_and_retains_hidden_debt() {
    let mut scene = Scene::new(128, 48);
    let bounds = scene.bounds;
    scene.record(bounds, Fidelity::Video);
    scene
        .delta
        .refine(Areas::from_slice(&[bounds]), Duration::ZERO);
    scene.record(Rect::new(0, 0, 64, 48), Fidelity::Exact);
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    assert!(map.next().is_none());
    let visible = Rect::new(0, 0, 80, 48);
    let mut output = Vec::new();
    scene.delta.collect_due(visible, usize::MAX, &mut output);
    assert_eq!(output, [Rect::new(64, 0, 16, 48)]);
    scene.record(output[0], Fidelity::Exact);
    output.clear();
    scene.delta.collect_due(bounds, usize::MAX, &mut output);
    assert_eq!(output, [Rect::new(80, 0, 48, 48)]);
    scene.record(output[0], Fidelity::Exact);
    assert!(scene.delta.deadline(bounds).is_none());
}

#[test]
fn lost_pixels_are_dirty_but_still_reveal_protected_regions() {
    let mut scene = Scene::new(191, 117);
    let label = Rect::new(41, 35, 19, 12);
    scene.change(scene.bounds);
    scene.change(label);
    scene.delta.forget(scene.bounds);
    let scan = scene.scan();
    let mut map = DamageMap::default();
    map.detect(&scan);
    let zone = map.next().unwrap();
    assert_eq!(zone.changed, scene.bounds.area() - label.area());
    assert_eq!(map.protect(zone.rect).unwrap().as_slice(), [label]);
    let width = usize::from(scene.bounds.width);
    let stale = scene.delta.pixels[35 * width + 41];
    let pixel = scan.image.pixels[35 * width + 41];
    assert!(!stale.matches(pixel));
    assert!(!stale.reusable(pixel));
}

#[test]
fn protects_thin_rules_and_labels_crossing_cell_boundaries() {
    let mut scene = Scene::new(171, 97);
    let bar = Rect::new(23, 9, 1, 64);
    let badge = Rect::new(62, 31, 5, 5);
    let line = Rect::new(52, 85, 99, 1);
    let expected = [bar, badge, line];
    scene.change(scene.bounds);
    for area in expected {
        scene.change(area);
    }
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let zone = map.next().unwrap();
    let protected = map.protect(zone.rect).unwrap();
    assert_eq!(protected.as_slice(), expected);
}

#[test]
fn repeated_video_blocks_preserve_the_exact_label_and_change_count() {
    let mut scene = Scene::new(192, 128);
    let bounds = scene.bounds;
    let label = Rect::new(69, 43, 28, 17);
    scene.record(bounds, Fidelity::Video);
    scene.record(label, Fidelity::Exact);
    scene.change(bounds);
    scene.change(label);
    let mut changed = bounds.area() - label.area();
    for y in (0..128).step_by(16) {
        for x in (0..64).step_by(8) {
            let block = Rect::new(x, y, 4, 4);
            scene.change(block);
            changed -= block.area();
        }
    }
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let zone = map.next().unwrap();
    assert_eq!(zone.changed, changed);
    assert_eq!(map.protect(zone.rect).unwrap().as_slice(), [label]);
    assert!(map.next().is_none());
}

#[test]
fn partial_cells_distinguish_retransmission_from_new_content() {
    let mut scene = Scene::new(23, 3);
    let changed = Rect::new(5, 0, 4, 1);
    let lost = Rect::new(20, 1, 3, 1);
    let mixed = Rect::new(14, 2, 6, 1);
    scene.record(Rect::new(16, 0, 7, 3), Fidelity::Video);
    scene.record(Rect::new(8, 1, 11, 1), Fidelity::Approximate);
    scene.delta.forget(lost);
    scene.change(changed);
    scene.change(mixed);
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let expected = [changed, lost, mixed];
    assert!(map.spans(scene.bounds).eq(expected));
    let count: usize = map.map(|zone| zone.changed).sum();
    assert_eq!(count, changed.area() + mixed.area());
}

#[test]
fn repairs_prioritize_small_disjoint_debt_without_losing_the_rest() {
    let mut scene = Scene::new(128, 64);
    let icon = Rect::new(0, 0, 8, 8);
    let image = Rect::new(16, 0, 112, 64);
    let regions = Areas::from_slice(&[image, icon]);
    scene.delta.refine(regions, Duration::ZERO);
    let mut repairs = Vec::new();
    scene.delta.collect_due(scene.bounds, 64, &mut repairs);
    assert_eq!(repairs, [icon]);
    scene.record(icon, Fidelity::Exact);
    repairs.clear();
    scene.delta.collect_due(scene.bounds, 64, &mut repairs);
    let first = Rect::new(16, 0, 64, 1);
    assert_eq!(repairs, [first]);
    repairs.clear();
    scene.delta.collect_due(scene.bounds, 64, &mut repairs);
    assert_eq!(repairs, [first]);
    scene.record(first, Fidelity::Exact);
    let mut remaining = image.area() - first.area();
    while remaining > 0 {
        repairs.clear();
        scene.delta.collect_due(scene.bounds, 512, &mut repairs);
        let count: usize = repairs.iter().map(|rect| rect.area()).sum();
        assert!((1..=512).contains(&count));
        for &rect in &repairs {
            scene.record(rect, Fidelity::Exact);
        }
        remaining -= count;
    }
    assert!(scene.delta.deadline(image).is_none());
}

#[test]
fn many_still_islands_remain_covered_when_the_list_fills() {
    let mut scene = Scene::new(768, 320);
    scene.change(scene.bounds);
    let labels: Vec<_> = (0..40)
        .map(|i| Rect::new(12 + i % 10 * 72, 16 + i / 10 * 66, 8, 8))
        .collect();
    for &label in &labels {
        scene.change(label);
    }
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let protected = map.protect(scene.bounds).unwrap();
    assert!(protected.len() <= crate::server::areas::MAX_DAMAGE);
    assert!(labels.into_iter().all(|label| protected.covers(label)));
}

#[test]
fn exact_shift_checks_the_last_pixel_and_both_directions() {
    let mut scene = Scene::new(127, 83);
    let original = scene.data.clone();
    let stride = usize::from(scene.bounds.width) * 4;
    let bottom = original.len() - stride * 15;
    for (from, to) in [(0, 15 * stride), (15 * stride, 0)] {
        scene.data.copy_from_slice(&original);
        scene.data.copy_within(from..from + bottom, to);
        let mut changes = Changes::default();
        let shift = scene.scan().shift(&mut changes).unwrap();
        assert_eq!(shift.target.area(), bottom / 4);
        scene.data[to + bottom - 2] ^= 1;
        assert!(scene.scan().shift(&mut changes).is_none());
    }
}

#[test]
fn adjacent_runs_do_not_shorten_the_ends_of_stationary_rules() {
    let mut scene = Scene::new(191, 129);
    let vertical = Rect::new(45, 9, 1, 65);
    let horizontal = Rect::new(58, 103, 96, 1);
    let neighbors = [Rect::new(44, 32, 1, 16), Rect::new(80, 102, 16, 1)];
    scene.change(scene.bounds);
    for rect in [vertical, horizontal].into_iter().chain(neighbors) {
        scene.change(rect);
    }
    let mut map = DamageMap::default();
    map.detect(&scene.scan());
    let area = map.next().unwrap().rect;
    let protected = map.protect(area).unwrap();
    assert!(protected.covers(vertical));
    assert!(protected.covers(horizontal));
}
