mod store;

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
};

use bevy::{
    asset::RenderAssetUsages,
    prelude::*,
    render::{
        render_resource::{Extent3d, TextureDimension, TextureFormat},
        renderer::RenderDevice,
    },
    window::{PrimaryWindow, WindowCloseRequested},
    winit::EventLoopProxyWrapper,
};
use directories::BaseDirs;

use super::{
    image_editing::ImageSelection,
    images::{BoardImage, ImageLayers, split_image},
    window_waker,
};
use store::{BoardDirectory, BoardDocument, BoardItem, ItemContent, Result};

pub(super) struct BoardPersistencePlugin;

impl Plugin for BoardPersistencePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<BoardPath>()
            .add_systems(Startup, load_board)
            .add_systems(PostUpdate, autosave_board);
    }
}

#[derive(Resource)]
struct BoardPath(Option<PathBuf>);

impl Default for BoardPath {
    fn default() -> Self {
        Self(BaseDirs::new().map(|dirs| {
            dirs.config_dir()
                .join("board")
                .join("save")
                .join("default.board")
        }))
    }
}

#[derive(Resource)]
struct BoardStorage {
    root: PathBuf,
    jobs: Option<mpsc::Sender<BoardSnapshot>>,
    results: Mutex<mpsc::Receiver<Result<()>>>,
    thread: Option<JoinHandle<()>>,
    saving: bool,
    dirty: bool,
    was_dragging: bool,
}

struct BoardSnapshot {
    document: BoardDocument,
    images: HashMap<String, Arc<Image>>,
}

