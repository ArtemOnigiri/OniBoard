mod animation;
mod source;

use std::{
    f32::consts::FRAC_PI_2,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bevy::{
    camera::{RenderTarget, SubCameraView, primitives::Aabb, visibility::RenderLayers},
    gltf::{Gltf, GltfLoaderSettings},
    prelude::*,
    render::{
        Render, RenderApp, RenderSystems,
        render_resource::{PipelineCache, TextureFormat},
    },
    window::{PrimaryWindow, RequestRedraw},
    world_serialization::{WorldAssetRoot, WorldInstanceReady},
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    CanvasCamera,
    board_images::{BoardImages, SyncVisibleImages},
    images::BoardImage,
    shader::{FRAME_COLOR, HEADER_SHARE},
};
use animation::{
    AnimationList, RigAnimations, control_animations, prepare_animations, sync_animation_lists,
};
use source::{MODEL_SOURCE, ModelSources};

pub(super) use animation::{ModelAnimations, animation_row_at, list_bounds};

pub(crate) use source::ModelSourcePlugin;
pub(super) use source::{MODELS, ModelFile, is_model, model_extension, read_model};

/// Base size in logical pixels before fitting and scaling a newly imported model.
pub(super) const MODEL_DISPLAY_SIZE: UVec2 = UVec2::new(640, 480);
/// The header that moves the model around the board looks like a shader's.
const MODEL_FRAME: Color = FRAME_COLOR;
const MODEL_BACKGROUND: Color = Color::srgb_u8(44, 44, 44);
/// The longest edge of a model's render target, within the GPU's default texture limit.
const MAX_TARGET_EDGE: f32 = 8192.0;
/// The longest edge of the whole image a model's camera renders a part of. Offsets into it stay
/// exact in `f32`.
const MAX_FULL_EDGE: f32 = 16_777_216.0;
/// The share of the screen rendered beyond each of its edges, so that panning a zoomed-in model
/// does not render it again on every frame.
const CROP_MARGIN: f32 = 0.125;
const FIELD_OF_VIEW: f32 = 0.6;
const FIT_MARGIN: f32 = 1.1;
const ORBIT_SPEED: f32 = 0.008;
const MAX_PITCH: f32 = FRAC_PI_2 - 0.01;
const MIN_DISTANCE: f32 = 0.02;
const MAX_DISTANCE: f32 = 50.0;
/// How long a model's camera keeps rendering after its last change. A still model keeps the
/// last image in its texture, but uploads and material preparation can land a few frames late.
const SETTLE_TIME: Duration = Duration::from_millis(250);

pub(super) struct ModelPlugin;

impl Plugin for ModelPlugin {
    fn build(&self, app: &mut App) {
        let compiling = PipelinesCompiling::default();
        if let Some(render_app) = app.get_sub_app_mut(RenderApp) {
            render_app
                .insert_resource(compiling.clone())
                .add_systems(Render, report_pipelines.in_set(RenderSystems::Cleanup));
        }
        app.insert_resource(compiling)
            .init_resource::<ModelLayers>()
            .init_resource::<ModelAnimations>()
            .add_observer(mark_stage_spawned)
            .add_observer(release_model_view)
            .add_systems(
                Update,
                (
                    start_model_views,
                    frame_models,
                    prepare_animations,
                    control_animations,
                    sync_model_views,
                    sync_animation_lists,
                )
                    .chain()
                    .after(SyncVisibleImages),
            );
    }
}

/// Whether the render world still waits for pipelines. Cameras skip meshes until their
/// pipelines are compiled, so a model keeps rendering until nothing is left to compile.
#[derive(Resource, Clone, Default)]
struct PipelinesCompiling(Arc<AtomicBool>);

fn report_pipelines(cache: Res<PipelineCache>, compiling: Res<PipelinesCompiling>) {
    let waiting = cache.waiting_pipelines().next().is_some();
    compiling.0.store(waiting, Ordering::Relaxed);
}

#[derive(Message)]
pub(super) enum ModelAction {
    /// Rotates the camera around the model by a pointer drag in logical pixels.
    Orbit(Uuid, Vec2),
    /// Moves the model with the fingers, in logical pixels with Y pointing down.
    Pan(Uuid, Vec2),
    Zoom(Uuid, f32),
    /// Starts the animation with this index in the model's list, or stops it if it plays.
    ToggleAnimation(Uuid, usize),
}

/// The camera around a model, saved with the board.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub(super) struct ModelOrbit {
    pub yaw: f32,
    pub pitch: f32,
    /// The camera distance relative to the distance that fits the whole model.
    pub distance: f32,
    /// The point the camera orbits, relative to the model's center, in bounding radii.
    pub focus: [f32; 3],
}

