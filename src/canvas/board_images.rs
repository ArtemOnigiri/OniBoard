mod preview;

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Instant,
};

use bevy::{asset::AssetTrackingSystems, prelude::*, window::PrimaryWindow};
use uuid::Uuid;

pub(super) use preview::PreviewLoader;

use super::{
    CanvasCamera,
    drawing::{Stroke, StrokeItem},
    image_editing::{EditImages, ImageSelection},
    images::{
        BoardImage, GifAnimation, IMAGE_CACHE_KEEP_ALIVE, ImageThumbnail, PendingImage,
        PlaceImages, PreviewPixels,
    },
    model::{ModelAnimations, ModelFile, ModelOrbit, ModelView, is_model, list_bounds},
    navigate_canvas,
    quad_tree::{Bounds, QuadTree},
    shader::{ShaderHistory, ShaderItem},
    text::{TextBlock, TextItem},
    video::{VideoClip, VideoPlayback, VideoPlayer, control_reach, controls_bounds, is_video},
    youtube::YouTubeVideo,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct ImageGeometry {
    pub translation: Vec3,
    pub size: Vec2,
}

impl ImageGeometry {
    pub(super) fn rect(self) -> Rect {
        Rect::from_center_size(self.translation.truncate(), self.size)
    }

    pub(super) fn bounds(self) -> Bounds {
        Bounds::centered(self.translation.truncate(), self.size)
    }

    pub(super) fn is_valid(self) -> bool {
        self.translation.is_finite() && self.size.is_finite() && self.size.min_element() > 0.0
    }
}

pub(super) struct ImageAsset {
    pub path: String,
    pub pending: Option<PendingImage>,
}

#[derive(Clone)]
pub(super) struct ImageSnapshot {
    pub id: Uuid,
    pub content: ImageContent,
    pub geometry: ImageGeometry,
    pub playback: VideoPlayback,
    pub orbit: ModelOrbit,
    /// A shader whose code panel is hidden keeps only the preview half of its full width.
    pub code_hidden: bool,
}

#[derive(Clone)]
pub(super) enum ImageContent {
    Media(Arc<ImageAsset>),
    Shader(Arc<str>),
    Drawing(Arc<Stroke>),
    Text(Arc<TextBlock>),
    /// A YouTube video, shown as its preview image.
    YouTube(Arc<YouTubeVideo>),
}

impl ImageSnapshot {
    pub(super) fn media(&self) -> Option<&Arc<ImageAsset>> {
        match &self.content {
            ImageContent::Media(asset) => Some(asset),
            ImageContent::YouTube(video) => Some(&video.asset),
            ImageContent::Shader(_) | ImageContent::Drawing(_) | ImageContent::Text(_) => None,
        }
    }

    pub(super) fn youtube(&self) -> Option<&Arc<YouTubeVideo>> {
        match &self.content {
            ImageContent::YouTube(video) => Some(video),
            _ => None,
        }
    }

    pub(super) fn text(&self) -> Option<&Arc<TextBlock>> {
        match &self.content {
            ImageContent::Text(block) => Some(block),
            _ => None,
        }
    }

    pub(super) fn shader(&self) -> Option<&Arc<str>> {
        match &self.content {
            ImageContent::Shader(source) => Some(source),
            _ => None,
        }
    }

    pub(super) fn is_video(&self) -> bool {
        self.media().is_some_and(|asset| is_video(&asset.path))
    }

    /// A video that plays like a GIF has neither controls nor sound.
    pub(super) fn has_video_controls(&self) -> bool {
        self.is_video() && !self.playback.looping
    }

    pub(super) fn compare_depth(&self, other: &Self) -> Ordering {
        self.geometry
            .translation
            .z
            .total_cmp(&other.geometry.translation.z)
            .then(self.id.cmp(&other.id))
    }
}

#[derive(Default, Resource)]
pub(super) struct BoardImages {
    images: HashMap<Uuid, ImageSnapshot>,
    index: QuadTree,
    revision: u64,
    state_revision: u64,
    video_count: usize,
    models: HashSet<Uuid>,
    shader_histories: HashMap<Uuid, ShaderHistory>,
}

impl BoardImages {
    pub(super) fn revision(&self) -> u64 {
        self.revision
    }

    pub(super) fn save_revision(&self) -> (u64, u64) {
        (self.revision, self.state_revision)
    }

    pub(super) fn update_video_playback(
        &mut self,
        id: Uuid,
        playback: VideoPlayback,
        checkpoint: bool,
    ) {
        if let Some(item) = self.images.get_mut(&id) {
            // Keep the latest frame for closing and viewport changes without requesting a save per frame.
            item.playback = playback;
            self.state_revision += u64::from(checkpoint);
        }
    }

    pub(super) fn update_model_orbit(&mut self, id: Uuid, orbit: ModelOrbit, checkpoint: bool) {
        if let Some(item) = self.images.get_mut(&id) {
            item.orbit = orbit;
            self.state_revision += u64::from(checkpoint);
        }
    }

    pub(super) fn get(&self, id: Uuid) -> Option<&ImageSnapshot> {
        self.images.get(&id)
    }

    pub(super) fn set_shader_source(&mut self, id: Uuid, source: Arc<str>) {
        if let Some(item) = self.images.get_mut(&id)
            && let ImageContent::Shader(current) = &mut item.content
            && *current != source
        {
            *current = source;
            self.state_revision += 1;
        }
    }

    pub(super) fn shader_history(&mut self, id: Uuid) -> &mut ShaderHistory {
        self.shader_histories.entry(id).or_default()
    }

    /// Hides or shows a shader's code panel. Hiding drops the left half of the item, showing
    /// adds it back, so the preview keeps its size and place. Returns the geometry before and after.
    pub(super) fn toggle_shader_code(
        &mut self,
        id: Uuid,
    ) -> Option<(ImageGeometry, ImageGeometry)> {
        let item = self.images.get(&id)?;
        item.shader()?;
        let before = item.geometry;
        let width = before.size.x;
        let after = if item.code_hidden {
            ImageGeometry {
                translation: before.translation - Vec3::X * width * 0.5,
                size: Vec2::new(width * 2.0, before.size.y),
            }
        } else {
            ImageGeometry {
                translation: before.translation + Vec3::X * width * 0.25,
                size: Vec2::new(width * 0.5, before.size.y),
            }
        };
        if !after.is_valid() {
            return None;
        }
        self.set_shader_code(id, after);
        Some((before, after))
    }

    /// Flips a shader's code panel and moves the item to `geometry`, see [`Self::toggle_shader_code`].
    pub(super) fn set_shader_code(&mut self, id: Uuid, geometry: ImageGeometry) {
        let Some(item) = self.images.get_mut(&id) else {
            return;
        };
        item.code_hidden = !item.code_hidden;
        self.state_revision += 1;
        self.set_geometry(id, geometry);
    }

    pub(super) fn at(&self, point: Vec2) -> Option<&ImageSnapshot> {
        self.at_within(point, 0.0)
    }

    /// The top item under `point`. Strokes count only where their ink comes within `slop`.
    pub(super) fn at_within(&self, point: Vec2, slop: f32) -> Option<&ImageSnapshot> {
        self.query(Bounds::centered(point, Vec2::splat(slop * 2.0)))
            .into_iter()
            .filter(|item| match &item.content {
                ImageContent::Drawing(stroke) => stroke.hits(item.geometry, point, slop),
                _ => slop == 0.0 || item.geometry.rect().contains(point),
            })
            .max_by(|left, right| left.compare_depth(right))
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &ImageSnapshot> {
        self.images.values()
    }

    pub(super) fn has_videos(&self) -> bool {
        self.video_count > 0
    }

    pub(super) fn has_models(&self) -> bool {
        !self.models.is_empty()
    }

    pub(super) fn models(&self) -> impl Iterator<Item = &ImageSnapshot> {
        self.models.iter().map(|id| &self.images[id])
    }

    pub(super) fn insert(&mut self, image: ImageSnapshot) {
        if !image.geometry.is_valid() {
            return;
        }
        let id = image.id;
        let bounds = image.geometry.bounds();
        let model = image.media().is_some_and(|asset| is_model(&asset.path));
        self.video_count += usize::from(image.is_video());
        if let Some(previous) = self.images.insert(id, image) {
            self.index.remove(id, previous.geometry.bounds());
            self.video_count -= usize::from(previous.is_video());
            self.shader_histories.remove(&id);
        }
        if model {
            self.models.insert(id);
        } else {
            self.models.remove(&id);
        }
        self.index.insert(id, bounds);
        self.revision += 1;
    }

    pub(super) fn remove(&mut self, id: Uuid) -> Option<ImageSnapshot> {
        let image = self.images.remove(&id)?;
        self.index.remove(id, image.geometry.bounds());
        self.video_count -= usize::from(image.is_video());
        self.models.remove(&id);
        self.shader_histories.remove(&id);
        self.revision += 1;
        Some(image)
    }

    pub(super) fn set_geometry(&mut self, id: Uuid, geometry: ImageGeometry) {
        let Some(image) = self.images.get_mut(&id) else {
            return;
        };
        if geometry == image.geometry || !geometry.is_valid() {
            return;
        }
        let old_bounds = image.geometry.bounds();
        let new_bounds = geometry.bounds();
        if old_bounds != new_bounds {
            self.index.remove(id, old_bounds);
            self.index.insert(id, new_bounds);
        }
        image.geometry = geometry;
        self.revision += 1;
    }

    pub(super) fn query(&self, area: Bounds) -> Vec<&ImageSnapshot> {
        let mut found = Vec::new();
        self.index.query(area, |id| found.push(&self.images[&id]));
        found
    }
}

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct SyncVisibleImages;

#[derive(Resource, Default)]
pub(super) struct ImageLayers(f32);

impl ImageLayers {
    pub(super) fn next(&mut self) -> f32 {
        let layer = self.0;
        self.0 = if layer < 100.0 {
            layer + 0.01
        } else {
            // Keep room for video controls between items, and for selection overlays above them.
            layer.next_up().next_up().next_up().next_up().min(150.0)
        };
        layer
    }
}

pub(super) struct BoardImagesPlugin;

impl Plugin for BoardImagesPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<BoardImages>()
            .init_resource::<ImageLayers>()
            .init_resource::<BoardView>()
            .add_systems(
                PreUpdate,
                Instant::now
                    .pipe(expire_previews)
                    .before(AssetTrackingSystems),
            )
            .add_systems(
                Update,
                (
                    sync_visible_images,
                    apply_previews,
                    Instant::now.pipe(animate_previews),
                )
                    .chain()
                    .in_set(SyncVisibleImages)
                    .after(navigate_canvas)
                    .after(EditImages)
                    .after(PlaceImages),
            );
    }
}

