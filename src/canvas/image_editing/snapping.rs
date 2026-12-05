//! Snapping of dragged images to the edges and centres of the images around them.

use bevy::prelude::*;

const AXES: [usize; 2] = [0, 1];

/// Where to look for snap targets and how close a line has to come to catch.
#[derive(Clone, Copy)]
pub(super) struct Snapping {
    pub(super) area: Rect,
    pub(super) tolerance: f32,
}

/// A segment along a shared edge or centre line, from one aligned rectangle to the farthest one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SnapGuide {
    pub(super) start: Vec2,
    pub(super) end: Vec2,
}

/// Returns the correction that lines up an edge or the centre of `rect` with an edge or the
/// centre of a target on each axis independently, choosing the nearest line within `tolerance`.
pub(super) fn snap_move(rect: Rect, targets: &[Rect], tolerance: f32) -> (Vec2, Vec<SnapGuide>) {
    let mut correction = Vec2::ZERO;
    for axis in AXES {
        let mut best: Option<f32> = None;
        for &target in targets {
            for line in lines(target, axis) {
                for position in lines(rect, axis) {
                    let distance = line - position;
                    if distance.abs() <= tolerance
                        && best.is_none_or(|best| distance.abs() < best.abs())
                    {
                        best = Some(distance);
                    }
                }
            }
        }
        correction[axis] = best.unwrap_or(0.0);
    }
    let snapped = Rect {
        min: rect.min + correction,
        max: rect.max + correction,
    };
    let guides = guides(
        snapped,
        targets,
        [&lines(snapped, 0), &lines(snapped, 1)],
        tolerance,
    );
    (correction, guides)
}

/// Adjusts the scale of a resize that keeps `anchor` in place and moves the opposite corner to
/// `anchor + diagonal * scale`, so that the moving edge or the centre lines up with a target.
pub(super) fn snap_resize(
    anchor: Vec2,
    diagonal: Vec2,
    scale: f32,
    min_scale: f32,
    targets: &[Rect],
    tolerance: f32,
) -> (f32, Vec<SnapGuide>) {
    let mut best: Option<(f32, f32)> = None;
    for axis in AXES {
        if diagonal[axis] == 0.0 {
            continue;
        }
        for &target in targets {
            for line in lines(target, axis) {
                // The far edge moves with the whole diagonal and the centre with half of it.
                for share in [1.0, 0.5] {
                    let reach = diagonal[axis] * share;
                    let distance = (line - anchor[axis] - reach * scale).abs();
                    let candidate = (line - anchor[axis]) / reach;
                    if distance <= tolerance
                        && candidate >= min_scale
                        && best.is_none_or(|(best, _)| distance < best)
                    {
                        best = Some((distance, candidate));
                    }
                }
            }
        }
    }
    let scale = best.map_or(scale, |(_, scale)| scale);
    let far = anchor + diagonal * scale;
    let center = (anchor + far) * 0.5;
    let rect = Rect::from_corners(anchor, far);
    let guides = guides(
        rect,
        targets,
        [&[far.x, center.x], &[far.y, center.y]],
        tolerance,
    );
    (scale, guides)
}

fn lines(rect: Rect, axis: usize) -> [f32; 3] {
    [rect.min[axis], rect.center()[axis], rect.max[axis]]
}

