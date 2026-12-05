//! A brush stroke keeps only a simplified, quantized centre line. The smooth curve through it
//! is tessellated into a triangle mesh once, when the stroke comes into view, and the GPU then
//! draws that mesh like any other: moving and resizing a stroke only changes its transform.

use std::f32::consts::TAU;

use bevy::{
    asset::RenderAssetUsages,
    mesh::{Indices, PrimitiveTopology},
    prelude::*,
};

use super::super::board_images::ImageGeometry;

/// How far, in screen points at the drawing zoom, the stored line may stray from the pointer.
const SIMPLIFY_POINTS: f32 = 0.35;
/// The grid, in screen points at the drawing zoom, that stored coordinates snap to.
const QUANTUM_POINTS: f32 = 0.125;
/// The length of the straight pieces that approximate the curve, in quanta.
const CURVE_STEP_QUANTA: f32 = 16.0;
const MAX_PIECES_PER_SPAN: usize = 64;
/// Turns sharper than this get a round join instead of a mitred one.
const MITER_LIMIT_COS: f32 = 0.966; // cos 15°
/// The curve keeps a corner where the line turns by more than 60°.
const CORNER_COS: f32 = 0.5;

pub(in crate::canvas) struct Stroke {
    color: [u8; 4],
    /// Line thickness in board units of the stroke's own space.
    width: f32,
    /// The size of one coordinate step of `points`.
    quantum: f32,
    /// The simplified centre line in quanta, relative to its first point.
    points: Vec<IVec2>,
    /// The area the ink covers in the stroke's own space.
    bounds: Rect,
}

impl Stroke {
    pub(in crate::canvas) fn new(
        color: [u8; 4],
        width: f32,
        quantum: f32,
        points: Vec<IVec2>,
    ) -> Option<Self> {
        if points.is_empty()
            || !width.is_finite()
            || width <= 0.0
            || !quantum.is_finite()
            || quantum <= 0.0
        {
            return None;
        }
        // The curve may bulge slightly past its points, so the bounds follow the curve.
        let line: Vec<_> = points
            .iter()
            .map(|point| point.as_vec2() * quantum)
            .collect();
        let (min, max) = smooth(&line, quantum * CURVE_STEP_QUANTA)
            .into_iter()
            .fold((Vec2::MAX, Vec2::MIN), |(min, max), point| {
                (min.min(point), max.max(point))
            });
        let bounds = Rect::from_corners(min, max).inflate(width * 0.5);
        (bounds.size().is_finite() && bounds.size().min_element() > 0.0).then_some(Self {
            color,
            width,
            quantum,
            points,
            bounds,
        })
    }

    /// Simplifies and quantizes a pointer path given in board coordinates, drawn at `scale`
    /// board units per screen point. Returns the stroke and the board position of its centre.
    pub(in crate::canvas) fn from_path(
        path: &[Vec2],
        width: f32,
        color: [u8; 4],
        scale: f32,
    ) -> Option<(Self, Vec2)> {
        let origin = *path.first()?;
        let quantum = QUANTUM_POINTS * scale;
        let mut points: Vec<IVec2> = simplify(path, SIMPLIFY_POINTS * scale)
            .into_iter()
            .map(|point| ((point - origin) / quantum).round().as_ivec2())
            .collect();
        points.dedup();
        let stroke = Self::new(color, width, quantum, points)?;
        let center = origin + stroke.bounds.center();
        Some((stroke, center))
    }

    /// Decodes points stored as a delta-encoded list of coordinate pairs.
    pub(in crate::canvas) fn decode(
        color: [u8; 4],
        width: f32,
        quantum: f32,
        deltas: &[i32],
    ) -> Option<Self> {
        let (pairs, []) = deltas.as_chunks::<2>() else {
            return None;
        };
        let mut current = IVec2::ZERO;
        let mut points = Vec::with_capacity(pairs.len());
        for delta in pairs {
            current = IVec2::new(
                current.x.checked_add(delta[0])?,
                current.y.checked_add(delta[1])?,
            );
            points.push(current);
        }
        Self::new(color, width, quantum, points)
    }

    pub(in crate::canvas) fn encode(&self) -> Vec<i32> {
        let mut previous = IVec2::ZERO;
        let mut deltas = Vec::with_capacity(self.points.len() * 2);
        for &point in &self.points {
            let delta = point.wrapping_sub(previous);
            deltas.extend([delta.x, delta.y]);
            previous = point;
        }
        deltas
    }

    pub(in crate::canvas) fn color(&self) -> [u8; 4] {
        self.color
    }

