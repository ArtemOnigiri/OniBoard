mod camera;
mod detail;
mod image_index;
mod store;

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::Instant,
};

use super::{
    CanvasCamera,
    board_images::{
        BoardImages, ImageAsset, ImageContent, ImageGeometry, ImageLayers, ImageSnapshot,
        PreviewLoader, SyncVisibleImages,
    },
    drawing::Stroke,
    image_editing::ImageSelection,
    images::{ImagePixels, PendingImage},
    model::is_model,
    settings_menu::{SearchLanguage, SettingsMenu},
    setup_canvas,
    text::TextBlock,
    video::{is_audio, is_video},
    window_waker,
    youtube::{YouTubeLink, YouTubeVideo, card_geometry},
};
use bevy::{
    asset::AssetTrackingSystems,
    prelude::*,
    render::renderer::RenderDevice,
    window::{PrimaryWindow, WindowCloseRequested},
    winit::EventLoopProxyWrapper,
};
use directories::BaseDirs;
use image_index::ImageIndexer;
pub(super) use image_index::{
    ImageDescriptions, RESULT_COUNT, SearchHit, SearchOutcome, SearchQuery, search_images,
};
use store::{BoardDirectory, BoardDocument, BoardItem, ItemContent, Result};

pub(super) struct BoardPersistencePlugin;

impl Plugin for BoardPersistencePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<BoardPath>()
            .add_systems(Startup, load_board.after(setup_canvas))
            .add_systems(
                PreUpdate,
                Instant::now
                    .pipe(detail::expire_image_detail)
                    .before(AssetTrackingSystems),
            )
            .add_systems(Update, detail::update_image_detail.after(SyncVisibleImages))
            .add_systems(
                PostUpdate,
                (
                    autosave_board.after(super::shader::save_source),
                    camera::track_camera,
                    update_index_settings,
                ),
            );
    }
}

#[derive(Resource)]
pub(super) struct BoardPath {
    root: Option<PathBuf>,
    read_only: bool,
}

impl BoardPath {
    #[cfg(feature = "benchmark")]
    pub(super) fn read_only(root: PathBuf) -> Self {
        Self {
            root: Some(root),
            read_only: true,
        }
    }
}

impl Default for BoardPath {
    fn default() -> Self {
        Self {
            root: BaseDirs::new().map(|dirs| {
                dirs.config_dir()
                    .join("board")
                    .join("save")
                    .join("default.board")
            }),
            read_only: false,
        }
    }
}

#[derive(Resource)]
pub(super) struct BoardStorage {
    root: PathBuf,
    jobs: Option<mpsc::Sender<BoardSnapshot>>,
    results: Mutex<mpsc::Receiver<Result<()>>>,
    thread: Option<JoinHandle<()>>,
    observed_revision: (u64, u64),
    saving: bool,
    dirty: bool,
    was_dragging: bool,
    image_index: Option<ImageIndexer>,
}

struct BoardSnapshot {
    document: BoardDocument,
    images: Vec<(String, PendingImage)>,
}

