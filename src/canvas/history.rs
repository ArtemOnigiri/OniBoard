use std::collections::{HashMap, HashSet, VecDeque};

use bevy::prelude::*;
use uuid::Uuid;

use super::images::BoardImage;

const HISTORY_LIMIT: usize = 100;

#[derive(Resource, Default)]
pub(super) struct ImageHistory {
    undo: VecDeque<ImageEdit>,
    redo: Vec<ImageEdit>,
}

#[derive(Bundle, Clone)]
pub(super) struct ImageSnapshot {
    pub image: BoardImage,
    pub transform: Transform,
    pub sprite: Sprite,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ImageGeometry {
    pub translation: Vec3,
    pub size: Option<Vec2>,
}

impl ImageGeometry {
    pub(super) fn read(transform: &Transform, sprite: &Sprite) -> Self {
        Self {
            translation: transform.translation,
            size: sprite.custom_size,
        }
    }

    pub(super) fn apply(self, transform: Mut<Transform>, sprite: Mut<Sprite>) {
        transform
            .map_unchanged(|transform| &mut transform.translation)
            .set_if_neq(self.translation);
        sprite
            .map_unchanged(|sprite| &mut sprite.custom_size)
            .set_if_neq(self.size);
    }
}

pub(super) enum ImageEdit {
    Insert(ImageSnapshot),
    Delete(Vec<ImageSnapshot>),
    Geometry(Vec<GeometryChange>),
}

pub(super) struct GeometryChange {
    pub image: Uuid,
    pub before: ImageGeometry,
    pub after: ImageGeometry,
}

#[derive(Clone, Copy)]
pub(super) enum HistoryStep {
    Undo,
    Redo,
}

impl ImageHistory {
    pub(super) fn record(&mut self, edit: ImageEdit) {
        self.redo.clear();
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back(edit);
    }

    pub(super) fn step(world: &mut World, step: HistoryStep) {
        world.resource_scope(|world, mut history: Mut<Self>| match step {
            HistoryStep::Undo => {
                if let Some(edit) = history.undo.pop_back() {
                    edit.apply(world, step);
                    history.redo.push(edit);
                }
            }
            HistoryStep::Redo => {
                if let Some(edit) = history.redo.pop() {
                    edit.apply(world, step);
                    history.undo.push_back(edit);
                }
            }
        });
    }
}

impl ImageEdit {
    fn apply(&self, world: &mut World, step: HistoryStep) {
        match (self, step) {
            (Self::Insert(snapshot), HistoryStep::Redo) => {
                world.spawn(snapshot.clone());
            }
            (Self::Insert(snapshot), HistoryStep::Undo) => {
                let entity = world
                    .query::<(Entity, &BoardImage)>()
                    .iter(world)
                    .find_map(|(entity, image)| (image.id == snapshot.image.id).then_some(entity));
                if let Some(entity) = entity {
                    world.despawn(entity);
                }
            }
            (Self::Delete(snapshots), HistoryStep::Undo) => {
                world.spawn_batch(snapshots.iter().cloned());
            }
            (Self::Delete(snapshots), HistoryStep::Redo) => {
                let ids: HashSet<_> = snapshots.iter().map(|snapshot| snapshot.image.id).collect();
                let entities: Vec<_> = world
                    .query::<(Entity, &BoardImage)>()
                    .iter(world)
                    .filter_map(|(entity, image)| ids.contains(&image.id).then_some(entity))
                    .collect();
                for entity in entities {
                    world.despawn(entity);
                }
            }
            (Self::Geometry(changes), _) => {
                let geometries: HashMap<_, _> = changes
                    .iter()
                    .map(|change| {
                        let geometry = match step {
                            HistoryStep::Undo => change.before,
                            HistoryStep::Redo => change.after,
                        };
                        (change.image, geometry)
                    })
                    .collect();
                for (image, transform, sprite) in world
                    .query::<(&BoardImage, &mut Transform, &mut Sprite)>()
                    .iter_mut(world)
                {
                    if let Some(geometry) = geometries.get(&image.id) {
                        geometry.apply(transform, sprite);
                    }
                }
            }
        }
    }
}
