use super::*;
use crate::encoding::{ENCODING_H264, Fidelity, Image, PAGE};
use crate::server::areas::Prediction;
use crate::server::delivery::Budget;
use std::time::Duration;

struct Display {
    renderer: Box<Renderer>,
    plan: Plan,
    damage: DamageQueue,
}

impl Display {
    fn new(width: u16, height: u16) -> Self {
        let bounds = Rect::new(0, 0, width, height);
        let mut renderer = Renderer::new(bounds);
        let codecs = [PAGE, ENCODING_H264, 1, 26, -26];
        renderer
            .encoder
            .configure(None, Some(codecs.into_iter().collect()));
        renderer.regions.push(bounds);
        renderer.flow = Flow::Stream;
        renderer.pixels.packed = [14, 15, 17, 255].repeat(bounds.area());
        let image = Image::new(&renderer.pixels.packed, width, height).unwrap();
        renderer.delta.prepare(bounds);
        renderer
            .delta
            .remember(bounds, image.rows(bounds), Fidelity::Exact);
        let budget = Budget {
            bytes: 256,
            capacity: 1024,
        };
        let plan = Plan {
            viewport: bounds,
            requested: None,
            refresh: None,
            budget: Some(budget),
            path: datagram::Path::Ordered,
            feedback: None,
            native: false,
        };
        Self {
            renderer,
            plan,
            damage: DamageQueue::default(),
        }
    }

    fn paint(&mut self, area: Rect) {
        let stride = usize::from(self.plan.viewport.width);
        let data = self.renderer.pixels.packed.as_chunks_mut::<4>().0;
        for y in area.y..area.y + area.height {
            let start = usize::from(y) * stride + usize::from(area.x);
            let end = start + usize::from(area.width);
            for (i, pixel) in data[start..end].iter_mut().enumerate() {
                let hash = ((start + i) as u32).wrapping_mul(0x9e37_79b9);
                let [a, b, c, _] = hash.to_le_bytes();
                *pixel = [a, b, c, 255];
            }
        }
    }
}

#[test]
fn odd_video_crop_shares_one_commit_with_an_independent_patch() {
    let mut display = Display::new(257, 115);
    let movie = Rect::new(98, 18, 159, 97);
    let patch = Rect::new(0, 24, 4, 2);
    display.paint(movie);
    display.paint(patch);
    let renderer = &mut display.renderer;
    let capture = Capture::Update {
        active: Some(movie),
        since: Instant::now(),
    };
    renderer.compose(&display.plan, capture).unwrap();
    FrameUpdate::header(&mut renderer.output, 0);
    let mut impact = Impact::default();
    let count = renderer.motion(&display.plan, &mut impact).unwrap();
    assert_eq!(count, Motion::Written(2));
    assert!(impact.video == Some(Prediction::Intra));
    renderer.draft.describe(&mut impact);
    assert_eq!(impact.changed.as_slice(), [movie, patch]);
    assert!(renderer.delta.deadline(movie).is_none());
    let debt = renderer
        .draft
        .commit(&renderer.pixels, &mut renderer.delta)
        .unwrap();
    renderer.delta.refine(debt, SEND_INTERVAL);
    assert!(renderer.delta.deadline(movie).is_some());
    assert!(renderer.delta.deadline(patch).is_none());
}

#[test]
fn failed_trial_keeps_reference_and_all_original_regions() {
    let mut display = Display::new(241, 131);
    let movie = Rect::new(0, 0, 149, 131);
    let patch = Rect::new(229, 98, 11, 6);
    display.paint(movie);
    display.paint(patch);
    let r = &mut display.renderer;
    let capture = Capture::Update {
        active: Some(movie),
        since: Instant::now(),
    };
    r.compose(&display.plan, capture).unwrap();
    FrameUpdate::header(&mut r.output, 0);
    let mut impact = Impact::default();
    display.plan.budget = None;
    let outcome = r.motion(&display.plan, &mut impact).unwrap();
    assert_eq!(outcome, Motion::Still);
    assert_eq!(r.output.len(), 4);
    assert!(r.delta.deadline(movie).is_none());
    let image = Image::new(&r.pixels.packed, 241, 131).unwrap();
    let scan = r.delta.scan(r.bounds, image);
    r.changes.map.detect(&scan);
    let actual: Vec<_> = r.changes.map.by_ref().map(|zone| zone.rect).collect();
    assert_eq!(actual, [movie, patch]);
    assert_eq!(r.draft.parts.len(), 2);
}