impl BoardStorage {
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    fn start(
        directory: Arc<BoardDirectory>,
        mut saved: BoardDocument,
        observed_revision: (u64, u64),
        wake: impl Fn() + Send + Sync + 'static,
        search_language: Option<SearchLanguage>,
    ) -> io::Result<Self> {
        let root = directory.root.clone();
        let wake = Arc::new(wake);
        let (image_index, mut index_updates) = if let Some(language) = search_language {
            let wake_index = Arc::clone(&wake);
            match ImageIndexer::start(Arc::clone(&directory), &saved, language, move || {
                wake_index()
            }) {
                Ok((index, updates)) => (Some(index), Some(updates)),
                Err(error) => {
                    warn!("Could not start OpenAI image indexing: {error}");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        let (jobs, work) = mpsc::channel();
        let (results, responses) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("board-save".into())
            .spawn(move || {
                for snapshot in work {
                    let result = write_board(&directory, &mut saved, snapshot);
                    if result.is_ok()
                        && let Some(updates) = &mut index_updates
                    {
                        updates.document_saved(&saved);
                    }
                    if results.send(result).is_err() {
                        break;
                    }
                    wake();
                }
            })?;
        Ok(Self {
            root,
            jobs: Some(jobs),
            results: Mutex::new(responses),
            thread: Some(thread),
            observed_revision,
            saving: false,
            dirty: false,
            was_dragging: false,
            image_index,
        })
    }

    fn submit(&mut self, snapshot: BoardSnapshot) -> Result<()> {
        self.jobs
            .as_ref()
            .unwrap()
            .send(snapshot)
            .map_err(|_| io::Error::other("save worker stopped"))?;
        self.saving = true;
        self.dirty = false;
        Ok(())
    }

    fn completed_save(&mut self, wait: bool) -> Option<Result<()>> {
        if !self.saving {
            return None;
        }
        let results = self.results.get_mut().unwrap();
        let result = if wait {
            results.recv().map_err(|_| mpsc::TryRecvError::Disconnected)
        } else {
            results.try_recv()
        };
        let result = match result {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("save worker stopped").into())
            }
        };
        self.saving = false;
        self.dirty |= result.is_err();
        Some(result)
    }
}

impl Drop for BoardStorage {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn load_board(
    mut commands: Commands,
    path_options: Res<BoardPath>,
    device: Option<Res<RenderDevice>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
    mut board: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut window: Query<&mut Window, With<PrimaryWindow>>,
    camera: Single<(&mut Transform, &mut Projection), With<CanvasCamera>>,
    settings: Option<Res<SettingsMenu>>,
) {
    let max_size = device
        .as_ref()
        .map_or(8192, |device| device.limits().max_texture_dimension_2d);
    let open = || -> Result<_> {
        let path = path_options
            .root
            .clone()
            .ok_or_else(|| io::Error::other("user configuration directory unavailable"))?;
        let directory = if path_options.read_only {
            BoardDirectory::read_only(path)
        } else {
            BoardDirectory::open(path)?
        };
        let document = read_board(&directory)?;
        Ok((Arc::new(directory), document))
    };
    let (directory, document) = match open() {
        Ok(board) => board,
        Err(error) => {
            error!("Could not open board at {:?}: {error}", path_options.root);
            set_title(&mut window, "Board — autosave unavailable");
            start_preview_loader(&mut commands, None, max_size, proxy.as_deref());
            return;
        }
    };

    let mut assets = HashMap::new();
    for item in &document.items {
        let content = match &item.content {
            ItemContent::Shader { source, .. } => ImageContent::Shader(Arc::from(source.as_str())),
            ItemContent::Stroke {
                color,
                thickness,
                quantum,
                points,
            } => match Stroke::decode(*color, *thickness, *quantum, points) {
                Some(stroke) => ImageContent::Drawing(Arc::new(stroke)),
                None => {
                    warn!("Skipping invalid stroke {}", item.id);
                    continue;
                }
            },
            ItemContent::Text {
                text,
                color,
                font_size,
            } => ImageContent::Text(Arc::new(TextBlock {
                text: Arc::from(text.as_str()),
                color: *color,
                font_size: *font_size,
                size: Vec2::new(item.width, item.height),
            })),
            ItemContent::Image { asset }
            | ItemContent::Video { asset, .. }
            | ItemContent::Audio { asset, .. }
            | ItemContent::Model { asset, .. } => {
                let asset = assets.entry(asset).or_insert_with(|| {
                    Arc::new(ImageAsset {
                        path: asset.clone(),
                        pending: None,
                    })
                });
                ImageContent::Media(Arc::clone(asset))
            }
            ItemContent::YouTube {
                asset,
                video,
                start,
                title,
            } => {
                let asset = assets.entry(asset).or_insert_with(|| {
                    Arc::new(ImageAsset {
                        path: asset.clone(),
                        pending: None,
                    })
                });
                ImageContent::YouTube(Arc::new(YouTubeVideo {
                    asset: Arc::clone(asset),
                    link: YouTubeLink {
                        id: video.clone(),
                        start: start.clone(),
                    },
                    title: Arc::from(title.as_str()),
                }))
            }
        };
        let mut geometry = ImageGeometry {
            translation: Vec3::new(item.x, item.y, layers.next()),
            size: Vec2::new(item.width, item.height),
        };
        // Videos pasted before they became cards kept only their preview's proportions.
        if matches!(content, ImageContent::YouTube(_)) {
            geometry = card_geometry(geometry);
        }
        board.insert(ImageSnapshot {
            id: item.id,
            content,
            playback: match &item.content {
                ItemContent::Video { playback, .. } => playback.normalized(),
                ItemContent::Audio { playback, .. } => super::video::MediaPlayback {
                    looping: false,
                    ..playback.normalized()
                },
                _ => Default::default(),
            },
            orbit: match &item.content {
                ItemContent::Model { view, .. } => view.normalized(),
                _ => Default::default(),
            },
            code_hidden: matches!(
                item.content,
                ItemContent::Shader {
                    code_hidden: true,
                    ..
                }
            ),
            geometry,
        });
    }

    start_preview_loader(
        &mut commands,
        Some(Arc::clone(&directory)),
        max_size,
        proxy.as_deref(),
    );
    match detail::DetailLoader::start(
        directory.root.clone(),
        max_size,
        window_waker(proxy.as_deref()),
    ) {
        Ok(loader) => commands.insert_resource(loader),
        Err(error) => error!("Could not start the full-size image loader: {error}"),
    }
    if path_options.read_only {
        return;
    }
    let (mut transform, mut projection) = camera.into_inner();
    if let Projection::Orthographic(projection) = &mut *projection {
        commands.insert_resource(camera::CameraStorage::restore(
            Arc::clone(&directory),
            &mut transform,
            projection,
        ));
    }
    info!("Board saves to {}", directory.root.display());
    match BoardStorage::start(
        directory,
        document,
        board.save_revision(),
        window_waker(proxy.as_deref()),
        settings.map(|menu| menu.search_language()),
    ) {
        Ok(storage) => {
            if let Some(index) = &storage.image_index {
                commands.insert_resource(index.descriptions());
            }
            commands.insert_resource(storage);
        }
        Err(error) => {
            error!("Could not start save worker: {error}");
            set_title(&mut window, "Board — autosave unavailable");
        }
    }
}

fn update_index_settings(
    storage: Option<Res<BoardStorage>>,
    settings: Option<Res<SettingsMenu>>,
    mut observed_revision: Local<u64>,
    mut observed_language: Local<Option<SearchLanguage>>,
) {
    if let (Some(storage), Some(settings)) = (storage, settings)
        && let Some(index) = &storage.image_index
    {
        if *observed_revision != settings.key_revision() {
            *observed_revision = settings.key_revision();
            index.credentials_changed();
        }
        let language = settings.search_language();
        if *observed_language != Some(language) {
            *observed_language = Some(language);
            index.language_changed(language);
        }
    }
}

fn start_preview_loader(
    commands: &mut Commands,
    directory: Option<Arc<BoardDirectory>>,
    max_size: u32,
    proxy: Option<&EventLoopProxyWrapper>,
) {
    let read = move |asset: &str| {
        let directory = directory
            .as_ref()
            .ok_or_else(|| io::Error::other("board directory unavailable"))?;
        directory.read_preview(asset, max_size)
    };
    match PreviewLoader::start(read, window_waker(proxy)) {
        Ok(loader) => commands.insert_resource(loader),
        Err(error) => error!("Could not start the image preview loader: {error}"),
    }
}

fn read_board(directory: &BoardDirectory) -> Result<BoardDocument> {
    if let Some(document) = directory.read_document()? {
        return Ok(document);
    }
    if directory.is_read_only() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "board.json is missing").into());
    }
    let document = BoardDocument::new(Vec::new());
    directory.write_document(&document)?;
    Ok(document)
}