#[derive(Default, Resource)]
struct BoardView {
    viewport: Option<Bounds>,
    /// The zoom, the open volume popup and the animation lists that place controls below items.
    control_view: Option<(f32, Option<Uuid>, u64)>,
    revision: u64,
    previews: HashMap<String, CachedPreview>,
    next_expiry: Option<Instant>,
    next_wake: Option<Instant>,
}

struct CachedPreview {
    state: PreviewState,
    expires_at: Option<Instant>,
}

enum PreviewState {
    Waiting,
    Ready(PreviewTexture),
    Failed,
}

struct PreviewTexture {
    handle: Handle<Image>,
    thumbnail_size: Option<UVec2>,
    gif: Option<PlayingGif>,
    video: Option<Arc<VideoClip>>,
    model: Option<Arc<ModelFile>>,
}

struct PlayingGif {
    animation: Arc<GifAnimation>,
    start: Instant,
    frame: usize,
}

impl PreviewTexture {
    fn new(pixels: PreviewPixels, textures: &mut Assets<Image>) -> Self {
        match pixels {
            PreviewPixels::Static(image, is_thumbnail) => Self {
                thumbnail_size: is_thumbnail.then(|| image.size()),
                handle: textures.add(image),
                gif: None,
                video: None,
                model: None,
            },
            PreviewPixels::Gif(animation) => Self {
                thumbnail_size: None,
                handle: textures.add(animation.first_image()),
                gif: Some(PlayingGif {
                    animation,
                    start: Instant::now(),
                    frame: 0,
                }),
                video: None,
                model: None,
            },
            PreviewPixels::Video(preview) => Self {
                handle: textures.add((*preview.poster).clone()),
                thumbnail_size: None,
                gif: None,
                video: Some(preview.clip),
                model: None,
            },
            // The model's sprite is the frame around the viewport that renders the model.
            PreviewPixels::Model(file) => Self {
                handle: Handle::default(),
                thumbnail_size: None,
                gif: None,
                video: None,
                model: Some(file),
            },
        }
    }

