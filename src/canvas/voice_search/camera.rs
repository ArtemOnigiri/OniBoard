use std::time::{Duration, Instant};

use bevy::{
    prelude::*,
    window::{PrimaryWindow, RequestRedraw},
};
use uuid::Uuid;

use crate::canvas::{
    CanvasCamera, MAX_SCALE, MIN_SCALE,
    board_images::{BoardImages, ImageGeometry},
};

use super::VoiceSearch;

const DURATION: Duration = Duration::from_millis(520);
const FRAME_FRACTION: f32 = 0.5;

#[derive(Default, Resource)]
pub(in crate::canvas) struct CameraFlight(Option<Flight>);

struct Flight {
    target: Uuid,
    origin: Option<(Instant, Vec2, f32)>,
}

impl CameraFlight {
    pub(super) fn start(&mut self, target: Uuid) {
        self.0 = Some(Flight {
            target,
            origin: None,
        });
    }

    pub(in crate::canvas) fn cancel(&mut self) {
        self.0 = None;
    }
}

pub(super) fn fly_to_result(
    mut flight: ResMut<CameraFlight>,
    camera: Single<(&mut Transform, &mut Projection), With<CanvasCamera>>,
    window: Single<&Window, With<PrimaryWindow>>,
    board: Res<BoardImages>,
    search: Res<VoiceSearch>,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    let Some(active) = &mut flight.0 else { return };
    let Some(item) = board.get(active.target) else {
        flight.cancel();
        return;
    };
    let (mut transform, mut projection) = camera.into_inner();
    let Projection::Orthographic(projection) = &mut *projection else {
        flight.cancel();
        return;
    };
    let now = Instant::now();
    let (started, center, scale) =
        *active
            .origin
            .get_or_insert((now, transform.translation.truncate(), projection.scale));
    let progress = (now.duration_since(started).as_secs_f32() / DURATION.as_secs_f32()).min(1.0);
    let t = progress * progress * (3.0 - 2.0 * progress);
    let (target, target_scale) = destination(item.geometry, window.size(), search.width(&window));
    transform.translation = center.lerp(target, t).extend(transform.translation.z);
    projection.scale = (scale.ln() + t * (target_scale.ln() - scale.ln())).exp();
    if progress == 1.0 {
        transform.translation = target.extend(transform.translation.z);
        projection.scale = target_scale;
        flight.cancel();
    } else {
        redraw.write(RequestRedraw);
    }
}

fn destination(geometry: ImageGeometry, viewport: Vec2, panel: f32) -> (Vec2, f32) {
    let available = (viewport - Vec2::X * panel).max(Vec2::ONE);
    let scale = (geometry.size / (available * FRAME_FRACTION))
        .max_element()
        .clamp(MIN_SCALE, MAX_SCALE);
    // The image is centered in the visible board area to the right of the panel.
    (
        geometry.translation.truncate() - Vec2::X * panel * scale * 0.5,
        scale,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_wide_and_tall_images_in_half_of_the_uncovered_area() {
        let mut image = ImageGeometry {
            translation: Vec3::new(800.0, -300.0, 4.0),
            size: Vec2::new(150.0, 60.0),
        };
        let viewport = Vec2::new(800.0, 400.0);
        let (center, scale) = destination(image, viewport, 200.0);
        assert_eq!(scale, 0.5);
        assert_eq!(image.size / scale, Vec2::new(300.0, 120.0));
        assert_eq!(center, Vec2::new(750.0, -300.0));

        image.size = Vec2::new(120.0, 400.0);
        let (center, scale) = destination(image, viewport, 200.0);
        assert_eq!(scale, 2.0);
        assert_eq!(image.size / scale, Vec2::new(60.0, 200.0));
        assert_eq!(center, Vec2::new(600.0, -300.0));
    }

    #[test]
    fn respects_camera_zoom_limits_when_framing_results() {
        let mut image = ImageGeometry {
            translation: Vec3::ZERO,
            size: Vec2::ONE,
        };
        let viewport = Vec2::new(800.0, 400.0);
        assert_eq!(destination(image, viewport, 0.0).1, MIN_SCALE);
        image.size = Vec2::splat(100_000.0);
        assert_eq!(destination(image, viewport, 0.0).1, MAX_SCALE);
    }
}