impl BoardStorage {
    fn start(
        directory: BoardDirectory,
        mut saved: BoardDocument,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let root = directory.root.clone();
        let (jobs, work) = mpsc::channel();
        let (results, responses) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("board-save".into())
            .spawn(move || {
                for snapshot in work {
                    let result = write_board(&directory, &mut saved, snapshot);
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
            saving: false,
            dirty: false,
            was_dragging: false,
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
    path: Res<BoardPath>,
    device: Option<Res<RenderDevice>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
    mut images: ResMut<Assets<Image>>,
    mut layers: ResMut<ImageLayers>,
    mut window: Query<&mut Window, With<PrimaryWindow>>,
) {
    let open = || -> Result<_> {
        let path = path
            .0
            .clone()
            .ok_or_else(|| io::Error::other("user configuration directory unavailable"))?;
        let directory = BoardDirectory::open(path)?;
        let max_size = device
            .as_ref()
            .map_or(8192, |device| device.limits().max_texture_dimension_2d);
        let (document, textures) = read_board(&directory, max_size)?;
        Ok((directory, document, textures))
    };
    let (directory, document, textures) = match open() {
        Ok(board) => board,
        Err(error) => {
            error!("Could not open board at {:?}: {error}", path.0);
            set_title(&mut window, "Board — autosave unavailable");
            return;
        }
    };

    let textures: HashMap<_, _> = textures
        .into_iter()
        .map(|(path, image)| {
            let (source, texture) = split_image(image);
            (path, (source, images.add(texture)))
        })
        .collect();
    for item in &document.items {
        let ItemContent::Image { asset } = &item.content;
        let (source, texture) = &textures[asset];
        let sprite = Sprite {
            custom_size: Some(Vec2::new(item.width, item.height)),
            ..Sprite::from_image(texture.clone())
        };
        commands.spawn((
            BoardImage {
                id: item.id,
                asset: asset.clone(),
                source: Arc::clone(source),
            },
            sprite,
            Transform::from_xyz(item.x, item.y, layers.next()),
        ));
    }

    info!("Board saves to {}", directory.root.display());
    match BoardStorage::start(directory, document, window_waker(proxy.as_deref())) {
        Ok(storage) => commands.insert_resource(storage),
        Err(error) => {
            error!("Could not start save worker: {error}");
            set_title(&mut window, "Board — autosave unavailable");
        }
    }
}

fn read_board(
    directory: &BoardDirectory,
    max_size: u32,
) -> Result<(BoardDocument, HashMap<String, Image>)> {
    let Some(document) = directory.read_document()? else {
        let document = BoardDocument::new(Vec::new());
        directory.write_document(&document)?;
        return Ok((document, HashMap::new()));
    };

    // Decode every referenced asset before publishing any part of the restored board.
    let mut textures = HashMap::new();
    for item in &document.items {
        let ItemContent::Image { asset } = &item.content;
        if !textures.contains_key(asset) {
            let pixels = directory.read_image(asset, max_size)?;
            let size = Extent3d {
                width: pixels.width(),
                height: pixels.height(),
                depth_or_array_layers: 1,
            };
            let image = Image::new(
                size,
                TextureDimension::D2,
                pixels.into_raw(),
                TextureFormat::Rgba8UnormSrgb,
                RenderAssetUsages::default(),
            );
            textures.insert(asset.clone(), image);
        }
    }
    Ok((document, textures))
}

type ChangedImages<'w, 's> = Query<
    'w,
    's,
    (),
    (
        With<BoardImage>,
        Or<(Changed<BoardImage>, Changed<Transform>, Changed<Sprite>)>,
    ),
>;

fn autosave_board(
    storage: Option<ResMut<BoardStorage>>,
    selection: Res<ImageSelection>,
    objects: Query<(&BoardImage, &Transform, &Sprite)>,
    changed: ChangedImages,
    mut removed: RemovedComponents<BoardImage>,
    mut closing: MessageReader<WindowCloseRequested>,
    mut exiting: MessageReader<AppExit>,
    mut window: Query<&mut Window, With<PrimaryWindow>>,
) {
    let Some(mut storage) = storage else { return };
    let removed = removed.read().count() > 0;
    let edited = !changed.is_empty() || removed;
    let closing = closing.read().count() > 0;
    let exiting = exiting.read().count() > 0;
    let flush = closing || exiting;
    let dragging = selection.is_dragging();
    let finished_drag = std::mem::replace(&mut storage.was_dragging, dragging) && !dragging;
    storage.dirty |= edited;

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

    let submitted =
        board_snapshot(objects.iter().collect()).and_then(|snapshot| storage.submit(snapshot));
    if let Err(error) = submitted {
        report_save(Err(error), &storage.root, &mut window);
    } else if flush && let Some(result) = storage.completed_save(true) {
        report_save(result, &storage.root, &mut window);
    }
}

fn board_snapshot(mut objects: Vec<(&BoardImage, &Transform, &Sprite)>) -> Result<BoardSnapshot> {
    objects.sort_by(|left, right| {
        left.1
            .translation
            .z
            .total_cmp(&right.1.translation.z)
            .then(left.0.id.cmp(&right.0.id))
    });
    let mut items = Vec::with_capacity(objects.len());
    let mut images = HashMap::new();
    for (object, transform, sprite) in objects {
        let size = sprite
            .custom_size
            .ok_or_else(|| io::Error::other("board image size unavailable"))?;
        items.push(BoardItem {
            id: object.id,
            x: transform.translation.x,
            y: transform.translation.y,
            width: size.x,
            height: size.y,
            content: ItemContent::Image {
                asset: object.asset.clone(),
            },
        });
        images
            .entry(object.asset.clone())
            .or_insert_with(|| Arc::clone(&object.source));
    }
    Ok(BoardSnapshot {
        document: BoardDocument::new(items),
        images,
    })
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
    for (path, image) in images {
        directory.write_image(&path, &image)?;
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
    use std::{env, fs, path::Path};

    use bevy::{
        input::{
            ButtonState,
            keyboard::{Key, KeyboardInput},
            mouse::MouseButtonInput,
        },
        window::{CursorMoved, WindowEvent},
    };
    use uuid::Uuid;

    use super::*;
    use crate::canvas::{
        CanvasCamera,
        history::HistoryStep,
        image_editing::{ImageEditingPlugin, tests::queue_history_key},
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
        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .init_resource::<ImageLayers>()
            .insert_resource(BoardPath(Some(root.to_owned())))
            .add_message::<WindowEvent>()
            .add_message::<WindowCloseRequested>()
            .add_plugins((ImageEditingPlugin, BoardPersistencePlugin));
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
        app.world_mut().spawn((Camera2d, CanvasCamera));
        app.update();
        (app, window)
    }

    fn add_image(app: &mut App, depth: f32, pixel: [u8; 4]) -> (Entity, Uuid) {
        let image = Image::new(
            Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            pixel.to_vec(),
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        );
        let (object, image) = BoardImage::prepare(image).unwrap();
        let id = object.id;
        let image = app.world_mut().resource_mut::<Assets<Image>>().add(image);
        let entity = app
            .world_mut()
            .spawn((
                object,
                Sprite {
                    custom_size: Some(Vec2::new(120.0, 80.0)),
                    ..Sprite::from_image(image)
                },
                Transform::from_xyz(0.0, 0.0, depth),
            ))
            .id();
        (entity, id)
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

    #[test]
    fn restores_saved_geometry_order_and_transparent_pixels_with_shared_media() {
        let directory = TestDirectory::new();
        let (mut app, window) = test_app(&directory.0);
        let pixel = [255, 30, 80, 128];
        let (front, front_id) = add_image(&mut app, 1.0, pixel);
        let (_, back_id) = add_image(&mut app, 0.0, pixel);
        let texture = app.world().get::<Sprite>(front).unwrap().image.clone();
        app.world_mut()
            .resource_mut::<Assets<Image>>()
            .get_mut(&texture)
            .unwrap()
            .data
            .take();
        flush(&mut app, window);

        let manifest = directory.0.join("board.json");
        let before_move = fs::read(&manifest).unwrap();
        assert_eq!(fs::read_dir(directory.0.join("assets")).unwrap().count(), 1);

        point_at(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 450.0, 320.0);
        app.update();

        assert_eq!(
            app.world()
                .get::<Transform>(front)
                .unwrap()
                .translation
                .truncate(),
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
        let (previous, _) = add_image(&mut app, 0.0, [255, 0, 0, 255]);
        flush(&mut app, window);
        let last_save = fs::read(&manifest).unwrap();
        let previous_asset = directory
            .0
            .join(&app.world().get::<BoardImage>(previous).unwrap().asset);

        let (image, id) = add_image(&mut app, 0.0, [0, 0, 0, 255]);
        app.world_mut()
            .get_mut::<Transform>(image)
            .unwrap()
            .translation
            .x = 200.0;
        let asset = directory
            .0
            .join(&app.world().get::<BoardImage>(image).unwrap().asset);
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
        let (back, back_id) = add_image(&mut app, 0.0, pixel);
        let (front, _) = add_image(&mut app, 1.0, pixel);
        let (other, other_id) = add_image(&mut app, 2.0, [10, 20, 30, 255]);
        app.world_mut()
            .get_mut::<Transform>(other)
            .unwrap()
            .translation
            .x = 200.0;
        flush(&mut app, window);

        let image_path = |app: &App, entity| {
            directory
                .0
                .join(&app.world().get::<BoardImage>(entity).unwrap().asset)
        };
        let shared = image_path(&app, back);
        let other_file = image_path(&app, other);
        assert_eq!(shared, image_path(&app, front));
        let shared_png = fs::read(&shared).unwrap();

        point_at(&mut app, window, 400.0, 300.0);
        button(&mut app, window, ButtonState::Pressed);
        button(&mut app, window, ButtonState::Released);
        press_key(&mut app, window, KeyCode::Backspace, false);
        app.update();
        assert!(app.world().get_entity(front).is_err());
        assert!(app.world().get_entity(back).is_ok());
        assert!(shared.is_file());

        button(&mut app, window, ButtonState::Pressed);
        button(&mut app, window, ButtonState::Released);
        press_key(&mut app, window, KeyCode::Backspace, true);
        app.update();
        assert!(app.world().get_entity(back).is_ok());

        press_key(&mut app, window, KeyCode::Delete, false);
        flush(&mut app, window);
        assert!(app.world().get_entity(back).is_err());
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
        let (image, _) = add_image(&mut app, 0.0, [255, 0, 0, 255]);
        let asset = directory
            .0
            .join(&app.world().get::<BoardImage>(image).unwrap().asset);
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
        let (image, _) = add_image(&mut app, 0.0, [255, 0, 0, 255]);
        flush(&mut app, window);
        let asset = app.world().get::<BoardImage>(image).unwrap().asset.clone();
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