    fn attach(&self, entity: &mut EntityCommands) {
        if let Some(clip) = &self.video {
            entity.insert(VideoPlayer::new(Arc::clone(clip)));
        }
        if let Some(file) = &self.model {
            entity.insert(ModelView::new(Arc::clone(file)));
        }
    }

    fn show(&self, image: &mut BoardImage, sprite: &mut Sprite, visibility: &mut Visibility) {
        image.thumbnail = self.thumbnail_size.map(|size| ImageThumbnail {
            handle: self.handle.clone(),
            size,
        });
        sprite.image = self.handle.clone();
        *visibility = Visibility::Inherited;
    }
}

impl BoardView {
    fn update_expiry(&mut self) {
        self.next_expiry = self
            .previews
            .values()
            .filter_map(|entry| entry.expires_at)
            .min();
    }
}

fn expire_previews(In(now): In<Instant>, mut view: ResMut<BoardView>) {
    if view.next_expiry.is_some_and(|deadline| deadline <= now) {
        // Drop the last handles before Bevy tracks unused assets and frees GPU textures.
        view.previews
            .retain(|_, entry| entry.expires_at.is_none_or(|deadline| deadline > now));
        view.update_expiry();
    }
}

fn sync_visible_images(
    mut commands: Commands,
    board: Res<BoardImages>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    window: Single<&Window, With<PrimaryWindow>>,
    (mut view, mut textures): (ResMut<BoardView>, ResMut<Assets<Image>>),
    mut sprites: Query<(Entity, &BoardImage, &mut Transform, &mut Sprite), Without<CanvasCamera>>,
    shaders: Query<(Entity, &ShaderItem)>,
    strokes: Query<(Entity, &StrokeItem)>,
    texts: Query<(Entity, &TextItem)>,
    loader: Option<Res<PreviewLoader>>,
    selection: Option<Res<ImageSelection>>,
    animations: Option<Res<ModelAnimations>>,
) {
    let (camera, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let size = window.size() * projection.scale;
    let viewport = (window.visible && size.min_element() > 0.0 && size.is_finite())
        .then(|| Bounds::centered(camera.translation.truncate(), size));
    let open_volume = selection.and_then(|selection| selection.volume_popup());
    let animations = animations
        .as_deref()
        .filter(|animations| board.has_models() && !animations.is_empty());
    let control_view = viewport
        .filter(|_| board.has_videos() || animations.is_some())
        .map(|_| {
            (
                projection.scale,
                open_volume,
                animations.map_or(0, ModelAnimations::revision),
            )
        });
    let board_changed = view.revision != board.revision();
    if !board_changed && view.viewport == viewport && view.control_view == control_view {
        return;
    }

    let visible = viewport.map_or_else(Vec::new, |area| {
        let scale = projection.scale;
        let video_reach = if board.has_videos() {
            control_reach(scale, open_volume.is_some())
        } else {
            0.0
        };
        let below = if open_volume.is_some() {
            video_reach
        } else {
            0.0
        };
        let bottom = camera.translation.y - size.y * 0.5;
        let mut visible = board.query(area.extend_y(below, video_reach));
        visible.retain(|image| {
            area.overlaps(image.geometry.bounds())
                || image.has_video_controls()
                    && area.overlaps(controls_bounds(
                        image.geometry.rect(),
                        scale,
                        bottom,
                        open_volume == Some(image.id),
                    ))
        });
        // Lists beside models grow with them, so models are few enough to check one by one.
        if let Some(animations) = animations {
            visible.extend(board.models().filter(|model| {
                !area.overlaps(model.geometry.bounds())
                    && model.media().is_some_and(|asset| {
                        list_bounds(animations, &asset.path, model.geometry.rect())
                            .is_some_and(|list| area.overlaps(list))
                    })
            }));
        }
        visible
    });
    let mut entering: HashSet<_> = visible.iter().map(|image| image.id).collect();
    let items = shaders
        .iter()
        .map(|(entity, shader)| (entity, shader.id))
        .chain(strokes.iter().map(|(entity, stroke)| (entity, stroke.id)))
        .chain(texts.iter().map(|(entity, text)| (entity, text.id)));
    for (entity, id) in items {
        if !entering.remove(&id) {
            commands.entity(entity).despawn();
        }
    }
    for (entity, image, transform, sprite) in &mut sprites {
        if !entering.remove(&image.id) {
            commands.entity(entity).despawn();
        } else if board_changed {
            let ImageGeometry { translation, size } = board.images[&image.id].geometry;
            transform
                .map_unchanged(|transform| &mut transform.translation)
                .set_if_neq(translation);
            sprite
                .map_unchanged(|sprite| &mut sprite.custom_size)
                .set_if_neq(Some(size));
        }
    }
    let now = Instant::now();
    let mut visible_assets = HashSet::new();
    let mut queued = VecDeque::new();
    for image in &visible {
        let Some(asset) = image.media() else { continue };
        if !visible_assets.insert(asset.path.as_str()) {
            continue;
        }
        let entry = view.previews.entry(asset.path.clone()).or_insert_with(|| {
            let prepared = asset
                .pending
                .as_ref()
                .and_then(|pending| pending.try_lock().ok()?.as_mut()?.take_prepared_preview());
            CachedPreview {
                state: prepared.map_or(PreviewState::Waiting, |prepared| {
                    PreviewState::Ready(PreviewTexture::new(prepared, &mut textures))
                }),
                expires_at: None,
            }
        });
        entry.expires_at = None;
        if matches!(entry.state, PreviewState::Waiting) {
            queued.push_back(Arc::clone(asset));
        }
    }
    view.previews.retain(|path, entry| {
        if visible_assets.contains(path.as_str()) {
            true
        } else if matches!(entry.state, PreviewState::Ready(_)) {
            entry.expires_at.get_or_insert(now + IMAGE_CACHE_KEEP_ALIVE);
            true
        } else {
            false
        }
    });
    if let Some(loader) = loader.as_deref() {
        loader.set_visible(queued);
    }
    view.update_expiry();

    let mut entering: Vec<_> = visible
        .into_iter()
        .filter(|image| entering.contains(&image.id))
        .collect();
    entering.sort_unstable_by(|left, right| left.compare_depth(right));
    for image in entering {
        let asset = match &image.content {
            ImageContent::Media(asset) => asset,
            ImageContent::YouTube(video) => &video.asset,
            ImageContent::Shader(_) => {
                commands.spawn(ShaderItem { id: image.id });
                continue;
            }
            ImageContent::Drawing(_) => {
                commands.spawn(StrokeItem { id: image.id });
                continue;
            }
            ImageContent::Text(_) => {
                commands.spawn(TextItem { id: image.id });
                continue;
            }
        };
        let ImageGeometry { translation, size } = image.geometry;
        let mut object = BoardImage {
            id: image.id,
            asset: asset.path.clone(),
            pending: asset.pending.clone(),
            thumbnail: None,
        };
        let mut sprite = Sprite {
            custom_size: Some(size),
            ..default()
        };
        let mut visibility = Visibility::Hidden;
        let preview = match &view.previews[&asset.path].state {
            PreviewState::Ready(preview) => Some(preview),
            _ => None,
        };
        if let Some(preview) = preview {
            preview.show(&mut object, &mut sprite, &mut visibility);
        }
        let mut entity = commands.spawn((
            object,
            Transform::from_translation(translation),
            sprite,
            visibility,
        ));
        if let Some(preview) = preview {
            preview.attach(&mut entity);
        }
    }
    view.viewport = viewport;
    view.control_view = control_view;
    view.revision = board.revision();
}

fn apply_previews(
    mut commands: Commands,
    loader: Option<Res<PreviewLoader>>,
    mut view: ResMut<BoardView>,
    mut textures: ResMut<Assets<Image>>,
    mut sprites: Query<(Entity, &mut BoardImage, &mut Sprite, &mut Visibility)>,
) {
    let Some(loader) = loader else { return };
    let mut loaded = HashSet::new();
    for (path, result) in loader.take_completed() {
        let Some(entry) = view.previews.get_mut(&path) else {
            continue;
        };
        if !matches!(entry.state, PreviewState::Waiting) {
            continue;
        }
        entry.state = match result {
            Ok(pixels) => {
                loaded.insert(path);
                PreviewState::Ready(PreviewTexture::new(pixels, &mut textures))
            }
            Err(error) => {
                warn!("Could not load image preview {path}: {error}");
                PreviewState::Failed
            }
        };
    }
    if !loaded.is_empty() {
        for (entity, mut image, mut sprite, mut visibility) in &mut sprites {
            if loaded.contains(&image.asset)
                && let PreviewState::Ready(preview) = &view.previews[&image.asset].state
            {
                preview.show(&mut image, &mut sprite, &mut visibility);
                preview.attach(&mut commands.entity(entity));
            }
        }
    }
}

fn animate_previews(
    In(now): In<Instant>,
    mut view: ResMut<BoardView>,
    mut textures: ResMut<Assets<Image>>,
    loader: Option<Res<PreviewLoader>>,
) {
    let next_frame = view
        .previews
        .values_mut()
        .filter_map(|entry| {
            if entry.expires_at.is_some() {
                return None;
            }
            let PreviewState::Ready(texture) = &mut entry.state else {
                return None;
            };
            let gif = texture.gif.as_mut()?;
            let (frame, deadline) = gif.animation.frame_at(gif.start, now);
            if gif.frame != frame
                && let Some(mut image) = textures.get_mut(&texture.handle)
                && let Some(pixels) = image.data.as_mut()
            {
                pixels.copy_from_slice(gif.animation.pixels(frame));
                gif.frame = frame;
            }
            deadline
        })
        .min();
    let next_wake = view.next_expiry.into_iter().chain(next_frame).min();
    if view.next_wake != next_wake {
        view.next_wake = next_wake;
        if let Some(loader) = loader {
            loader.wake_at(next_wake);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bevy::asset::AssetPlugin;

    use super::*;
    use crate::canvas::images::{ImagePixels, test_gif};
    use std::sync::Mutex;

    #[test]
    fn advances_and_loops_visible_gifs_using_their_frame_delays() {
        let animation = Arc::new(GifAnimation::decode(&test_gif(), 1024).unwrap());
        let mut world = World::new();
        world.init_resource::<Assets<Image>>();
        let texture = PreviewTexture::new(
            PreviewPixels::Gif(animation),
            &mut world.resource_mut::<Assets<Image>>(),
        );
        let handle = texture.handle.clone();
        let start = texture.gif.as_ref().unwrap().start;
        let mut view = BoardView::default();
        view.previews.insert(
            "animation".into(),
            CachedPreview {
                state: PreviewState::Ready(texture),
                expires_at: None,
            },
        );
        world.insert_resource(view);

        for (elapsed, pixel, next_frame) in [
            (39, [255, 0, 0, 255], 40),
            (40, [0, 255, 0, 255], 150),
            (149, [0, 255, 0, 255], 150),
            (150, [255, 0, 0, 255], 190),
        ] {
            world
                .run_system_cached_with(animate_previews, start + Duration::from_millis(elapsed))
                .unwrap();
            let textures = world.resource::<Assets<Image>>();
            assert_eq!(
                &textures.get(&handle).unwrap().data.as_ref().unwrap()[..4],
                &pixel
            );
            assert_eq!(
                world.resource::<BoardView>().next_wake,
                Some(start + Duration::from_millis(next_frame))
            );
        }
    }

    #[test]
    fn only_intersecting_images_have_sprites_and_entering_respects_current_geometry() {
        let mut app = App::new();
        app.add_plugins(AssetPlugin::default())
            .init_asset::<Image>()
            .add_plugins(BoardImagesPlugin);
        app.world_mut().spawn((
            PrimaryWindow,
            Window {
                resolution: (800, 600).into(),
                ..default()
            },
        ));
        let camera = app
            .world_mut()
            .spawn((
                CanvasCamera,
                Transform::default(),
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        let mut make_image = |x, size| {
            let id = Uuid::new_v4();
            let geometry = ImageGeometry {
                translation: Vec3::new(x, 0.0, 0.0),
                size,
            };
            app.world_mut()
                .resource_mut::<BoardImages>()
                .insert(ImageSnapshot {
                    id,
                    geometry,
                    playback: Default::default(),
                    orbit: Default::default(),
                    code_hidden: false,
                    content: ImageContent::Media(Arc::new(ImageAsset {
                        path: id.to_string(),
                        pending: Some(Arc::new(Mutex::new(Some(ImagePixels::Static {
                            original: Image::default(),
                            thumbnail: None,
                            prepared_preview: Some(Image::default()),
                        })))),
                    })),
                });
            id
        };
        let tiny = make_image(0.0, Vec2::splat(0.0001));
        let spanning = make_image(2_500.0, Vec2::new(4_500.0, 2.0));
        let edge = make_image(450.0, Vec2::splat(100.0));
        let distant = make_image(-10_000.0, Vec2::splat(10.0));
        app.update();
        let world = app.world_mut();
        let mut sprites = world.query::<(Entity, &BoardImage, &Transform, &Sprite)>();
        let original = sprites
            .iter(world)
            .find(|(_, image, ..)| image.id == tiny)
            .unwrap()
            .0;
        let ids = |query: &mut QueryState<(Entity, &BoardImage, &Transform, &Sprite)>,
                   world: &World| {
            query
                .iter(world)
                .map(|(_, image, ..)| image.id)
                .collect::<HashSet<_>>()
        };
        assert_eq!(ids(&mut sprites, world), HashSet::from([tiny, spanning]));
        assert_eq!(world.resource::<Assets<Image>>().len(), 2);
        let revision = world.resource::<BoardImages>().revision();

        world.get_mut::<Transform>(camera).unwrap().translation.x = -10_000.0;
        app.update();
        assert_eq!(ids(&mut sprites, app.world()), HashSet::from([distant]));
        assert!(app.world().get_entity(original).is_err());
        assert_eq!(app.world().resource::<BoardImages>().revision(), revision);

        let mut board = app.world_mut().resource_mut::<BoardImages>();
        board.set_geometry(
            tiny,
            ImageGeometry {
                translation: Vec3::new(25.0, 20.0, 0.5),
                size: Vec2::new(2.0, 4.0),
            },
        );
        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x = 25.0;
        app.update();
        assert_eq!(
            ids(&mut sprites, app.world()),
            HashSet::from([tiny, spanning, edge])
        );
        let (entity, _, transform, sprite) = sprites
            .iter(app.world())
            .find(|(_, image, ..)| image.id == tiny)
            .unwrap();
        assert_ne!(entity, original);
        assert_eq!(transform.translation, Vec3::new(25.0, 20.0, 0.5));
        assert_eq!(sprite.custom_size, Some(Vec2::new(2.0, 4.0)));
        assert_eq!(app.world().resource::<BoardImages>().iter().count(), 4);

        let world = app.world_mut();
        let distant_path = &world
            .resource::<BoardImages>()
            .get(distant)
            .unwrap()
            .media()
            .unwrap()
            .path;
        let entry = &world.resource::<BoardView>().previews[distant_path];
        let deadline = entry.expires_at.unwrap();
        let PreviewState::Ready(texture) = &entry.state else {
            panic!("the preview should be cached")
        };
        let texture = texture.handle.id();
        let check_time = |app: &mut App, now| {
            app.world_mut()
                .run_system_cached_with(expire_previews, now)
                .unwrap();
            app.update();
            app.world()
                .resource::<Assets<Image>>()
                .get(texture)
                .is_some()
        };
        assert!(check_time(&mut app, deadline - Duration::from_millis(1)));
        assert!(!check_time(&mut app, deadline));
    }
}