#[test]
fn unfinished_repair_can_be_cancelled_and_retried() {
    let mut display = Display::new(251, 129);
    let bounds = display.plan.viewport;
    display.paint(bounds);
    let r = &mut display.renderer;
    let image = Image::new(&r.pixels.packed, bounds.width, bounds.height).unwrap();
    r.delta
        .remember(bounds, image.rows(bounds), Fidelity::Video);
    r.delta.refine(Areas::from_slice(&[bounds]), Duration::ZERO);
    let deadline = r.delta.deadline(bounds);
    r.render(&display.plan, Capture::Repair, &display.damage)
        .unwrap();
    assert!(r.page.is_some());
    r.cancel_page(&display.damage);
    assert!(r.page.is_none());
    assert_eq!(r.delta.deadline(bounds), deadline);
    assert!(r.draft.parts.is_empty());
}

#[test]
fn keyframe_with_copies_cannot_supersede_its_source() {
    let rect = Rect::new(0, 0, 32, 32);
    let mut old = Impact::default();
    old.changed.push(rect);
    let mut new = Impact {
        video: Some(Prediction::Intra),
        ..Impact::default()
    };
    new.changed.push(rect);
    assert!(new.replaces(&old));
    old.linked = true;
    assert!(!new.replaces(&old));
    old.linked = false;
    new.reads.push(rect);
    assert!(!new.replaces(&old));
    assert!(!new.replayable());
    new.video = None;
    assert!(new.replayable());
}

#[test]
fn exact_repair_does_not_require_page_negotiation() {
    let mut display = Display::new(135, 97);
    let bounds = display.plan.viewport;
    display.paint(bounds);
    let r = &mut display.renderer;
    r.encoder.pages = false;
    let image = Image::new(&r.pixels.packed, bounds.width, bounds.height).unwrap();
    r.delta
        .remember(bounds, image.rows(bounds), Fidelity::Approximate);
    r.render(&display.plan, Capture::Repair, &display.damage)
        .unwrap();
    assert!(r.page.is_none());
    assert!(r.delta.deadline(bounds).is_none());
    assert!(!r.output.is_empty());
}

#[test]
fn resize_forgets_pending_reference_and_unfinished_pages() {
    let mut display = Display::new(251, 129);
    let bounds = display.plan.viewport;
    display.paint(bounds);
    let r = &mut display.renderer;
    let capture = Capture::Update {
        active: None,
        since: Instant::now(),
    };
    r.render(&display.plan, capture, &display.damage).unwrap();
    assert!(r.page.is_some());
    let resized = Rect::new(0, 0, 173, 91);
    r.output.clear();
    r.resize(resized);
    assert!(r.page.is_none());
    assert!(r.draft.parts.is_empty());
    assert!(r.delta.deadline(bounds).is_none());
    assert_eq!(r.bounds, resized);
}

#[test]
fn overlays_follow_video_and_are_excluded_from_repair() {
    let mut display = Display::new(255, 123);
    let bounds = display.plan.viewport;
    display.paint(bounds);
    let label = Rect::new(65, 27, 17, 13);
    let r = &mut display.renderer;
    let stride = usize::from(bounds.width);
    for y in label.y..label.y + label.height {
        let start = usize::from(y) * stride + usize::from(label.x);
        let end = start + usize::from(label.width);
        let pixels = r.pixels.packed.as_chunks_mut::<4>().0;
        pixels[start..end].fill([14, 15, 17, 255]);
    }
    let capture = Capture::Update {
        active: Some(bounds),
        since: Instant::now(),
    };
    r.render(&display.plan, capture, &display.damage).unwrap();
    let count = u16::from_be_bytes(r.output[2..4].try_into().unwrap());
    assert_eq!(count, 2);
    let kind = i32::from_be_bytes(r.output[12..16].try_into().unwrap());
    assert_eq!(kind, ENCODING_H264);
    assert!(r.delta.deadline(bounds).is_some());
    assert!(r.delta.deadline(label).is_none());
}