fn autosave_board(
    storage: Option<ResMut<BoardStorage>>,
    selection: Res<ImageSelection>,
    board: Res<BoardImages>,
    mut closing: MessageReader<WindowCloseRequested>,
    mut exiting: MessageReader<AppExit>,
    mut window: Query<&mut Window, With<PrimaryWindow>>,
) {
    let Some(mut storage) = storage else { return };
    let revision = board.save_revision();
    let edited = std::mem::replace(&mut storage.observed_revision, revision) != revision;
    let closing = closing.read().count() > 0;
    let exiting = exiting.read().count() > 0;
    let flush = closing || exiting;
    let dragging = selection.is_dragging();
    let finished_drag = std::mem::replace(&mut storage.was_dragging, dragging) && !dragging;
    // Playback positions and model views change without checkpoints.
    storage.dirty |= edited || (flush && (board.has_clips() || board.has_models()));

    let queued_edits = storage.dirty;
    let completed = if let Some(result) = storage.completed_save(flush) {
        report_save(result, &storage.root, &mut window);
        true
    } else {
        false
    };

    if storage.saving
        || !storage.dirty
        || (dragging && !flush)
        || !(edited || finished_drag || flush || (completed && queued_edits))
    {
        return;
    }

    let submitted = storage.submit(board_snapshot(&board));
    if let Err(error) = submitted {
        report_save(Err(error), &storage.root, &mut window);
    } else if flush && let Some(result) = storage.completed_save(true) {
        report_save(result, &storage.root, &mut window);
    }
}

fn board_snapshot(board: &BoardImages) -> BoardSnapshot {
    let mut objects: Vec<_> = board.iter().collect();
    objects.sort_by(|left, right| left.compare_depth(right));
    let mut items = Vec::with_capacity(objects.len());
    let mut images = Vec::new();
    for object in objects {
        let ImageGeometry { translation, size } = object.geometry;
        items.push(BoardItem {
            id: object.id,
            x: translation.x,
            y: translation.y,
            width: size.x,
            height: size.y,
            content: match &object.content {
                ImageContent::Shader(source) => ItemContent::Shader {
                    source: source.to_string(),
                    code_hidden: object.code_hidden,
                },
                ImageContent::Drawing(stroke) => ItemContent::Stroke {
                    color: stroke.color(),
                    thickness: stroke.width(),
                    quantum: stroke.quantum(),
                    points: stroke.encode(),
                },
                ImageContent::Text(block) => ItemContent::Text {
                    text: block.text.to_string(),
                    color: block.color,
                    font_size: block.font_size_at(object.geometry),
                },
                ImageContent::Media(asset) if is_audio(&asset.path) => ItemContent::Audio {
                    asset: asset.path.clone(),
                    playback: object.playback,
                },
                ImageContent::Media(asset) if is_video(&asset.path) => ItemContent::Video {
                    asset: asset.path.clone(),
                    playback: object.playback,
                },
                ImageContent::Media(asset) if is_model(&asset.path) => ItemContent::Model {
                    asset: asset.path.clone(),
                    view: object.orbit,
                },
                ImageContent::Media(asset) => ItemContent::Image {
                    asset: asset.path.clone(),
                },
                ImageContent::YouTube(video) => ItemContent::YouTube {
                    asset: video.asset.path.clone(),
                    video: video.link.id.clone(),
                    start: video.link.start.clone(),
                    title: video.title.to_string(),
                },
            },
        });
        if let Some(asset) = object.media()
            && let Some(pending) = &asset.pending
            && pending.lock().unwrap().is_some()
        {
            images.push((asset.path.clone(), Arc::clone(pending)));
        }
    }
    BoardSnapshot {
        document: BoardDocument::new(items),
        images,
    }
}

fn write_board(
    directory: &BoardDirectory,
    saved: &mut BoardDocument,
    snapshot: BoardSnapshot,
) -> Result<()> {
    let BoardSnapshot { document, images } = snapshot;
    if document == *saved {
        return Ok(());
    }
    for (path, pending) in images {
        let mut pixels = pending.lock().unwrap();
        match pixels.as_ref() {
            Some(ImagePixels::Static {
                original,
                thumbnail,
                ..
            }) => {
                directory.write_images(&path, original, thumbnail.as_ref())?;
            }
            Some(ImagePixels::Gif { bytes, .. }) => directory.write_gif(&path, bytes)?,
            Some(ImagePixels::Clip(preview)) => {
                let preview = preview.clone();
                drop(pixels);
                directory.write_clip(&path, &preview)?;
                *pending.lock().unwrap() = None;
                continue;
            }
            Some(ImagePixels::Model(model)) => {
                let model = Arc::clone(model);
                drop(pixels);
                directory.write_model(&path, &model)?;
                *pending.lock().unwrap() = None;
                continue;
            }
            None => continue,
        }
        *pixels = None;
    }
    directory.write_document(&document)?;
    *saved = document;
    Ok(())
}

fn report_save(
    result: Result<()>,
    root: &Path,
    window: &mut Query<&mut Window, With<PrimaryWindow>>,
) {
    match result {
        Ok(()) => set_title(window, "Board"),
        Err(error) => {
            error!("Could not save board at {}: {error}", root.display());
            set_title(window, "Board — save failed");
        }
    }
}