/// Draws a guide through each of `moving` lines of `rect` that some target shares, spanning
/// `rect` and every target on that line.
fn guides(rect: Rect, targets: &[Rect], moving: [&[f32]; 2], tolerance: f32) -> Vec<SnapGuide> {
    // Snapped lines differ from their targets only by rounding.
    let epsilon = tolerance * 0.01;
    let mut guides = Vec::new();
    for axis in AXES {
        let across = 1 - axis;
        for &position in moving[axis] {
            let mut extent: Option<(f32, f32)> = None;
            for &target in targets {
                if lines(target, axis)
                    .iter()
                    .any(|line| (line - position).abs() <= epsilon)
                {
                    let (low, high) = extent.unwrap_or((rect.min[across], rect.max[across]));
                    extent = Some((low.min(target.min[across]), high.max(target.max[across])));
                }
            }
            if let Some((low, high)) = extent {
                let mut start = Vec2::ZERO;
                start[axis] = position;
                start[across] = low;
                let mut end = start;
                end[across] = high;
                guides.push(SnapGuide { start, end });
            }
        }
    }
    guides
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(center: Vec2, size: Vec2) -> Rect {
        Rect::from_center_size(center, size)
    }

    #[test]
    fn move_snaps_each_axis_to_the_nearest_line_and_guides_span_both_rectangles() {
        let target = rect(Vec2::ZERO, Vec2::new(100.0, 100.0));
        // Left edge 4 short of the target's right edge, top 3 above the target's top.
        let moving = rect(Vec2::new(79.0, 33.0), Vec2::new(50.0, 40.0));

        let (correction, guides) = snap_move(moving, &[target], 6.0);

        assert_eq!(correction, Vec2::new(-4.0, -3.0));
        assert_eq!(
            guides,
            [
                SnapGuide {
                    start: Vec2::new(50.0, -50.0),
                    end: Vec2::new(50.0, 50.0),
                },
                SnapGuide {
                    start: Vec2::new(-50.0, 50.0),
                    end: Vec2::new(100.0, 50.0),
                },
            ]
        );
    }

    #[test]
    fn move_prefers_the_closest_line_and_ignores_lines_beyond_the_tolerance() {
        let targets = [
            rect(Vec2::new(0.0, 0.0), Vec2::new(20.0, 20.0)),
            rect(Vec2::new(0.0, 300.0), Vec2::new(20.0, 20.0)),
        ];
        // The centre is 2 right of both targets' centres; nothing lines up vertically.
        let moving = rect(Vec2::new(2.0, 150.0), Vec2::new(10.0, 10.0));

        let (correction, guides) = snap_move(moving, &targets, 6.0);

        assert_eq!(correction, Vec2::new(-2.0, 0.0));
        assert_eq!(
            guides,
            [SnapGuide {
                start: Vec2::new(0.0, -10.0),
                end: Vec2::new(0.0, 310.0),
            }]
        );
        assert_eq!(snap_move(moving, &targets, 1.0), (Vec2::ZERO, Vec::new()));
    }

    #[test]
    fn same_sized_neighbours_share_all_three_lines() {
        let target = rect(Vec2::ZERO, Vec2::new(40.0, 40.0));
        let moving = rect(Vec2::new(1.0, 100.0), Vec2::new(40.0, 40.0));

        let (correction, guides) = snap_move(moving, &[target], 6.0);

        assert_eq!(correction, Vec2::new(-1.0, 0.0));
        let xs: Vec<_> = guides.iter().map(|guide| guide.start.x).collect();
        assert_eq!(xs, [-20.0, 0.0, 20.0]);
    }

    #[test]
    fn resize_snaps_the_moving_edge_or_centre_but_never_below_the_minimum_scale() {
        let target = rect(Vec2::new(200.0, 100.0), Vec2::new(100.0, 100.0));
        let anchor = Vec2::new(-100.0, -100.0);
        let diagonal = Vec2::new(100.0, 100.0);

        // The moving corner would land at (147, 147), three short of the target's bottom left.
        let (scale, guides) = snap_resize(anchor, diagonal, 2.47, 0.1, &[target], 6.0);
        assert_eq!(scale, 2.5);
        assert_eq!(
            guides,
            [
                SnapGuide {
                    start: Vec2::new(150.0, -100.0),
                    end: Vec2::new(150.0, 150.0),
                },
                SnapGuide {
                    start: Vec2::new(-100.0, 150.0),
                    end: Vec2::new(250.0, 150.0),
                },
            ]
        );

        // The centre would land 2.5 past the target's left edge.
        let (scale, _) = snap_resize(anchor, diagonal, 5.05, 0.1, &[target], 6.0);
        assert_eq!(scale, 5.0);

        // Lines just past the anchor would need a scale below the minimum.
        let near = rect(Vec2::splat(-124.0), Vec2::splat(50.0));
        let (scale, guides) = snap_resize(anchor, diagonal, 0.03, 0.025, &[near], 6.0);
        assert_eq!(scale, 0.03);
        assert!(guides.is_empty());
    }
}