    pub(in crate::canvas) fn width(&self) -> f32 {
        self.width
    }

    pub(in crate::canvas) fn quantum(&self) -> f32 {
        self.quantum
    }

    /// The size of the ink at the scale the stroke was drawn.
    pub(in crate::canvas) fn size(&self) -> Vec2 {
        self.bounds.size()
    }

    fn centered_points(&self) -> impl Iterator<Item = Vec2> + '_ {
        let center = self.bounds.center();
        self.points
            .iter()
            .map(move |point| point.as_vec2() * self.quantum - center)
    }

    /// Tessellates the stroke around its centre, in its own space.
    pub(in crate::canvas) fn mesh(&self) -> Mesh {
        let points: Vec<_> = self.centered_points().collect();
        let mut builder = MeshBuilder::default();
        builder.stroke(&points, self.width * 0.5, self.quantum);
        builder.build()
    }

    /// Whether the ink of the stroke placed at `geometry` comes within `slop` of `point`.
    pub(in crate::canvas) fn hits(&self, geometry: ImageGeometry, point: Vec2, slop: f32) -> bool {
        let to_local = self.bounds.size() / geometry.size;
        let local = (point - geometry.translation.truncate()) * to_local;
        let reach = self.width * 0.5 + slop * to_local.max_element();
        let mut points = self.centered_points();
        let Some(mut previous) = points.next() else {
            return false;
        };
        if previous.distance_squared(local) <= reach * reach {
            return true;
        }
        points.any(|next| {
            let hit = distance_to_segment(local, previous, next) <= reach;
            previous = next;
            hit
        })
    }
}

/// The mesh of a stroke still being drawn, around the first point of its path. It skips the
/// simplification, which only pays off once the stroke is kept.
pub(super) fn live_mesh(path: &[Vec2], width: f32, scale: f32) -> Mesh {
    let mut builder = MeshBuilder::default();
    if let Some(&origin) = path.first() {
        let points: Vec<_> = path.iter().map(|&point| point - origin).collect();
        builder.stroke(&points, width * 0.5, QUANTUM_POINTS * scale);
    }
    builder.build()
}

