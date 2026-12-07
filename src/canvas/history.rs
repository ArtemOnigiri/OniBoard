use std::collections::VecDeque;

use bevy::prelude::*;
use uuid::Uuid;

use super::board_images::{BoardImages, ImageGeometry, ImageSnapshot};

pub(super) const HISTORY_LIMIT: usize = 100;

#[derive(Resource, Default)]
pub(super) struct ImageHistory {
    undo: VecDeque<ImageEdit>,
    redo: Vec<ImageEdit>,
}

pub(super) enum ImageEdit {
    Insert(Vec<ImageSnapshot>),
    Delete(Vec<ImageSnapshot>),
    Geometry(Vec<GeometryChange>),
    /// A shader's code panel was hidden or shown, which also resized the item.
    ShaderCode(GeometryChange),
    /// Items whose content changed, such as a text block's text or colour, as they were
    /// before and after.
    Replace(Vec<(ImageSnapshot, ImageSnapshot)>),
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

    pub(super) fn step(&mut self, images: &mut BoardImages, step: HistoryStep) {
        match step {
            HistoryStep::Undo => {
                if let Some(mut edit) = self.undo.pop_back() {
                    edit.apply(images, step);
                    self.redo.push(edit);
                }
            }
            HistoryStep::Redo => {
                if let Some(mut edit) = self.redo.pop() {
                    edit.apply(images, step);
                    self.undo.push_back(edit);
                }
            }
        }
    }
}

impl ImageEdit {
    fn apply(&mut self, images: &mut BoardImages, step: HistoryStep) {
        match (self, step) {
            (Self::Insert(snapshots), HistoryStep::Redo)
            | (Self::Delete(snapshots), HistoryStep::Undo) => {
                for snapshot in snapshots {
                    images.insert(snapshot.clone());
                }
            }
            (Self::Insert(snapshots), HistoryStep::Undo)
            | (Self::Delete(snapshots), HistoryStep::Redo) => {
                for snapshot in snapshots {
                    if let Some(removed) = images.remove(snapshot.id)
                        && removed.shader().is_some()
                    {
                        snapshot.content = removed.content;
                    }
                }
            }
            (Self::Geometry(changes), _) => {
                for change in changes {
                    let geometry = match step {
                        HistoryStep::Undo => change.before,
                        HistoryStep::Redo => change.after,
                    };
                    images.set_geometry(change.image, geometry);
                }
            }
            (Self::ShaderCode(change), _) => {
                let geometry = match step {
                    HistoryStep::Undo => change.before,
                    HistoryStep::Redo => change.after,
                };
                images.set_shader_code(change.image, geometry);
            }
            (Self::Replace(changes), _) => {
                for (before, after) in changes {
                    images.insert(match step {
                        HistoryStep::Undo => before.clone(),
                        HistoryStep::Redo => after.clone(),
                    });
                }
            }
        }
    }
}
