use std::{
    fs,
    io::{self, Write},
    path::Path,
    sync::Arc,
};

use bevy::prelude::*;
use serde::{Deserialize, Serialize};

use super::{
    super::{CanvasCamera, MAX_SCALE, MIN_SCALE},
    store::{BoardDirectory, Result, atomic_write},
};

const CAMERA_FILE: &str = "camera.json";

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
struct CameraView {
    x: f32,
    y: f32,
    scale: f32,
}

impl CameraView {
    fn from_camera(transform: &Transform, projection: &OrthographicProjection) -> Self {
        Self {
            x: transform.translation.x,
            y: transform.translation.y,
            scale: projection.scale,
        }
    }

    fn is_valid(self) -> bool {
        self.x.is_finite() && self.y.is_finite() && (MIN_SCALE..=MAX_SCALE).contains(&self.scale)
    }
}

#[derive(Resource)]
pub(super) struct CameraStorage {
    directory: Arc<BoardDirectory>,
    initial: CameraView,
    latest: CameraView,
}

impl CameraStorage {
    pub(super) fn restore(
        directory: Arc<BoardDirectory>,
        transform: &mut Transform,
        projection: &mut OrthographicProjection,
    ) -> Self {
        let path = directory.root.join(CAMERA_FILE);
        match read_camera(&path) {
            Ok(Some(view)) => {
                transform.translation.x = view.x;
                transform.translation.y = view.y;
                projection.scale = view.scale;
            }
            Ok(None) => {}
            Err(error) => warn!("Could not restore camera from {}: {error}", path.display()),
        }
        let initial = CameraView::from_camera(transform, projection);
        Self {
            directory,
            initial,
            latest: initial,
        }
    }
}

impl Drop for CameraStorage {
    fn drop(&mut self) {
        // The window runner drops the world's resources on native application exit.
        if self.latest == self.initial {
            return;
        }
        let path = self.directory.root.join(CAMERA_FILE);
        if let Err(error) = atomic_write(&path, |file| {
            serde_json::to_writer(&mut *file, &self.latest)?;
            Ok(file.write_all(b"\n")?)
        }) {
            warn!("Could not save camera to {}: {error}", path.display());
        }
    }
}

pub(super) fn track_camera(
    storage: Option<ResMut<CameraStorage>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
) {
    let (Some(mut storage), (transform, Projection::Orthographic(projection))) = (storage, *camera)
    else {
        return;
    };
    let view = CameraView::from_camera(transform, projection);
    if view != storage.latest && view.is_valid() {
        storage.latest = view;
    }
}

fn read_camera(path: &Path) -> Result<Option<CameraView>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let view: CameraView = serde_json::from_slice(&bytes)?;
    if !view.is_valid() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid camera position or scale",
        )
        .into());
    }
    Ok(Some(view))
}