#[test]
fn independent_feedback_can_only_pass_disjoint_repair_fragments() {
    use crate::server::areas::{PageScope, Publication};
    let area = Rect::new(16, 0, 100, 200);
    let prior = Impact {
        publication: Publication::Page {
            generation: 4,
            part: 1,
            last: false,
            scope: PageScope {
                region: area,
                capture: Capture::Repair,
            },
        },
        ..Impact::default()
    };
    let mut update = Impact::default();
    update.changed.push(Rect::new(1, 0, 10, 10));
    assert!(!update.replaces(&prior));
    update.publication = Publication::Overlay(3);
    assert!(!prior.allows_preview(&update));
    update.publication = Publication::Overlay(4);
    assert!(prior.allows_preview(&update));
    update.changed.push(Rect::new(15, 15, 4, 4));
    assert!(!prior.allows_preview(&update));
    assert!(!update.replaces(&prior));
}

#[test]
fn probing_only_spends_the_reserved_credit() {
    let mut display = Display::new(320, 240);
    let plan = &mut display.plan;
    plan.path = datagram::Path::Limited(4096);
    plan.budget = Some(Budget {
        bytes: 8192,
        capacity: 32768,
    });
    let limits = plan.limits(65536);
    assert_eq!(limits.page, 4096);
    assert_eq!(limits.motion, 4096);
    let cost = crate::encoding::VideoCost::intra(3840 * 2160);
    assert_eq!(plan.video_limit(cost, 65536), 4096);
}

#[test]
fn preview_checks_both_ends_of_a_copy() {
    let mut scroll = Impact::default();
    scroll.reads.push(Rect::new(30, 70, 100, 20));
    scroll.changed.push(Rect::new(30, 30, 100, 20));
    let allows = |x, y| {
        let mut update = Impact::default();
        update.changed.push(Rect::new(x, y, 5, 5));
        scroll.allows_preview(&update)
    };
    assert!(allows(25, 70));
    assert!(allows(50, 50));
    assert!(!allows(26, 30));
    assert!(!allows(50, 66));
}

#[test]
fn fallback_preserves_tiles_before_and_after_a_copy() {
    use super::draft::{Part, Region};
    use crate::encoding::Surface;

    let source = Region {
        rect: Rect::new(20, 10, 72, 80),
        offset: 0,
    };
    let first = Rect::new(0, 0, 72, 10);
    let middle = Rect::new(0, 10, 72, 60);
    let last = Rect::new(0, 70, 72, 10);
    let part = Part {
        source,
        tile: first,
        kind: Surface::Text,
    };
    let mut draft = Draft::default();
    let copy = crate::server::delta::CopyRect {
        source: Rect::new(20, 10, 72, 60),
        target: middle.translated(source.rect),
    };
    draft.extend([part, Part { tile: last, ..part }]);
    draft.copies.push((source, copy));
    draft.flatten();
    let tiles: Vec<_> = draft.parts.iter().map(|part| part.tile).collect();
    assert_eq!(tiles, [first, last, middle]);
    assert_eq!(draft.remaining.text, source.rect.area());
}

#[test]
fn video_tiles_cover_ultrawide_and_rotated_sources_without_gaps() {
    let video = crate::encoding::Video::new(6);
    for (w, h) in [(4096, 2160), (2160, 4096), (7681, 4321), (3840, 2160)] {
        let bounds = Rect::new(5, 3, w, h);
        let mut seen = Vec::new();
        let mut area = 0;
        for tile in video.regions(bounds, bounds, bounds.area()) {
            let r = tile.rect;
            assert_eq!(r.intersect(bounds), Some(r));
            assert!(seen.iter().all(|&prior| r.intersect(prior).is_none()));
            assert!(r.width.max(r.height) <= 3840);
            assert!(r.width.min(r.height) <= 2160);
            seen.push(r);
            area += r.area();
        }
        assert_eq!(area, bounds.area());
    }
}

