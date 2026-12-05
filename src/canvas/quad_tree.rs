use bevy::{math::DVec2, prelude::*};
use uuid::Uuid;

const BUCKET_SIZE: usize = 12;
const MIN_CELL_SIZE: f64 = 1.0 / 1024.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Bounds {
    min: DVec2,
    max: DVec2,
}

impl Bounds {
    pub(super) fn centered(center: Vec2, size: Vec2) -> Self {
        let center = center.as_dvec2();
        let half_size = size.as_dvec2() * 0.5;
        let mut min = center - half_size;
        let mut max = center + half_size;
        // Preserve a positive extent below the precision of its world position.
        for axis in 0..2 {
            if half_size[axis] > 0.0 && min[axis] == max[axis] {
                min[axis] = min[axis].next_down();
                max[axis] = max[axis].next_up();
            }
        }
        Self { min, max }
    }

    pub(super) fn from_rect(rect: Rect) -> Self {
        Self {
            min: rect.min.as_dvec2(),
            max: rect.max.as_dvec2(),
        }
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            min: self.min.min(other.min),
            max: self.max.max(other.max),
        }
    }

    pub(super) fn extend_y(self, below: f32, above: f32) -> Self {
        Self {
            min: self.min - DVec2::Y * f64::from(below),
            max: self.max + DVec2::Y * f64::from(above),
        }
    }

    pub(super) fn center(self) -> DVec2 {
        (self.min + self.max) * 0.5
    }

    pub(super) fn overlaps(self, other: Self) -> bool {
        self.min.cmplt(other.max).all() && other.min.cmplt(self.max).all()
    }

    fn intersects(self, other: Self) -> bool {
        self.min.cmple(other.max).all() && other.min.cmple(self.max).all()
    }

    fn contains(self, other: Self) -> bool {
        self.min.cmple(other.min).all() && self.max.cmpge(other.max).all()
    }
}

pub(super) struct QuadTree(Box<Node>);

impl Default for QuadTree {
    fn default() -> Self {
        Self(Box::new(Node::new(Bounds {
            min: DVec2::splat(-512.0),
            max: DVec2::splat(512.0),
        })))
    }
}

impl QuadTree {
    pub(super) fn insert(&mut self, id: Uuid, bounds: Bounds) {
        while !self.0.bounds.contains(bounds) {
            let old = self.0.bounds;
            let size = old.max - old.min;
            let left = bounds.min.x < old.min.x;
            let down = bounds.min.y < old.min.y;
            let min = old.min
                - DVec2::new(
                    if left { size.x } else { 0.0 },
                    if down { size.y } else { 0.0 },
                );
            let max = old.max
                + DVec2::new(
                    if left { 0.0 } else { size.x },
                    if down { 0.0 } else { size.y },
                );
            let root = Box::new(Node::new(Bounds { min, max }));
            let old = std::mem::replace(&mut self.0, root);
            let center = DVec2::new(
                if left {
                    old.bounds.min.x
                } else {
                    old.bounds.max.x
                },
                if down {
                    old.bounds.min.y
                } else {
                    old.bounds.max.y
                },
            );
            let mut children = Children::new(center);
            children.nodes[usize::from(left) | (usize::from(down) << 1)] = Some(old);
            self.0.children = Some(Box::new(children));
        }
        self.0.insert(Entry { id, bounds });
    }

    pub(super) fn remove(&mut self, id: Uuid, bounds: Bounds) {
        self.0.remove(id, bounds);
    }

    pub(super) fn query(&self, area: Bounds, mut visit: impl FnMut(Uuid)) {
        self.0.query(area, &mut visit);
    }
}

#[derive(Clone, Copy)]
struct Entry {
    id: Uuid,
    bounds: Bounds,
}

struct Node {
    bounds: Bounds,
    entries: Vec<Entry>,
    children: Option<Box<Children>>,
}

struct Children {
    center: DVec2,
    nodes: [Option<Box<Node>>; 4],
}

impl Children {
    fn new(center: DVec2) -> Self {
        Self {
            center,
            nodes: std::array::from_fn(|_| None),
        }
    }
}

impl Node {
    fn new(bounds: Bounds) -> Self {
        Self {
            bounds,
            entries: Vec::new(),
            children: None,
        }
    }