fn distance_to_segment(point: Vec2, start: Vec2, end: Vec2) -> f32 {
    let along = end - start;
    let length = along.length_squared();
    let t = if length > 0.0 {
        ((point - start).dot(along) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    point.distance(start + along * t)
}

/// Ramer–Douglas–Peucker simplification that keeps both ends.
fn simplify(path: &[Vec2], tolerance: f32) -> Vec<Vec2> {
    if path.len() <= 2 {
        return path.to_vec();
    }
    let mut keep = vec![false; path.len()];
    keep[0] = true;
    keep[path.len() - 1] = true;
    let mut spans = vec![(0, path.len() - 1)];
    while let Some((first, last)) = spans.pop() {
        let (index, distance) = (first + 1..last)
            .map(|index| {
                (
                    index,
                    distance_to_segment(path[index], path[first], path[last]),
                )
            })
            .fold((first, 0.0), |best, candidate| {
                if candidate.1 > best.1 {
                    candidate
                } else {
                    best
                }
            });
        if distance > tolerance {
            keep[index] = true;
            spans.push((first, index));
            spans.push((index, last));
        }
    }
    path.iter()
        .zip(keep)
        .filter_map(|(&point, keep)| keep.then_some(point))
        .collect()
}

/// Samples a smooth curve through every point: cubic Bézier spans whose handles follow the
/// bisector of the neighbouring segments. Handles are no longer than a third of the shorter
/// neighbouring segment, so a long straight run stays straight next to a tight curve, and turns
/// sharper than [`CORNER_COS`] stay corners.
pub(super) fn smooth(points: &[Vec2], step: f32) -> Vec<Vec2> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let handles: Vec<Vec2> = (0..points.len())
        .map(|index| {
            let (Some(&previous), Some(&next)) = (
                index.checked_sub(1).and_then(|index| points.get(index)),
                points.get(index + 1),
            ) else {
                return Vec2::ZERO;
            };
            let point = points[index];
            let (incoming, outgoing) = (point - previous, next - point);
            let (incoming_length, outgoing_length) = (incoming.length(), outgoing.length());
            let (incoming, outgoing) = (incoming / incoming_length, outgoing / outgoing_length);
            if !incoming.is_finite() || !outgoing.is_finite() || incoming.dot(outgoing) < CORNER_COS
            {
                return Vec2::ZERO;
            }
            (incoming + outgoing).normalize_or_zero() * incoming_length.min(outgoing_length) / 3.0
        })
        .collect();
    let mut curve = vec![points[0]];
    for span in 0..points.len() - 1 {
        let (start, end) = (points[span], points[span + 1]);
        let (first, second) = (start + handles[span], end - handles[span + 1]);
        let pieces = if handles[span] == Vec2::ZERO && handles[span + 1] == Vec2::ZERO {
            1
        } else {
            ((start.distance(end) / step).ceil() as usize).clamp(1, MAX_PIECES_PER_SPAN)
        };
        for piece in 1..=pieces {
            let t = piece as f32 / pieces as f32;
            let u = 1.0 - t;
            curve.push(
                start * (u * u * u)
                    + first * (3.0 * u * u * t)
                    + second * (3.0 * u * t * t)
                    + end * (t * t * t),
            );
        }
    }
    curve
}

#[derive(Default)]
pub(super) struct MeshBuilder {
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

impl MeshBuilder {
    /// Adds a round-capped line of `half_width` along the smooth curve through `points`.
    /// `quantum` is the precision of the points, which sets how finely the curve is sampled.
    pub(super) fn stroke(&mut self, points: &[Vec2], half_width: f32, quantum: f32) {
        let mut curve = smooth(points, quantum * CURVE_STEP_QUANTA);
        curve.dedup_by(|next, previous| next.distance_squared(*previous) <= f32::EPSILON);
        let segments = disc_segments(half_width / (quantum * 8.0));
        let (Some(&first), Some(&last)) = (curve.first(), curve.last()) else {
            return;
        };
        self.disc(first, half_width, segments);
        if curve.len() == 1 {
            return;
        }
        self.disc(last, half_width, segments);

        let direction = |from: Vec2, to: Vec2| (to - from).normalize_or_zero();
        let mut incoming = direction(curve[0], curve[1]);
        let mut previous = self.pair(curve[0], incoming.perp() * half_width);
        for index in 1..curve.len() {
            let point = curve[index];
            let Some(&next) = curve.get(index + 1) else {
                let end = self.pair(point, incoming.perp() * half_width);
                self.quad(previous, end);
                break;
            };
            let outgoing = direction(point, next);
            let cos = incoming.dot(outgoing);
            if cos >= MITER_LIMIT_COS {
                let miter = (incoming.perp() + outgoing.perp()).normalize_or_zero();
                let current = self.pair(point, miter * half_width / miter.dot(incoming.perp()));
                self.quad(previous, current);
                previous = current;
            } else {
                // Sharp turns end the strip in a round join and start it again.
                let end = self.pair(point, incoming.perp() * half_width);
                self.quad(previous, end);
                self.disc(point, half_width, segments);
                previous = self.pair(point, outgoing.perp() * half_width);
            }
            incoming = outgoing;
        }
    }

    fn vertex(&mut self, position: Vec2) -> u32 {
        self.positions.push([position.x, position.y, 0.0]);
        (self.positions.len() - 1) as u32
    }

    fn pair(&mut self, center: Vec2, offset: Vec2) -> [u32; 2] {
        [self.vertex(center + offset), self.vertex(center - offset)]
    }

    fn quad(&mut self, [a_left, a_right]: [u32; 2], [b_left, b_right]: [u32; 2]) {
        self.indices
            .extend([a_left, a_right, b_left, a_right, b_right, b_left]);
    }

    fn disc(&mut self, center: Vec2, radius: f32, segments: u32) {
        let middle = self.vertex(center);
        let first = self.positions.len() as u32;
        for segment in 0..segments {
            let angle = TAU * segment as f32 / segments as f32;
            self.vertex(center + Vec2::from_angle(angle) * radius);
        }
        for segment in 0..segments {
            let next = (segment + 1) % segments;
            self.indices.extend([middle, first + segment, first + next]);
        }
    }

    pub(super) fn build(self) -> Mesh {
        Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::RENDER_WORLD,
        )
        .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, self.positions)
        .with_inserted_indices(Indices::U32(self.indices))
    }
}