impl Default for ModelOrbit {
    fn default() -> Self {
        Self {
            yaw: -0.6,
            pitch: 0.35,
            distance: 1.0,
            focus: [0.0; 3],
        }
    }
}

impl ModelOrbit {
    pub(super) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(super) fn normalized(self) -> Self {
        let default = Self::default();
        let finite = |value: f32, fallback: f32| if value.is_finite() { value } else { fallback };
        let focus = Vec3::from(self.focus);
        Self {
            yaw: finite(self.yaw, default.yaw),
            pitch: finite(self.pitch, default.pitch).clamp(-MAX_PITCH, MAX_PITCH),
            distance: finite(self.distance, default.distance).clamp(MIN_DISTANCE, MAX_DISTANCE),
            focus: if focus.is_finite() {
                self.focus
            } else {
                default.focus
            },
        }
    }

    fn rotation(&self) -> Quat {
        Quat::from_euler(EulerRot::YXZ, self.yaw, -self.pitch, 0.0)
    }
}

/// Returns the model whose viewport is under `point`, where a press orbits the model.
pub(super) fn model_viewport_at(board: &BoardImages, point: Vec2) -> Option<Uuid> {
    if !board.has_models() {
        return None;
    }
    let item = board.at(point)?;
    (is_model(&item.media()?.path) && viewport_rect(item.geometry.rect()).contains(point))
        .then_some(item.id)
}

/// Everything below the header, which takes the same share of the height as a shader's.
fn viewport_rect(body: Rect) -> Rect {
    Rect::from_corners(
        body.min,
        Vec2::new(body.max.x, body.max.y - body.height() * HEADER_SHARE),
    )
}

/// Shows a model on a board item. The item's sprite shows as the header, and a child sprite shows
/// what a dedicated 3D camera renders on its own render layer.
#[derive(Component)]
pub(super) struct ModelView {
    file: Arc<ModelFile>,
    orbit: ModelOrbit,
    rig: Option<ModelRig>,
    list: Option<AnimationList>,
}

impl ModelView {
    pub(super) fn new(file: Arc<ModelFile>) -> Self {
        Self {
            file,
            orbit: ModelOrbit::default(),
            rig: None,
            list: None,
        }
    }
}

struct ModelRig {
    layer: usize,
    stage: Entity,
    camera: Entity,
    light: Entity,
    viewport: Entity,
    target: Handle<Image>,
    crop: ModelCrop,
    gltf: Handle<Gltf>,
    scene: SceneState,
    /// Set once the scene is ready.
    animation: Option<RigAnimations>,
    /// The camera renders until this moment and then leaves its last image in the target.
    render_until: Instant,
}

/// Extends the camera's rendering after a change and tells whether it renders this frame.
fn keep_rendering(render_until: &mut Instant, now: Instant, changed: bool) -> bool {
    if changed {
        *render_until = now + SETTLE_TIME;
    }
    now < *render_until
}

/// The part of the model's whole image that its camera renders into the target. The whole image
/// has the viewport's size at screen density; once it outgrows the screen, only a screen-sized
/// window around the visible part of it is rendered.
#[derive(Clone, Copy, PartialEq, Debug)]
struct ModelCrop {
    full: UVec2,
    /// In pixels of the whole image, from its top left corner.
    rect: URect,
}

impl ModelCrop {
    const EMPTY: Self = Self {
        full: UVec2::ONE,
        rect: URect {
            min: UVec2::ZERO,
            max: UVec2::ONE,
        },
    };

    fn sub_view(&self) -> Option<SubCameraView> {
        (self.rect.min != UVec2::ZERO || self.rect.max != self.full).then(|| SubCameraView {
            full_size: self.full,
            offset: self.rect.min.as_vec2(),
            size: self.rect.size(),
        })
    }
}

enum SceneState {
    Loading,
    Spawning,
    Ready { center: Vec3, radius: f32 },
    Failed,
}

#[derive(Component, Default)]
struct ModelStage {
    spawned: bool,
}

#[derive(Component)]
struct ModelViewport;

#[derive(Resource, Default)]
struct ModelLayers {
    free: Vec<usize>,
    used: usize,
}

impl ModelLayers {
    fn take(&mut self) -> usize {
        self.free.pop().unwrap_or_else(|| {
            // Layer 0 belongs to the board.
            self.used += 1;
            self.used
        })
    }
}

fn render_target(size: UVec2) -> Image {
    let mut image = Image::new_target_texture(size.x, size.y, TextureFormat::Rgba8UnormSrgb, None);
    // The camera fills the texture on the GPU.
    image.data = None;
    image
}