    fn insert(&mut self, entry: Entry) {
        if let Some(children) = &mut self.children
            && let Some(index) = child_index(children.center, entry.bounds)
        {
            let child = children.nodes[index].get_or_insert_with(|| {
                Box::new(Self::new(child_bounds(self.bounds, children.center, index)))
            });
            child.insert(entry);
            return;
        }

        self.entries.push(entry);
        let center = (self.bounds.min + self.bounds.max) * 0.5;
        if self.children.is_none()
            && self.entries.len() > BUCKET_SIZE
            && (self.bounds.max - self.bounds.min).min_element() > MIN_CELL_SIZE
            && center.cmpgt(self.bounds.min).all()
            && center.cmplt(self.bounds.max).all()
            && child_index(center, entry.bounds).is_some()
        {
            self.children = Some(Box::new(Children::new(center)));
            for entry in std::mem::take(&mut self.entries) {
                self.insert(entry);
            }
        }
    }

    fn remove(&mut self, id: Uuid, bounds: Bounds) {
        if let Some(children) = &mut self.children
            && let Some(index) = child_index(children.center, bounds)
        {
            if let Some(child) = &mut children.nodes[index] {
                child.remove(id, bounds);
                if child.entries.is_empty() && child.children.is_none() {
                    children.nodes[index] = None;
                }
            }
            if children.nodes.iter().all(Option::is_none) {
                self.children = None;
            }
        } else if let Some(index) = self.entries.iter().position(|entry| entry.id == id) {
            self.entries.swap_remove(index);
        }
    }

    fn query(&self, area: Bounds, visit: &mut impl FnMut(Uuid)) {
        if !self.bounds.intersects(area) {
            return;
        }
        for entry in &self.entries {
            if entry.bounds.intersects(area) {
                visit(entry.id);
            }
        }
        if let Some(children) = &self.children {
            for child in children.nodes.iter().flatten() {
                child.query(area, visit);
            }
        }
    }
}

fn child_index(center: DVec2, entry: Bounds) -> Option<usize> {
    let side = |min, max, middle| {
        if max <= middle {
            Some(0)
        } else if min >= middle {
            Some(1)
        } else {
            None
        }
    };
    Some(
        side(entry.min.x, entry.max.x, center.x)?
            | (side(entry.min.y, entry.max.y, center.y)? << 1),
    )
}

fn child_bounds(parent: Bounds, center: DVec2, index: usize) -> Bounds {
    let right = index & 1 != 0;
    let top = index & 2 != 0;
    Bounds {
        min: DVec2::new(
            if right { center.x } else { parent.min.x },
            if top { center.y } else { parent.min.y },
        ),
        max: DVec2::new(
            if right { parent.max.x } else { center.x },
            if top { parent.max.y } else { center.y },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanding_tree_matches_a_full_scan_for_mixed_sizes() {
        let mut tree = QuadTree::default();
        let mut entries: Vec<_> = (0..400)
            .map(|i| {
                let center = Vec2::new(
                    (i % 20) as f32 * 75.0 - 510.0,
                    (i / 20) as f32 * 86.0 - 690.0,
                );
                let size = Vec2::splat(if i % 9 == 0 { 1_400.0 } else { 0.01 });
                (Uuid::from_u128(i + 1), Bounds::centered(center, size))
            })
            .collect();
        entries.push((
            Uuid::from_u128(401),
            Bounds::centered(
                Vec2::new(-f32::MAX / 2.0, f32::MAX / 2.0),
                Vec2::splat(f32::MIN_POSITIVE),
            ),
        ));
        entries.push((
            Uuid::from_u128(402),
            Bounds::centered(Vec2::ZERO, Vec2::splat(f32::MAX)),
        ));
        for &(id, bounds) in &entries {
            tree.insert(id, bounds);
        }
        for bounds in entries.iter().map(|(_, bounds)| *bounds) {
            let mut actual = Vec::new();
            tree.query(bounds, |id| actual.push(id));
            actual.sort_unstable();
            let expected: Vec<_> = entries
                .iter()
                .filter(|(_, entry)| bounds.intersects(*entry))
                .map(|(id, _)| *id)
                .collect();
            assert_eq!(actual, expected);
        }
        for (id, bounds) in entries {
            tree.remove(id, bounds);
            tree.query(bounds, |found| assert_ne!(found, id));
        }
    }
}