/// Enough segments to keep a circle of `radius` screen points round at the drawing zoom and
/// somewhat beyond.
fn disc_segments(radius: f32) -> u32 {
    ((TAU * radius / 2.0).ceil() as u32).clamp(12, 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geometry(stroke: &Stroke, center: Vec2) -> ImageGeometry {
        ImageGeometry {
            translation: center.extend(0.0),
            size: stroke.size(),
        }
    }

    #[test]
    fn simplifies_quantizes_and_round_trips_a_path() {
        let path: Vec<_> = (0..=100)
            .map(|step| Vec2::new(10.0 + step as f32, 5.0))
            .chain((1..=50).map(|step| Vec2::new(110.0, 5.0 + step as f32)))
            .collect();
        let (stroke, center) = Stroke::from_path(&path, 4.0, [1, 2, 3, 255], 1.0).unwrap();

        // Two straight runs keep only their ends and the corner.
        assert_eq!(stroke.points.len(), 3);
        assert_eq!(stroke.size(), Vec2::new(104.0, 54.0));
        assert_eq!(center, Vec2::new(60.0, 30.0));

        let decoded = Stroke::decode(
            stroke.color(),
            stroke.width(),
            stroke.quantum(),
            &stroke.encode(),
        )
        .unwrap();
        assert_eq!(decoded.points, stroke.points);
        assert_eq!(decoded.bounds, stroke.bounds);
    }

    #[test]
    fn a_click_without_movement_is_a_dot_the_size_of_the_brush() {
        let (stroke, center) = Stroke::from_path(&[Vec2::new(3.0, 4.0)], 6.0, [0; 4], 0.5).unwrap();
        assert_eq!(stroke.size(), Vec2::splat(6.0));
        assert_eq!(center, Vec2::new(3.0, 4.0));
        assert!(stroke.mesh().count_vertices() > 0);
    }

    #[test]
    fn rejects_invalid_stored_strokes() {
        assert!(Stroke::decode([0; 4], 1.0, 1.0, &[]).is_none());
        assert!(Stroke::decode([0; 4], 1.0, 1.0, &[1]).is_none());
        assert!(Stroke::decode([0; 4], 0.0, 1.0, &[1, 2]).is_none());
        assert!(Stroke::decode([0; 4], 1.0, f32::NAN, &[1, 2]).is_none());
        assert!(Stroke::decode([0; 4], 1.0, 1.0, &[i32::MAX, 0, 1, 0]).is_none());
    }

    #[test]
    fn hits_only_near_the_ink_and_follows_resizing() {
        let path = [Vec2::new(0.0, 0.0), Vec2::new(100.0, 100.0)];
        let (stroke, center) = Stroke::from_path(&path, 2.0, [0; 4], 1.0).unwrap();
        let placed = geometry(&stroke, center);
        assert!(stroke.hits(placed, Vec2::new(50.0, 50.0), 0.0));
        assert!(!stroke.hits(placed, Vec2::new(90.0, 10.0), 0.0));
        assert!(!stroke.hits(placed, Vec2::new(53.0, 50.0), 0.0));
        assert!(stroke.hits(placed, Vec2::new(53.0, 50.0), 2.0));

        let doubled = ImageGeometry {
            size: placed.size * 2.0,
            ..placed
        };
        assert!(stroke.hits(doubled, Vec2::new(130.0, 130.0), 0.0));
        assert!(!stroke.hits(placed, Vec2::new(130.0, 130.0), 0.0));
    }

    #[test]
    fn smooth_curve_passes_through_every_point_and_keeps_corners() {
        let arc: Vec<_> = (0..6)
            .map(|step| Vec2::from_angle(step as f32 * 0.2) * 50.0)
            .collect();
        let curve = smooth(&arc, 1.0);
        for &point in &arc {
            assert!(curve.iter().any(|sample| sample.distance(point) < 1e-3));
        }
        assert!(
            curve
                .windows(2)
                .all(|pair| pair[0].distance(pair[1]) <= 1.6)
        );
        // The curve bends outwards between the points, like the arc they sample.
        let middle = curve[curve.len() / 2 - 5];
        assert!(middle.length() > 49.9);

        let corner = [Vec2::ZERO, Vec2::new(10.0, 0.0), Vec2::new(10.0, 10.0)];
        assert_eq!(smooth(&corner, 1.0), corner);
    }

    #[test]
    fn mesh_stays_within_the_stroke_bounds() {
        let path: Vec<_> = (0..200)
            .map(|step| {
                let angle = step as f32 * 0.1;
                Vec2::from_angle(angle) * (20.0 + step as f32)
            })
            .collect();
        let (stroke, _) = Stroke::from_path(&path, 8.0, [0; 4], 1.0).unwrap();
        let mesh = stroke.mesh();
        let Some(positions) = mesh
            .attribute(Mesh::ATTRIBUTE_POSITION)
            .and_then(|positions| positions.as_float3())
        else {
            panic!("expected positions");
        };
        let half = stroke.size() * 0.5 + 0.5;
        assert!(
            positions
                .iter()
                .all(|&[x, y, _]| x.abs() <= half.x && y.abs() <= half.y)
        );
    }
}