fn start_model_views(
    mut commands: Commands,
    asset_server: Option<Res<AssetServer>>,
    sources: Option<Res<ModelSources>>,
    board: Res<BoardImages>,
    mut layers: ResMut<ModelLayers>,
    mut textures: ResMut<Assets<Image>>,
    mut views: Query<(Entity, &BoardImage, &mut Sprite, &mut ModelView), Added<ModelView>>,
) {
    for (entity, object, mut sprite, mut view) in &mut views {
        if let Some(item) = board.get(object.id) {
            view.orbit = item.orbit;
        }
        sprite.color = MODEL_FRAME;
        let (Some(asset_server), Some(sources)) = (&asset_server, &sources) else {
            continue;
        };
        sources.register(&object.asset, Arc::clone(&view.file));
        let gltf = asset_server
            .load_builder()
            .with_settings(|settings: &mut GltfLoaderSettings| {
                // The board places its own camera and light. Animations play from the list
                // under the model.
                settings.load_cameras = false;
                settings.load_lights = false;
            })
            .load(format!("{MODEL_SOURCE}://{}", object.asset));

        let layer = layers.take();
        let layers = RenderLayers::layer(layer);
        let crop = ModelCrop::EMPTY;
        let target = textures.add(render_target(crop.rect.size()));
        let camera = commands
            .spawn((
                Camera3d::default(),
                Camera {
                    order: -1,
                    clear_color: ClearColorConfig::Custom(MODEL_BACKGROUND),
                    ..default()
                },
                RenderTarget::Image(target.clone().into()),
                Projection::Perspective(PerspectiveProjection {
                    fov: FIELD_OF_VIEW,
                    ..default()
                }),
                AmbientLight {
                    brightness: 400.0,
                    ..default()
                },
                layers.clone(),
            ))
            .id();
        let light = commands
            .spawn((
                DirectionalLight {
                    illuminance: 6_000.0,
                    ..default()
                },
                layers.clone(),
            ))
            .id();
        let stage = commands
            .spawn((
                ModelStage::default(),
                Transform::default(),
                Visibility::Visible,
            ))
            .add_children(&[camera, light])
            .id();
        let viewport = commands
            .spawn((
                ModelViewport,
                Sprite {
                    image: target.clone(),
                    custom_size: Some(Vec2::ONE),
                    ..default()
                },
                Transform::default(),
                ChildOf(entity),
            ))
            .id();
        view.rig = Some(ModelRig {
            layer,
            stage,
            camera,
            light,
            viewport,
            target,
            crop,
            gltf,
            scene: SceneState::Loading,
            animation: None,
            render_until: Instant::now() + SETTLE_TIME,
        });
    }
}

fn mark_stage_spawned(ready: On<WorldInstanceReady>, mut stages: Query<&mut ModelStage>) {
    if let Ok(mut stage) = stages.get_mut(ready.entity) {
        stage.spawned = true;
    }
}

fn release_model_view(
    remove: On<Remove<ModelView>>,
    mut commands: Commands,
    views: Query<&ModelView>,
    mut layers: ResMut<ModelLayers>,
) {
    if let Ok(view) = views.get(remove.entity)
        && let Some(rig) = &view.rig
    {
        commands.entity(rig.stage).try_despawn();
        layers.free.push(rig.layer);
    }
}