fn set_title(window: &mut Query<&mut Window, With<PrimaryWindow>>, title: &str) {
    if let Ok(mut window) = window.single_mut()
        && window.title != title
    {
        window.title = title.into();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        env, fs,
        path::Path,
        time::{Duration, Instant},
    };

    use bevy::{
        asset::{AssetPlugin, RenderAssetUsages},
        input::{
            ButtonState,
            keyboard::{Key, KeyboardInput},
            mouse::MouseButtonInput,
        },
        render::render_resource::{Extent3d, TextureDimension, TextureFormat},
        window::{CursorMoved, WindowEvent},
    };
    use uuid::Uuid;

    use super::*;
    use crate::canvas::{
        GridMaterial,
        board_images::BoardImagesPlugin,
        history::HistoryStep,
        image_editing::{ImageEditingPlugin, tests::queue_history_key},
        images::{BoardImage, ORIGINALS, PreparedImage, THUMBNAILS, test_gif},
        model::{ModelOrbit, ModelView},
        video::{
            MediaAction, MediaPlayback, MediaPlayer, add_headless_players, write_test_audio,
            write_test_video,
        },
    };

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = env::temp_dir().join(format!("board-save-test-{}", Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_app(root: &Path) -> (App, Entity) {
        test_app_at_scale(root, 1.0)
    }

    fn test_app_at_scale(root: &Path, scale: f32) -> (App, Entity) {
        let mut app = App::new();
        app.add_plugins(AssetPlugin::default())
            .init_asset::<Image>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .init_resource::<Assets<GridMaterial>>()
            .insert_resource(BoardPath {
                root: Some(root.to_owned()),
                read_only: false,
            })
            .add_message::<WindowEvent>()
            .add_message::<WindowCloseRequested>()
            .add_plugins((
                BoardImagesPlugin,
                ImageEditingPlugin,
                BoardPersistencePlugin,
            ))
            .add_systems(Startup, setup_canvas);
        if scale != 1.0 {
            app.add_systems(
                Startup,
                (move |mut camera: Single<&mut Projection, With<CanvasCamera>>| {
                    let Projection::Orthographic(projection) = &mut **camera else {
                        panic!("expected an orthographic camera");
                    };
                    projection.scale = scale;
                })
                .after(setup_canvas)
                .before(load_board),
            );
        }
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
        app.update();
        (app, window)
    }

    fn add_image(app: &mut App, depth: f32, pixel: [u8; 4]) -> Uuid {
        add_sized_image(app, depth, UVec2::ONE, pixel)
    }

    fn add_sized_image(app: &mut App, depth: f32, size: UVec2, pixel: [u8; 4]) -> Uuid {
        let image = Image::new_fill(
            Extent3d {
                width: size.x,
                height: size.y,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            &pixel,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        );
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Media(PreparedImage::new(image).unwrap().into_asset()),
                playback: Default::default(),
                orbit: Default::default(),
                code_hidden: false,
                geometry: ImageGeometry {
                    translation: Vec3::new(0.0, 0.0, depth),
                    size: Vec2::new(120.0, 80.0),
                },
            });
        id
    }

    fn board_image(app: &App, id: Uuid) -> &ImageSnapshot {
        app.world().resource::<BoardImages>().get(id).unwrap()
    }

    #[test]
    fn shader_draft_and_geometry_survive_a_reopen() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let geometry = ImageGeometry {
            translation: Vec3::new(85.0, -42.0, 0.0),
            size: Vec2::new(960.0, 384.0),
        };
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Shader(Arc::from("initial code")),
                geometry,
                playback: default(),
                orbit: default(),
                code_hidden: false,
            });
        flush(&mut app, window);
        let edited = "void mainImage(out vec4 color, in vec2 pixel) {\n";
        app.world_mut()
            .resource_mut::<BoardImages>()
            .set_shader_source(id, Arc::from(edited));
        flush(&mut app, window);
        drop(app);

        let (reopened, _) = test_app(&directory.0);
        let item = board_image(&reopened, id);
        assert_eq!(item.geometry, geometry);
        assert_eq!(item.shader().unwrap().as_ref(), edited);
    }

    #[test]
    fn strokes_and_their_resizing_survive_a_reopen() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let path: Vec<_> = (0..40)
            .map(|step| Vec2::from_angle(step as f32 * 0.15) * 30.0 + Vec2::new(-7.25, 3.5))
            .collect();
        let (stroke, center) = Stroke::from_path(&path, 5.0, [10, 20, 30, 255], 0.5).unwrap();
        let geometry = ImageGeometry {
            translation: center.extend(0.0),
            size: stroke.size() * Vec2::new(2.0, 0.5),
        };
        let stroke = Arc::new(stroke);
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Drawing(Arc::clone(&stroke)),
                geometry,
                playback: default(),
                orbit: default(),
                code_hidden: false,
            });
        flush(&mut app, window);
        drop(app);
        let manifest = std::fs::read_to_string(directory.0.join("board.json")).unwrap();
        assert!(manifest.contains(r##""color": "#0a141eff""##));
        assert!(manifest.contains(r##""points": "0 0 "##));

        let (reopened, _) = test_app(&directory.0);
        let item = board_image(&reopened, id);
        assert_eq!(item.geometry, geometry);
        let ImageContent::Drawing(loaded) = &item.content else {
            panic!("expected a stroke");
        };
        assert_eq!(loaded.color(), [10, 20, 30, 255]);
        assert_eq!(loaded.width(), 5.0);
        assert_eq!(loaded.size(), stroke.size());
        assert_eq!(loaded.encode(), stroke.encode());
    }

    fn set_image_x(app: &mut App, id: Uuid, x: f32) {
        let mut geometry = board_image(app, id).geometry;
        geometry.translation.x = x;
        app.world_mut()
            .resource_mut::<BoardImages>()
            .set_geometry(id, geometry);
    }

    fn point_at(app: &mut App, window: Entity, x: f32, y: f32) {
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

    fn press_key(app: &mut App, window: Entity, key_code: KeyCode, repeat: bool) {
        app.world_mut()
            .write_message(WindowEvent::KeyboardInput(KeyboardInput {
                key_code,
                logical_key: if key_code == KeyCode::Backspace {
                    Key::Backspace
                } else {
                    Key::Delete
                },
                state: ButtonState::Pressed,
                text: None,
                repeat,
                window,
            }));
    }

    fn flush(app: &mut App, window: Entity) {
        app.world_mut()
            .write_message(WindowCloseRequested { window });
        app.update();
    }

    fn read_manifest(root: &Path) -> BoardDocument {
        serde_json::from_slice(&fs::read(root.join("board.json")).unwrap()).unwrap()
    }

    fn wait_for_previews(app: &mut App) {
        let mut visibility = app
            .world_mut()
            .query_filtered::<&Visibility, With<BoardImage>>();
        let deadline = Instant::now() + Duration::from_secs(3);
        while visibility
            .iter(app.world())
            .any(|visibility| *visibility == Visibility::Hidden)
        {
            assert!(Instant::now() < deadline, "the previews did not load");
            thread::sleep(Duration::from_millis(1));
            app.update();
        }
    }

    #[test]
    fn audio_file_position_and_volume_survive_reopening() {
        let directory = TestDirectory::new();
        let original = directory.0.join("source.flac");
        if !write_test_audio(&original) {
            return;
        }
        let expected = fs::read(&original).unwrap();
        let (mut app, window) = test_app(&directory.0);
        add_headless_players(&mut app);
        let asset = PreparedImage::clip(&original, "flac", 1024)
            .unwrap()
            .into_asset();
        fs::remove_file(original).unwrap();
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Media(Arc::clone(&asset)),
                playback: default(),
                orbit: default(),
                code_hidden: false,
                geometry: ImageGeometry {
                    translation: Vec3::ZERO,
                    size: Vec2::new(384.0, 88.0),
                },
            });
        app.world_mut().write_message(MediaAction::Seek(id, 0.75));
        app.world_mut().write_message(MediaAction::Volume(id, 0.25));
        app.update();
        flush(&mut app, window);
        drop(app);
        let saved = MediaPlayback {
            position: 1.5,
            volume: 0.25,
            looping: false,
        };
        assert_eq!(fs::read(directory.0.join(&asset.path)).unwrap(), expected);
        assert!(matches!(&read_manifest(&directory.0).items[0].content,
            ItemContent::Audio { asset: path, playback } if *path == asset.path && *playback == saved));
        let (mut reopened, _) = test_app(&directory.0);
        add_headless_players(&mut reopened);
        wait_for_previews(&mut reopened);
        reopened.update();
        let world = reopened.world_mut();
        let player = world.query::<&MediaPlayer>().single(world).unwrap();
        assert!(!player.is_playing());
        assert_eq!(player.playback(), saved);
    }

    #[test]
    fn restores_paused_video_position_and_volume_after_reopening() {
        let directory = TestDirectory::new();
        let original = directory.0.join("source.MP4");
        if !write_test_video(&original) {
            return;
        }
        let expected = fs::read(&original).unwrap();
        let (mut app, window) = test_app(&directory.0);
        add_headless_players(&mut app);
        let asset = PreparedImage::clip(&original, "mp4", 1024)
            .unwrap()
            .into_asset();
        fs::remove_file(&original).unwrap();
        let geometry = ImageGeometry {
            translation: Vec3::ZERO,
            size: Vec2::new(96.0, 54.0),
        };
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Media(Arc::clone(&asset)),
                geometry,
                playback: Default::default(),
                orbit: Default::default(),
                code_hidden: false,
            });
        flush(&mut app, window);
        assert_eq!(fs::read(directory.0.join(&asset.path)).unwrap(), expected);
        assert!(
            matches!(&read_manifest(&directory.0).items[0].content, ItemContent::Video { asset: path, playback } if *path == asset.path && playback.is_default())
        );

        let saved = MediaPlayback {
            position: 1.5,
            volume: 0.25,
            looping: false,
        };
        app.world_mut().write_message(MediaAction::Seek(id, 0.75));
        app.world_mut()
            .write_message(MediaAction::Volume(id, saved.volume));
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            app.update();
            let manifest = read_manifest(&directory.0);
            if matches!(&manifest.items[0].content, ItemContent::Video { playback, .. } if *playback == saved)
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "playback changes did not autosave"
            );
            thread::sleep(Duration::from_millis(1));
        }
        drop(app);

        let (mut reopened, reopened_window) = test_app(&directory.0);
        add_headless_players(&mut reopened);
        wait_for_previews(&mut reopened);
        assert_eq!(board_image(&reopened, id).geometry, geometry);
        assert_eq!(board_image(&reopened, id).playback, saved);
        let mut query = reopened.world_mut().query::<(&MediaPlayer, &Sprite)>();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let world = reopened.world();
            let (player, sprite) = query.single(world).unwrap();
            assert!(!player.is_playing());
            assert_eq!(player.playback(), saved);
            let images = world.resource::<Assets<Image>>();
            let pixels = images.get(&sprite.image).unwrap().data.as_ref().unwrap();
            if pixels[2] > 200 && pixels[0] < 20 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the paused frame at the saved position did not load"
            );
            thread::sleep(Duration::from_millis(1));
            reopened.update();
        }

        reopened.world_mut().write_message(MediaAction::Toggle(id));
        let deadline = Instant::now() + Duration::from_secs(3);
        while board_image(&reopened, id).playback.position <= saved.position {
            assert!(
                Instant::now() < deadline,
                "video did not resume from its saved position"
            );
            reopened.update();
            thread::sleep(Duration::from_millis(1));
        }
        flush(&mut reopened, reopened_window);
        let stopped = board_image(&reopened, id).playback;
        assert_eq!(stopped.volume, saved.volume);
        assert!(
            matches!(&read_manifest(&directory.0).items[0].content, ItemContent::Video { playback, .. } if *playback == stopped)
        );
    }

    #[test]
    fn saves_model_bytes_and_restores_its_view_after_reopening() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let source = directory.0.join("source.GLB");
        let bytes = b"glTF\x02\0\0\0model".to_vec();
        fs::write(&source, &bytes).unwrap();
        let asset = PreparedImage::model(&source, "glb").unwrap().into_asset();
        fs::remove_file(source).unwrap();
        let view = ModelOrbit {
            yaw: 1.0,
            pitch: -0.25,
            distance: 0.5,
            focus: [0.1, 0.2, 0.3],
        };
        let geometry = ImageGeometry {
            translation: Vec3::ZERO,
            size: Vec2::new(320.0, 240.0),
        };
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Media(Arc::clone(&asset)),
                geometry,
                playback: Default::default(),
                orbit: view,
                code_hidden: false,
            });
        flush(&mut app, window);
        drop(app);
        assert!(asset.path.starts_with("assets/model/") && asset.path.ends_with(".glb"));
        assert_eq!(fs::read(directory.0.join(&asset.path)).unwrap(), bytes);
        assert!(matches!(
            &read_manifest(&directory.0).items[0].content,
            ItemContent::Model { asset: path, view: saved } if *path == asset.path && *saved == view
        ));

        let (mut reopened, _) = test_app(&directory.0);
        assert_eq!(board_image(&reopened, id).geometry, geometry);
        assert_eq!(board_image(&reopened, id).orbit, view);
        wait_for_previews(&mut reopened);
        let world = reopened.world_mut();
        let object = world
            .query_filtered::<&BoardImage, With<ModelView>>()
            .single(world)
            .unwrap();
        assert_eq!(object.id, id);
    }

    #[test]
    fn saves_original_gif_bytes_and_loads_the_animation_after_reopening() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let bytes = test_gif();
        let asset = PreparedImage::gif(bytes.clone(), 1024)
            .unwrap()
            .into_asset();
        let path = asset.path.clone();
        let id = Uuid::new_v4();
        app.world_mut()
            .resource_mut::<BoardImages>()
            .insert(ImageSnapshot {
                id,
                content: ImageContent::Media(asset),
                playback: Default::default(),
                orbit: Default::default(),
                code_hidden: false,
                geometry: ImageGeometry {
                    translation: Vec3::ZERO,
                    size: Vec2::new(120.0, 60.0),
                },
            });
        flush(&mut app, window);
        drop(app);
        assert_eq!(fs::read(directory.0.join(&path)).unwrap(), bytes);

        let (mut app, _) = test_app(&directory.0);
        assert_eq!(board_image(&app, id).media().unwrap().path, path);
        wait_for_previews(&mut app);
        let world = app.world_mut();
        let (image, sprite) = world
            .query::<(&BoardImage, &Sprite)>()
            .single(world)
            .unwrap();
        assert!(image.thumbnail.is_none());
        let textures = world.resource::<Assets<Image>>();
        let texture = textures.get(&sprite.image).unwrap();
        assert_eq!(texture.size(), UVec2::new(2, 1));
        assert!(texture.asset_usage.contains(RenderAssetUsages::MAIN_WORLD));
    }

    #[test]
    fn restores_the_camera_without_changing_the_board_document() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let id = add_image(&mut app, 0.0, [20, 40, 80, 255]);
        set_image_x(&mut app, id, 20_000.0);
        flush(&mut app, window);
        assert_eq!(read_manifest(&directory.0).items[0].id, id);
        let manifest = directory.0.join("board.json");
        let saved_document = fs::read(&manifest).unwrap();
        let world = app.world_mut();
        let mut sprites = world.query::<&BoardImage>();
        assert_eq!(sprites.iter(world).count(), 0);
        assert!(world.resource::<Assets<Image>>().is_empty());
        let mut camera =
            world.query_filtered::<(&mut Transform, &mut Projection), With<CanvasCamera>>();
        let (mut transform, mut projection) = camera.single_mut(world).unwrap();
        let center = Vec2::new(20_000.0, -200.0);
        let scale = 2.5;
        transform.translation = center.extend(transform.translation.z);
        let Projection::Orthographic(projection) = &mut *projection else {
            panic!("expected an orthographic camera");
        };
        projection.scale = scale;
        app.update();
        assert_eq!(sprites.single(app.world()).unwrap().id, id);
        let storage = app.world().resource::<BoardStorage>();
        assert!(!storage.dirty && !storage.saving);
        app.world_mut().clear_all();
        drop(app);

        assert_eq!(fs::read(manifest).unwrap(), saved_document);
        let (mut reopened, _) = test_app(&directory.0);
        let world = reopened.world_mut();
        let (transform, projection) = world
            .query_filtered::<(&Transform, &Projection), With<CanvasCamera>>()
            .single(world)
            .unwrap();
        assert_eq!(transform.translation.truncate(), center);
        let Projection::Orthographic(projection) = projection else {
            panic!("expected an orthographic camera");
        };
        assert_eq!(projection.scale, scale);
        assert_eq!(world.query::<&BoardImage>().single(world).unwrap().id, id);
    }

    #[test]
    fn loads_previews_on_entry_and_reuses_them_for_copies_and_quick_returns() {
        let directory = TestDirectory::new();
        let root = &directory.0;
        let storage = BoardDirectory::open(root.clone()).unwrap();
        let asset = format!("{ORIGINALS}/image.png");
        let thumbnail = root.join(THUMBNAILS).join("image.png");
        image::RgbaImage::new(512, 64)
            .save(root.join(&asset))
            .unwrap();
        storage
            .write_document(&BoardDocument::new(
                [10_000.0, 10_500.0]
                    .into_iter()
                    .map(|x| BoardItem {
                        id: Uuid::new_v4(),
                        x,
                        y: 0.0,
                        width: 64.0,
                        height: 8.0,
                        content: ItemContent::Image {
                            asset: asset.clone(),
                        },
                    })
                    .collect(),
            ))
            .unwrap();
        drop(storage);

        let (mut app, _) = test_app(root);
        let world = app.world_mut();
        let camera = world
            .query_filtered::<Entity, With<CanvasCamera>>()
            .single(world)
            .unwrap();
        let mut sprites = world.query_filtered::<&Sprite, With<BoardImage>>();
        assert_eq!(world.resource::<BoardImages>().iter().count(), 2);
        assert_eq!(sprites.iter(world).count(), 0);
        assert!(!thumbnail.exists());

        let pan = |app: &mut App, x| {
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .translation
                .x = x;
            app.update();
        };
        pan(&mut app, 10_250.0);
        wait_for_previews(&mut app);
        assert!(thumbnail.is_file());
        let handles: Vec<_> = sprites
            .iter(app.world())
            .map(|sprite| sprite.image.id())
            .collect();
        assert_eq!(handles.len(), 2);
        let preview = handles[0];
        assert_eq!(handles[1], preview);

        pan(&mut app, 10_500.0);
        assert_eq!(sprites.single(app.world()).unwrap().image.id(), preview);

        pan(&mut app, 0.0);
        assert_eq!(sprites.iter(app.world()).count(), 0);
        pan(&mut app, 10_000.0);
        assert_eq!(sprites.single(app.world()).unwrap().image.id(), preview);
    }

    #[test]
    fn opens_with_cached_thumbnails_without_decoding_originals() {
        let directory = TestDirectory::new();
        let root = &directory.0;
        let storage = BoardDirectory::open(root.clone()).unwrap();
        let asset = format!("{ORIGINALS}/image.png");
        let original = root.join(&asset);
        let thumbnail = root.join(THUMBNAILS).join("image.png");
        let pixel = image::Rgba([20, 40, 80, 255]);
        image::RgbaImage::from_pixel(800, 160, pixel)
            .save(&original)
            .unwrap();
        storage
            .write_document(&BoardDocument::new(vec![BoardItem {
                id: Uuid::new_v4(),
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 20.0,
                content: ItemContent::Image {
                    asset: asset.clone(),
                },
            }]))
            .unwrap();

        let (image, is_thumbnail) = storage.read_display_image(&asset, 8192).unwrap();
        assert!(is_thumbnail);
        assert_eq!(image.size(), UVec2::new(100, 20));
        assert!(thumbnail.is_file());

        fs::write(original, b"not a decodable PNG").unwrap();
        let (cached, is_thumbnail) = storage.read_display_image(&asset, 8192).unwrap();
        assert!(is_thumbnail);
        assert_eq!(cached.data, image.data);
    }

    #[test]
    fn saves_large_images_with_thumbnails_and_swaps_resolution_on_zoom() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app_at_scale(&directory.0, 4.0);
        let original_size = UVec2::new(515, 257);
        let large_id = add_sized_image(&mut app, 0.0, original_size, [100, 80, 60, 255]);
        let small_id = add_sized_image(&mut app, 1.0, UVec2::splat(256), [60, 80, 100, 255]);
        flush(&mut app, window);

        let large = board_image(&app, large_id).media().unwrap();
        let small = board_image(&app, small_id).media().unwrap();
        assert!(large.pending.as_ref().unwrap().lock().unwrap().is_none());
        assert!(directory.0.join(&large.path).is_file());
        assert!(directory.0.join(&small.path).is_file());
        assert_eq!(
            fs::read_dir(directory.0.join(THUMBNAILS)).unwrap().count(),
            1
        );
        drop(app);

        let (mut app, _) = test_app_at_scale(&directory.0, 4.0);
        wait_for_previews(&mut app);
        let world = app.world_mut();
        let entity = world
            .query::<(Entity, &BoardImage)>()
            .iter(world)
            .find(|(_, image)| image.id == large_id)
            .unwrap()
            .0;
        let thumbnail = world.get::<Sprite>(entity).unwrap().image.clone();
        let camera = world
            .query_filtered::<Entity, With<CanvasCamera>>()
            .single(world)
            .unwrap();
        let preview = world.resource::<Assets<Image>>().get(&thumbnail).unwrap();
        assert_eq!(preview.size(), UVec2::new(64, 32));
        assert_eq!(preview.texture_descriptor.mip_level_count, 7);

        let set_scale = |app: &mut App, scale| {
            let mut projection = app.world_mut().get_mut::<Projection>(camera).unwrap();
            let Projection::Orthographic(projection) = &mut *projection else {
                unreachable!()
            };
            projection.scale = scale;
        };
        set_scale(&mut app, 1.0);
        let deadline = Instant::now() + Duration::from_secs(3);
        let full_size = loop {
            app.update();
            let texture = &app.world().get::<Sprite>(entity).unwrap().image;
            if *texture != thumbnail {
                break texture.id();
            }
            assert!(Instant::now() < deadline, "the original did not load");
            thread::sleep(Duration::from_millis(1));
        };
        let original = app
            .world()
            .resource::<Assets<Image>>()
            .get(full_size)
            .unwrap();
        assert_eq!(original.size(), original_size);
        assert_eq!(original.texture_descriptor.mip_level_count, 10);
        assert!(!app.world().resource::<BoardStorage>().saving);

        set_scale(&mut app, 4.0);
        app.update();
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(sprite.image, thumbnail);
        assert_eq!(sprite.custom_size, Some(Vec2::new(120.0, 80.0)));
        assert!(!app.world().resource::<BoardStorage>().saving);

        set_scale(&mut app, 1.0);
        app.update();
        assert_eq!(
            app.world().get::<Sprite>(entity).unwrap().image.id(),
            full_size
        );
    }

    #[test]
    fn restores_saved_geometry_order_and_transparent_pixels_with_shared_media() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let pixel = [255, 30, 80, 128];
        let front_id = add_image(&mut app, 1.0, pixel);
        let back_id = add_image(&mut app, 0.0, pixel);
        app.update();
        let world = app.world_mut();
        let texture = world
            .query::<(&BoardImage, &Sprite)>()
            .iter(world)
            .find(|(image, _)| image.id == front_id)
            .unwrap()
            .1
            .image
            .clone();
        world
            .resource_mut::<Assets<Image>>()
            .get_mut(&texture)
            .unwrap()
            .data
            .take();
        flush(&mut app, window);

        let manifest = directory.0.join("board.json");
        let before_move = fs::read(&manifest).unwrap();
        assert_eq!(
            fs::read_dir(directory.0.join(ORIGINALS)).unwrap().count(),
            1
        );

        point_at(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 450.0, 320.0);
        app.update();

        assert_eq!(
            board_image(&app, front_id).geometry.translation.truncate(),
            Vec2::new(50.0, -20.0)
        );
        assert_eq!(fs::read(&manifest).unwrap(), before_move);

        button(&mut app, window, ButtonState::Released);
        app.update();

        point_at(&mut app, window, 510.0, 280.0);
        button(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 570.0, 240.0);
        flush(&mut app, window);
        drop(app);

        let (mut restored, _) = test_app(&directory.0);
        wait_for_previews(&mut restored);
        let world = restored.world_mut();
        let mut query = world.query::<(&BoardImage, &Transform, &Sprite)>();
        let mut objects: Vec<_> = query.iter(world).collect();
        objects.sort_by(|left, right| left.1.translation.z.total_cmp(&right.1.translation.z));
        assert_eq!(objects.len(), 2);
        assert_eq!(objects[0].0.id, back_id);
        assert_eq!(objects[1].0.id, front_id);
        assert_eq!(objects[1].1.translation.truncate(), Vec2::new(80.0, 0.0));
        assert_eq!(objects[1].2.custom_size, Some(Vec2::new(180.0, 120.0)));
        assert_eq!(objects[0].2.image, objects[1].2.image);
        let image = world
            .resource::<Assets<Image>>()
            .get(&objects[1].2.image)
            .unwrap();
        assert_eq!(image.data.as_deref(), Some(pixel.as_slice()));
    }

    #[test]
    fn preserves_existing_manifest_if_an_asset_cannot_be_written() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let manifest = directory.0.join("board.json");
        let previous = add_image(&mut app, 0.0, [255, 0, 0, 255]);
        flush(&mut app, window);
        let last_save = fs::read(&manifest).unwrap();
        let previous_asset = directory
            .0
            .join(&board_image(&app, previous).media().unwrap().path);

        let id = add_image(&mut app, 0.0, [0, 0, 0, 255]);
        set_image_x(&mut app, id, 200.0);
        let asset = directory
            .0
            .join(&board_image(&app, id).media().unwrap().path);
        fs::create_dir(&asset).unwrap();
        point_at(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        press_key(&mut app, window, KeyCode::Delete, false);
        flush(&mut app, window);
        assert_eq!(fs::read(&manifest).unwrap(), last_save);
        assert!(previous_asset.is_file());

        fs::remove_dir(asset).unwrap();
        flush(&mut app, window);

        let saved = read_manifest(&directory.0);
        assert_eq!(saved.items.len(), 1);
        assert_eq!(saved.items[0].id, id);
        assert!(previous_asset.is_file());
    }

    #[test]
    fn deleting_the_last_instance_keeps_the_shared_image_file() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let pixel = [150, 20, 30, 255];
        let back_id = add_image(&mut app, 0.0, pixel);
        let front_id = add_image(&mut app, 1.0, pixel);
        let other_id = add_image(&mut app, 2.0, [10, 20, 30, 255]);
        set_image_x(&mut app, other_id, 200.0);
        flush(&mut app, window);

        let image_path = |app: &App, entity| {
            directory
                .0
                .join(&board_image(app, entity).media().unwrap().path)
        };
        let shared = image_path(&app, back_id);
        let other_file = image_path(&app, other_id);
        assert_eq!(shared, image_path(&app, front_id));
        let shared_png = fs::read(&shared).unwrap();

        point_at(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        button(&mut app, window, ButtonState::Released);
        press_key(&mut app, window, KeyCode::Backspace, false);
        app.update();
        assert!(
            app.world()
                .resource::<BoardImages>()
                .get(front_id)
                .is_none()
        );
        assert!(app.world().resource::<BoardImages>().get(back_id).is_some());
        assert!(shared.is_file());

        button(&mut app, window, ButtonState::Pressed);
        button(&mut app, window, ButtonState::Released);
        press_key(&mut app, window, KeyCode::Backspace, true);
        app.update();
        assert!(app.world().resource::<BoardImages>().get(back_id).is_some());

        press_key(&mut app, window, KeyCode::Delete, false);
        flush(&mut app, window);
        assert!(app.world().resource::<BoardImages>().get(back_id).is_none());
        assert_eq!(fs::read(&shared).unwrap(), shared_png);
        assert!(other_file.is_file());

        queue_history_key(&mut app, window, HistoryStep::Undo);
        flush(&mut app, window);
        let saved = read_manifest(&directory.0);
        assert_eq!(
            saved.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [back_id, other_id]
        );

        queue_history_key(&mut app, window, HistoryStep::Redo);
        flush(&mut app, window);
        assert_eq!(fs::read(&shared).unwrap(), shared_png);
        drop(app);

        let saved = read_manifest(&directory.0);
        assert_eq!(saved.items.len(), 1);
        assert_eq!(saved.items[0].id, other_id);
    }

    #[test]
    fn deleting_an_image_during_autosave_is_flushed_on_close() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let image = add_image(&mut app, 0.0, [255, 0, 0, 255]);
        let asset = directory
            .0
            .join(&board_image(&app, image).media().unwrap().path);
        app.update();
        assert!(app.world().resource::<BoardStorage>().saving);

        point_at(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        press_key(&mut app, window, KeyCode::Delete, false);
        flush(&mut app, window);

        assert!(read_manifest(&directory.0).items.is_empty());
        assert!(asset.is_file());
        assert!(!app.world().resource::<BoardStorage>().saving);
    }

    #[test]
    fn reopening_ignores_pending_file_deletions_from_older_saves() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let image = add_image(&mut app, 0.0, [255, 0, 0, 255]);
        flush(&mut app, window);
        let asset = board_image(&app, image).media().unwrap().path.clone();
        drop(app);
        let legacy_document = serde_json::json!({
            "format_version": 1,
            "items": [],
            "pending_image_deletions": [&asset],
        });
        let manifest = directory.0.join("board.json");
        fs::write(&manifest, legacy_document.to_string()).unwrap();
        let asset = directory.0.join(asset);
        let png = fs::read(&asset).unwrap();

        let (mut restored, window) = test_app(&directory.0);
        assert!(restored.world().contains_resource::<BoardStorage>());
        let world = restored.world_mut();
        assert_eq!(world.query::<&BoardImage>().iter(world).count(), 0);
        assert_eq!(fs::read(&asset).unwrap(), png);

        add_image(&mut restored, 0.0, [0, 0, 255, 255]);
        flush(&mut restored, window);
        assert_eq!(fs::read(&asset).unwrap(), png);
        assert!(
            !fs::read_to_string(manifest)
                .unwrap()
                .contains("pending_image_deletions")
        );
    }

    #[test]
    fn leaves_an_unsupported_board_untouched() {
        let directory = TestDirectory::new();
        let manifest = directory.0.join("board.json");
        let unsupported = br#"{"format_version":2,"items":[]}"#;
        fs::write(&manifest, unsupported).unwrap();

        let (mut app, _) = test_app(&directory.0);
        assert!(!app.world().contains_resource::<BoardStorage>());
        add_image(&mut app, 0.0, [0, 0, 0, 255]);
        app.update();

        assert_eq!(fs::read(manifest).unwrap(), unsupported);
    }

    #[test]
    fn allows_only_one_writer_to_open_the_same_board_directory() {
        let directory = TestDirectory::new();
        let first = BoardDirectory::open(directory.0.clone()).unwrap();
        assert!(BoardDirectory::open(directory.0.clone()).is_err());
        drop(first);
        assert!(BoardDirectory::open(directory.0.clone()).is_ok());
    }
}
