use std::collections::VecDeque;

use bevy::prelude::*;
use uuid::Uuid;

use super::board_images::{BoardImages, ImageGeometry, ImageSnapshot};

const HISTORY_LIMIT: usize = 100;

#[derive(Resource, Default)]
pub(super) struct ImageHistory {
    undo: VecDeque<ImageEdit>,
    redo: Vec<ImageEdit>,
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

    pub(super) fn step(&mut self, images: &mut BoardImages, step: HistoryStep) {
        match step {
            HistoryStep::Undo => {
                if let Some(edit) = self.undo.pop_back() {
                    edit.apply(images, step);
                    self.redo.push(edit);
                }
            }
            HistoryStep::Redo => {
                if let Some(edit) = self.redo.pop() {
                    edit.apply(images, step);
                    self.undo.push_back(edit);
                }
            }
        }
    }
}

impl ImageEdit {
    fn apply(&self, images: &mut BoardImages, step: HistoryStep) {
        match (self, step) {
            (Self::Insert(snapshot), HistoryStep::Redo) => {
                images.insert(snapshot.clone());
            }
            (Self::Insert(snapshot), HistoryStep::Undo) => {
                images.remove(snapshot.id);
            }
            (Self::Delete(snapshots), HistoryStep::Undo) => {
                for snapshot in snapshots {
                    images.insert(snapshot.clone());
                }
            }
            (Self::Delete(snapshots), HistoryStep::Redo) => {
                for snapshot in snapshots {
                    images.remove(snapshot.id);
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
        }
    }
}