fn frame_models(
    mut commands: Commands,
    asset_server: Option<Res<AssetServer>>,
    gltfs: Option<Res<Assets<Gltf>>>,
    mut views: Query<(&BoardImage, &mut ModelView)>,
    stages: Query<&ModelStage>,
    children: Query<&Children>,
    bounds: Query<(&Aabb, &GlobalTransform)>,
) {
    for (object, mut view) in &mut views {
        let Some(rig) = view.rig.as_mut() else {
            continue;
        };
        match rig.scene {
            SceneState::Loading => {
                if let Some(gltf) = gltfs.as_ref().and_then(|gltfs| gltfs.get(&rig.gltf)) {
                    match gltf.default_scene.as_ref().or(gltf.scenes.first()) {
                        Some(scene) => {
                            commands
                                .entity(rig.stage)
                                .insert(WorldAssetRoot(scene.clone()));
                            rig.scene = SceneState::Spawning;
                        }
                        None => {
                            warn!("The model {} has no scenes", object.asset);
                            rig.scene = SceneState::Failed;
                        }
                    }
                } else if asset_server
                    .as_ref()
                    .is_some_and(|server| server.load_state(&rig.gltf).is_failed())
                {
                    warn!("Could not load the model {}", object.asset);
                    rig.scene = SceneState::Failed;
                }
            }
            SceneState::Spawning if stages.get(rig.stage).is_ok_and(|stage| stage.spawned) => {
                // Bevy computes mesh bounds and global transforms after the scene spawns.
                let layers = RenderLayers::layer(rig.layer);
                let mut extent: Option<(Vec3, Vec3)> = None;
                for entity in children.iter_descendants(rig.stage) {
                    if entity == rig.camera || entity == rig.light {
                        continue;
                    }
                    commands.entity(entity).insert(layers.clone());
                    let Ok((aabb, transform)) = bounds.get(entity) else {
                        continue;
                    };
                    let (min, max) = (aabb.min(), aabb.max());
                    for corner in 0..8 {
                        let local = Vec3::new(
                            if corner & 1 == 0 { min.x } else { max.x },
                            if corner & 2 == 0 { min.y } else { max.y },
                            if corner & 4 == 0 { min.z } else { max.z },
                        );
                        let point = transform.transform_point(local);
                        extent = Some(extent.map_or((point, point), |(low, high)| {
                            (low.min(point), high.max(point))
                        }));
                    }
                }
                let (center, radius) = extent
                    .map(|(low, high)| ((low + high) * 0.5, (high - low).length() * 0.5))
                    .filter(|(center, radius)| center.is_finite() && *radius > f32::EPSILON)
                    .unwrap_or((Vec3::ZERO, 1.0));
                rig.scene = SceneState::Ready { center, radius };
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn sync_model_views(
    window: Single<&Window, With<PrimaryWindow>>,
    canvas: Single<(&Transform, &Projection), With<CanvasCamera>>,
    mut actions: MessageReader<ModelAction>,
    mut redraw: MessageWriter<RequestRedraw>,
    compiling: Res<PipelinesCompiling>,
    animations: Res<ModelAnimations>,
    mut board: ResMut<BoardImages>,
    mut textures: ResMut<Assets<Image>>,
    mut views: Query<(&BoardImage, &Transform, &Sprite, &mut ModelView)>,
    mut viewports: Query<
        (&mut Transform, &mut Sprite),
        (
            With<ModelViewport>,
            Without<BoardImage>,
            Without<CanvasCamera>,
        ),
    >,
    mut cameras: Query<
        (
            &mut Camera,
            &mut Transform,
            &mut Projection,
            &mut RenderTarget,
        ),
        (
            Without<BoardImage>,
            Without<ModelViewport>,
            Without<CanvasCamera>,
        ),
    >,
    mut lights: Query<
        &mut Transform,
        (
            With<DirectionalLight>,
            Without<BoardImage>,
            Without<ModelViewport>,
            Without<Projection>,
            Without<CanvasCamera>,
        ),
    >,
) {
    let (canvas_transform, Projection::Orthographic(canvas)) = *canvas else {
        return;
    };
    let scale = canvas.scale;
    let screen_size = window.size() * scale;
    let screen = (window.visible && screen_size.min_element() > 0.0 && screen_size.is_finite())
        .then(|| Rect::from_center_size(canvas_transform.translation.truncate(), screen_size));
    let actions: Vec<_> = actions.read().collect();
    let now = Instant::now();
    let compiling = compiling.0.load(Ordering::Relaxed);
    let mut rendering = false;
    for (object, transform, sprite, mut view) in &mut views {
        let Some(size) = sprite.custom_size else {
            continue;
        };
        let viewport_area = viewport_rect(Rect::from_center_size(Vec2::ZERO, size));
        let viewport = viewport_area.size();
        let view = &mut *view;
        let (center, radius) = match view.rig.as_ref().map(|rig| &rig.scene) {
            Some(SceneState::Ready { center, radius }) => (*center, *radius),
            _ => (Vec3::ZERO, 1.0),
        };
        let aspect = viewport.x / viewport.y;
        let fit = radius * FIT_MARGIN / (half_view_angle(aspect)).sin();
        let mut orbit = view.orbit;
        let mut orbited = false;
        for action in &actions {
            match **action {
                ModelAction::Orbit(id, delta) if id == object.id => {
                    orbit.yaw -= delta.x * ORBIT_SPEED;
                    orbit.pitch += delta.y * ORBIT_SPEED;
                    orbited = true;
                }
                ModelAction::Pan(id, delta) if id == object.id => {
                    // Keep the point under the fingers at the focus depth.
                    let distance = fit * orbit.distance;
                    let per_point =
                        2.0 * distance * (FIELD_OF_VIEW * 0.5).tan() * scale / viewport.y;
                    let rotation = orbit.rotation();
                    let offset = (rotation * Vec3::X * -delta.x + rotation * Vec3::Y * delta.y)
                        * per_point
                        / radius;
                    orbit.focus = (Vec3::from(orbit.focus) + offset).into();
                }
                ModelAction::Zoom(id, magnification) if id == object.id => {
                    orbit.distance /= magnification.max(0.01);
                }
                _ => {}
            }
        }
        let orbit = orbit.normalized();
        if orbit != view.orbit {
            view.orbit = orbit;
            // Gestures have no end event. They are saved with the next edit or on close.
            board
                .bypass_change_detection()
                .update_model_orbit(object.id, orbit, orbited);
        }
        let Some(rig) = view.rig.as_mut() else {
            continue;
        };
        // A still model keeps its last image, so the camera renders only after a change.
        let mut changed = compiling
            || matches!(rig.scene, SceneState::Loading | SceneState::Spawning)
            || rig.animation.is_some() && animations.is_animating(object.id);

        if let Ok((viewport_transform, mut viewport_sprite)) = viewports.get_mut(rig.viewport) {
            let depth = transform.translation.z;
            let step = if depth < 100.0 {
                0.001
            } else {
                depth.next_up() - depth
            };
            let full = full_size(viewport, scale, window.scale_factor());
            let per_unit = full.as_vec2() / viewport;
            if let Some(screen) = screen
                && per_unit.is_finite()
            {
                // The screen in pixels of the whole image, from its top left corner.
                let top_left = transform.translation.truncate()
                    + Vec2::new(viewport_area.min.x, viewport_area.max.y);
                let visible = Rect {
                    min: Vec2::new(screen.min.x - top_left.x, top_left.y - screen.max.y),
                    max: Vec2::new(screen.max.x - top_left.x, top_left.y - screen.min.y),
                };
                let visible = Rect {
                    min: visible.min * per_unit,
                    max: visible.max * per_unit,
                };
                let window_size = (visible.size() * (1.0 + 2.0 * CROP_MARGIN))
                    .ceil()
                    .clamp(Vec2::ONE, Vec2::splat(MAX_TARGET_EDGE))
                    .as_uvec2();
                let previous = (rig.crop.full == full).then_some(rig.crop.rect);
                let crop = ModelCrop {
                    full,
                    rect: crop_rect(full, visible, window_size, previous),
                };
                if crop != rig.crop {
                    let resized = crop.rect.size() != rig.crop.rect.size();
                    rig.crop = crop;
                    if resized {
                        rig.target = textures.add(render_target(crop.rect.size()));
                        viewport_sprite.image = rig.target.clone();
                    }
                    if let Ok((mut camera, _, _, mut target)) = cameras.get_mut(rig.camera) {
                        camera.sub_camera_view = crop.sub_view();
                        if resized {
                            *target = RenderTarget::Image(rig.target.clone().into());
                        }
                    }
                    changed = true;
                }
            }

            // The sprite covers only the rendered part of the viewport.
            let crop = rig.crop;
            let per_unit = crop.full.as_vec2() / viewport;
            let (crop_size, crop_center) = if per_unit.is_finite() {
                let size = crop.rect.size().as_vec2() / per_unit;
                let offset = crop.rect.min.as_vec2() / per_unit + size * 0.5;
                (
                    size,
                    Vec2::new(
                        viewport_area.min.x + offset.x,
                        viewport_area.max.y - offset.y,
                    ),
                )
            } else {
                (viewport, viewport_area.center())
            };
            viewport_transform
                .map_unchanged(|transform| &mut transform.translation)
                .set_if_neq(crop_center.extend(step));
            viewport_sprite
                .reborrow()
                .map_unchanged(|sprite| &mut sprite.custom_size)
                .set_if_neq(Some(crop_size));
        }

        let rotation = orbit.rotation();
        let focus = center + Vec3::from(orbit.focus) * radius;
        let distance = fit * orbit.distance;
        if let Ok(mut light) = lights.get_mut(rig.light) {
            // Light the model from above the camera's left shoulder.
            changed |= light.set_if_neq(Transform::from_rotation(
                rotation * Quat::from_euler(EulerRot::YXZ, -0.5, -0.6, 0.0),
            ));
        }
        if let Ok((camera, mut camera_transform, mut projection, _)) = cameras.get_mut(rig.camera) {
            changed |= camera_transform.set_if_neq(
                Transform::from_translation(focus + rotation * Vec3::Z * distance)
                    .with_rotation(rotation),
            );
            if let Projection::Perspective(perspective) = &mut *projection {
                let near = (distance * 0.01).max(radius * 1e-4);
                let far = distance + radius * (Vec3::from(orbit.focus).length() + 2.0) * 2.0;
                if perspective.near != near || perspective.far != far {
                    perspective.near = near;
                    perspective.far = far;
                    changed = true;
                }
            }
            let active = keep_rendering(&mut rig.render_until, now, changed);
            camera
                .map_unchanged(|camera| &mut camera.is_active)
                .set_if_neq(active);
            rendering |= active;
        }
    }
    if rendering {
        // Settling frames, asset loading and pipeline compilation do not wake the reactive
        // event loop on their own.
        redraw.write(RequestRedraw);
    }
}

/// Half of the narrower field of view, which has to contain the model.
fn half_view_angle(aspect: f32) -> f32 {
    let vertical = FIELD_OF_VIEW * 0.5;
    if aspect.is_finite() && aspect < 1.0 {
        (vertical.tan() * aspect).atan()
    } else {
        vertical
    }
}

/// The resolution of a viewport's whole image at screen density, quantized to half octaves of
/// zoom so that pinching the board does not reallocate the texture every frame.
fn full_size(viewport: Vec2, scale: f32, scale_factor: f32) -> UVec2 {
    let density = (scale_factor / scale).max(f32::MIN_POSITIVE);
    let density = ((density.log2() * 2.0).ceil() * 0.5).exp2();
    let mut size = viewport * density;
    let longest = size.max_element();
    if longest > MAX_FULL_EDGE {
        size *= MAX_FULL_EDGE / longest;
    }
    if !size.is_finite() {
        return UVec2::ONE;
    }
    size.round().max(Vec2::ONE).as_uvec2()
}

/// The part of the whole image to render: all of it while it fits in `window`, otherwise a
/// `window`-sized part around the `visible` one. The previous part stays while it still covers
/// the visible one, so panning renders the model again only now and then.
fn crop_rect(full: UVec2, visible: Rect, window: UVec2, previous: Option<URect>) -> URect {
    let (x0, x1) = crop_axis(
        full.x,
        (visible.min.x, visible.max.x),
        window.x,
        previous.map(|rect| (rect.min.x, rect.max.x)),
    );
    let (y0, y1) = crop_axis(
        full.y,
        (visible.min.y, visible.max.y),
        window.y,
        previous.map(|rect| (rect.min.y, rect.max.y)),
    );
    URect::new(x0, y0, x1, y1)
}

fn crop_axis(
    full: u32,
    visible: (f32, f32),
    window: u32,
    previous: Option<(u32, u32)>,
) -> (u32, u32) {
    if full <= window {
        return (0, full);
    }
    let low = visible.0.clamp(0.0, full as f32);
    let high = visible.1.clamp(low, full as f32);
    if let Some((start, end)) = previous
        && end - start == window
        && start as f32 <= low
        && high <= end as f32
    {
        return (start, end);
    }
    let start = ((low + high - window as f32) * 0.5)
        .round()
        .clamp(0.0, (full - window) as f32) as u32;
    (start, start + window)
}

#[cfg(test)]
mod tests {
    use std::{fs, thread, time::Duration};

    use bevy::{
        input::{
            ButtonState,
            gestures::PinchGesture,
            mouse::{MouseButtonInput, MouseScrollUnit, MouseWheel},
            touch::TouchPhase,
        },
        window::{CursorMoved, WindowEvent},
    };

    use super::*;
    use crate::canvas::{
        GESTURE_LATCH,
        board_images::{BoardImagesPlugin, ImageGeometry, ImageSnapshot},
        image_editing::{ImageEditingPlugin, ImageSelection},
        images::PreparedImage,
        navigate_canvas,
    };

    fn pointer(app: &mut App, window: Entity, x: f32, y: f32) {
        app.world_mut()
            .write_message(WindowEvent::CursorMoved(CursorMoved {
                window,
                position: Vec2::new(x, y),
                delta: None,
            }));
    }

    fn button(app: &mut App, window: Entity, state: ButtonState) {
        app.world_mut()
            .write_message(WindowEvent::MouseButtonInput(MouseButtonInput {
                window,
                button: MouseButton::Left,
                state,
            }));
    }

    fn drag(app: &mut App, window: Entity, from: Vec2, to: Vec2) {
        pointer(app, window, from.x, from.y);
        button(app, window, ButtonState::Pressed);
        pointer(app, window, to.x, to.y);
        app.update();
        button(app, window, ButtonState::Released);
        app.update();
    }

    fn pinch(app: &mut App, window: Entity, cursor: Vec2, delta: f32) {
        let world = app.world_mut();
        world
            .get_mut::<Window>(window)
            .unwrap()
            .set_cursor_position(Some(cursor));
        world.write_message(WindowEvent::PinchGesture(PinchGesture(delta)));
        app.update();
    }

    fn canvas_scale(app: &mut App) -> f32 {
        let world = app.world_mut();
        let projection = world
            .query_filtered::<&Projection, With<CanvasCamera>>()
            .single(world)
            .unwrap();
        let Projection::Orthographic(projection) = projection else {
            panic!("expected an orthographic camera");
        };
        projection.scale
    }

    #[test]
    fn orbits_inside_the_viewport_moves_by_the_frame_and_takes_gestures_when_selected() {
        let path = std::env::temp_dir().join(format!("board-model-{}.glb", Uuid::new_v4()));
        fs::write(&path, b"glTF\x02\0\0\0").unwrap();
        let asset = PreparedImage::model(&path, "glb").unwrap().into_asset();
        fs::remove_file(path).unwrap();

        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<WindowEvent>()
            .add_message::<RequestRedraw>()
            .add_plugins((BoardImagesPlugin, ImageEditingPlugin, ModelPlugin))
            .add_systems(Update, navigate_canvas);
        let window = app
            .world_mut()
            .spawn((
                PrimaryWindow,
                Window {
                    focused: true,
                    resolution: (800, 600).into(),
                    ..default()
                },
            ))
            .id();
        app.world_mut().spawn((
            CanvasCamera,
            Transform::IDENTITY,
            Projection::Orthographic(OrthographicProjection::default_2d()),
        ));
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: super::super::board_images::ImageContent::Media(asset),
                playback: Default::default(),
                orbit: Default::default(),
                code_hidden: false,
                geometry: ImageGeometry {
                    translation: Vec3::ZERO,
                    size: Vec2::new(400.0, 300.0),
                },
            });
        app.update();
        let world = app.world_mut();
        let (object, sprite) = world
            .query_filtered::<(&BoardImage, &Sprite), With<ModelView>>()
            .single(world)
            .unwrap();
        assert_eq!(object.id, id);
        assert_eq!(sprite.color, MODEL_FRAME);
        let default = ModelOrbit::default();

        // An unselected model lets gestures over it navigate the board.
        pinch(&mut app, window, Vec2::new(400.0, 300.0), 1.0);
        assert_eq!(canvas_scale(&mut app), 0.5);
        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.get(id).unwrap().orbit, default);
        let world = app.world_mut();
        let mut projection = world
            .query_filtered::<&mut Projection, With<CanvasCamera>>()
            .single_mut(world)
            .unwrap();
        *projection = Projection::Orthographic(OrthographicProjection::default_2d());
        thread::sleep(GESTURE_LATCH + Duration::from_millis(50));

        pointer(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        pointer(&mut app, window, 420.0, 290.0);
        app.update();
        assert!(app.world().resource::<ImageSelection>().is_dragging());
        let orbit = app.world().resource::<BoardImages>().get(id).unwrap().orbit;
        assert_eq!(orbit.yaw, default.yaw - 20.0 * ORBIT_SPEED);
        assert_eq!(orbit.pitch, default.pitch - 10.0 * ORBIT_SPEED);
        button(&mut app, window, ButtonState::Released);
        app.update();
        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.get(id).unwrap().geometry.translation, Vec3::ZERO);

        // The header starts 150 points above the center and is 18.75 points tall.
        drag(
            &mut app,
            window,
            Vec2::new(400.0, 155.0),
            Vec2::new(450.0, 155.0),
        );
        let board = app.world().resource::<BoardImages>();
        let moved = board.get(id).unwrap();
        assert_eq!(moved.geometry.translation, Vec3::new(50.0, 0.0, 0.0));
        assert_eq!(moved.orbit, orbit);

        pinch(&mut app, window, Vec2::new(450.0, 300.0), 1.0);
        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.get(id).unwrap().orbit.distance, 0.5);
        assert_eq!(canvas_scale(&mut app), 1.0);
        app.world_mut()
            .write_message(WindowEvent::MouseWheel(MouseWheel {
                unit: MouseScrollUnit::Pixel,
                x: 10.0,
                y: 0.0,
                window,
                phase: TouchPhase::Moved,
            }));
        app.update();
        let panned = app.world().resource::<BoardImages>().get(id).unwrap().orbit;
        assert_ne!(panned.focus, [0.0; 3]);

        // A right drag stays with the selected model even after leaving its viewport.
        pointer(&mut app, window, 450.0, 300.0);
        let right = |state| {
            WindowEvent::MouseButtonInput(MouseButtonInput {
                window,
                button: MouseButton::Right,
                state,
            })
        };
        app.world_mut().write_message(right(ButtonState::Pressed));
        pointer(&mut app, window, 680.0, 300.0);
        app.update();
        pointer(&mut app, window, 710.0, 300.0);
        app.world_mut().write_message(right(ButtonState::Released));
        app.update();
        let world = app.world_mut();
        let camera = world
            .query_filtered::<&Transform, With<CanvasCamera>>()
            .single(world)
            .unwrap();
        assert_eq!(camera.translation, Vec3::ZERO);
        let dragged = world.resource::<BoardImages>().get(id).unwrap().orbit;
        assert_ne!(dragged.focus, panned.focus);

        // A gesture that starts outside the model zooms the board.
        thread::sleep(GESTURE_LATCH + Duration::from_millis(50));
        pinch(&mut app, window, Vec2::new(750.0, 50.0), 1.0);
        assert_eq!(canvas_scale(&mut app), 0.5);
        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.get(id).unwrap().orbit, dragged);
    }

    #[test]
    fn viewport_leaves_only_the_header_on_top() {
        let body = Rect::from_center_size(Vec2::ZERO, Vec2::new(800.0, 640.0));
        assert_eq!(viewport_rect(body), Rect::new(-400.0, -320.0, 400.0, 280.0));
    }

    #[test]
    fn whole_image_follows_screen_density_in_half_octaves() {
        let viewport = Vec2::new(400.0, 200.0);
        assert_eq!(full_size(viewport, 1.0, 2.0), UVec2::new(800, 400));
        assert_eq!(
            full_size(viewport, 0.9, 2.0),
            full_size(viewport, 0.75, 2.0)
        );
        assert_eq!(full_size(viewport, 0.01, 1.0), UVec2::new(51200, 25600));
        assert_eq!(full_size(viewport, 1000.0, 1.0), UVec2::ONE);
    }

    #[test]
    fn renders_the_whole_image_while_it_fits_and_the_visible_part_once_zoomed_in() {
        let full = UVec2::new(800, 400);
        let visible = Rect::new(-100.0, -50.0, 900.0, 450.0);
        let whole = URect::new(0, 0, 800, 400);
        assert_eq!(crop_rect(full, visible, UVec2::new(1200, 600), None), whole);

        let full = UVec2::new(10_000, 5_000);
        let visible = Rect::new(4_000.0, 2_000.0, 5_000.0, 2_500.0);
        let window = UVec2::new(1_250, 625);
        let crop = crop_rect(full, visible, window, None);
        assert_eq!(crop, URect::new(3_875, 1_938, 5_125, 2_563));

        // A small pan stays inside the rendered part.
        let panned = Rect::new(4_100.0, 2_050.0, 5_100.0, 2_550.0);
        assert_eq!(crop_rect(full, panned, window, Some(crop)), crop);
        // A longer one moves it.
        let panned = Rect::new(4_500.0, 2_050.0, 5_500.0, 2_550.0);
        assert_eq!(
            crop_rect(full, panned, window, Some(crop)),
            URect::new(4_375, 1_938, 5_625, 2_563)
        );
        // The rendered part stays inside the image at its edges.
        let corner = Rect::new(-500.0, 4_800.0, 500.0, 5_300.0);
        assert_eq!(
            crop_rect(full, corner, window, None),
            URect::new(0, 4_375, 1_250, 5_000)
        );
    }

    #[test]
    fn camera_renders_for_a_while_after_a_change_and_then_keeps_its_image() {
        let start = Instant::now();
        let mut render_until = start;
        assert!(!keep_rendering(&mut render_until, start, false));
        assert!(keep_rendering(&mut render_until, start, true));
        let settling = start + SETTLE_TIME / 2;
        assert!(keep_rendering(&mut render_until, settling, false));
        assert!(!keep_rendering(
            &mut render_until,
            start + SETTLE_TIME,
            false
        ));
        // Each change, such as another step of an orbit, extends the rendering.
        assert!(keep_rendering(&mut render_until, settling, true));
        assert!(keep_rendering(
            &mut render_until,
            start + SETTLE_TIME,
            false
        ));
        assert!(!keep_rendering(
            &mut render_until,
            settling + SETTLE_TIME,
            false
        ));
    }

    #[test]
    fn restores_valid_orbits_from_saved_values() {
        let orbit = ModelOrbit {
            yaw: f32::NAN,
            pitch: 4.0,
            distance: 0.0,
            focus: [f32::INFINITY, 0.0, 0.0],
        }
        .normalized();
        assert_eq!(orbit.yaw, ModelOrbit::default().yaw);
        assert_eq!(orbit.pitch, MAX_PITCH);
        assert_eq!(orbit.distance, MIN_DISTANCE);
        assert_eq!(orbit.focus, [0.0; 3]);
    }
}