#[test]
fn discarded_video_frames_force_a_new_keyframe() {
    let mut display = Display::new(241, 131);
    let bounds = display.plan.viewport;
    let movie = Rect::new(11, 13, 173, 95);
    display.paint(movie);
    let r = &mut display.renderer;
    let capture = Capture::Update {
        active: Some(movie),
        since: Instant::now(),
    };
    r.render(&display.plan, capture, &display.damage).unwrap();
    let video = r.encoder.video.as_ref().unwrap();
    let inset = Rect::new(12, 14, 172, 94);
    assert_eq!(video.stable(inset), Some(movie));
    let image = Image::new(&r.pixels.packed, bounds.width, bounds.height).unwrap();
    let region = video.regions(movie, bounds, movie.area()).next().unwrap();
    let budget = crate::encoding::VideoBudget {
        target: 4096,
        intra: 8192,
        threads: 1,
    };
    let frame = crate::encoding::VideoFrame {
        image,
        region,
        budget,
    };
    let frames = [frame];
    let video = r.encoder.video.as_mut().unwrap();
    let skip = video.encode(&frames, 0, 1, |_, _| panic!()).unwrap();
    assert!(matches!(skip, crate::encoding::Picture::Oversize));
    assert!(video.stable(movie).is_none());
    let fresh = video.encode(&frames, 65536, 1, |_, _| Ok(())).unwrap();
    assert!(matches!(fresh, crate::encoding::Picture::Keyframe));
    let next = video.encode(&frames, 65536, 1, |_, _| Ok(())).unwrap();
    assert!(matches!(next, crate::encoding::Picture::Predicted));
    let fail = |_: Rect, _: &_| Err(std::io::Error::other("interrupted"));
    assert!(video.encode(&frames, 65536, 1, fail).is_err());
    assert!(video.stable(movie).is_none());
}

#[test]
fn missing_video_recovers_once_and_preserves_the_exact_overlay() {
    let mut scene = Display::new(257, 123);
    let bounds = scene.plan.viewport;
    scene.paint(bounds);
    let label = Rect::new(65, 27, 17, 13);
    let r = &mut scene.renderer;
    let stride = usize::from(bounds.width);
    let pixels = r.pixels.packed.as_chunks_mut::<4>().0;
    for y in label.y..label.y + label.height {
        let start = usize::from(y) * stride + usize::from(label.x);
        pixels[start..start + usize::from(label.width)].fill([14, 15, 17, 255]);
    }
    let active = Capture::Update {
        active: Some(bounds),
        since: Instant::now(),
    };
    r.render(&scene.plan, active, &scene.damage).unwrap();
    for _ in 0..2 {
        r.recover(Areas::from_slice(&[bounds]), &scene.damage);
    }
    assert!(r.delta.deadline(bounds).is_none());
    let retry = r.capture(&scene.damage, &scene.plan);
    r.compose(&scene.plan, retry).unwrap();
    let cost = r.draft.video_cost().unwrap();
    assert!(cost.kind == FrameKind::Recovery);
    assert!(r.draft.copies.is_empty());
    assert_eq!(r.draft.parts.len(), 1);
    assert_eq!(r.draft.parts[0].tile, label);
    r.output.clear();
    FrameUpdate::header(&mut r.output, 0);
    let mut impact = Impact::default();
    let result = r.motion(&scene.plan, &mut impact).unwrap();
    assert_eq!(result, Motion::Written(2));
    assert!(impact.video == Some(Prediction::Intra));
    let debt = r.draft.commit(&r.pixels, &mut r.delta).unwrap();
    r.delta.refine(debt, Duration::ZERO);
    assert!(r.delta.deadline(bounds).is_some());
    assert!(r.delta.deadline(label).is_none());
    r.compose(&scene.plan, retry).unwrap();
    assert!(r.draft.videos.is_empty());
    assert!(r.draft.parts.is_empty());
    r.recover(Areas::from_slice(&[bounds]), &scene.damage);
    r.pixels.packed.fill(0);
    r.compose(&scene.plan, retry).unwrap();
    assert!(r.draft.video_cost().is_none());
    assert!(!r.draft.parts.is_empty());
}
