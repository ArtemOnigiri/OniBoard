mod mipmaps;

use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::Duration,
};

use bevy::{
    asset::RenderAssetUsages,
    clipboard::{Clipboard, ClipboardError},
    prelude::*,
    render::{
        render_resource::{Extent3d, TextureDimension, TextureFormat},
        renderer::RenderDevice,
    },
    window::{PrimaryWindow, WindowCloseRequested},
    winit::EventLoopProxyWrapper,
};
use image::{RgbaImage, imageops};
use uuid::Uuid;

use super::{
    CanvasCamera, SHORTCUT_MODIFIERS,
    board_images::{BoardImages, ImageAsset, ImageGeometry, ImageSnapshot},
    cursor_offset,
    history::{ImageEdit, ImageHistory},
    image_editing::EditImages,
    window_waker,
};

pub(super) struct ImagePastePlugin;

pub(super) const ORIGINALS: &str = "assets/img";
pub(super) const THUMBNAILS: &str = "assets/thumb";
pub(super) const IMAGE_CACHE_KEEP_ALIVE: Duration = Duration::from_secs(5);
pub(super) type PendingImage = Arc<Mutex<Option<ImagePixels>>>;

#[derive(Clone, Component)]
pub(super) struct BoardImage {
    pub id: Uuid,
    pub asset: String,
    pub pending: Option<PendingImage>,
    pub thumbnail: Option<ImageThumbnail>,
}

#[derive(Clone)]
pub(super) struct ImageThumbnail {
    pub handle: Handle<Image>,
    pub size: UVec2,
}

pub(super) struct ImagePixels {
    pub original: Image,
    pub thumbnail: Option<Image>,
    pub prepared_preview: Option<Image>,
}

impl ImagePixels {
    pub(super) fn take_prepared_preview(&mut self) -> Option<(Image, bool)> {
        Some((self.prepared_preview.take()?, self.thumbnail.is_some()))
    }
}

pub(super) struct PreparedImage {
    asset: String,
    pixels: ImagePixels,
}

impl PreparedImage {
    pub(super) fn new(image: Image) -> Option<Self> {
        let mut hash = blake3::Hasher::new();
        hash.update(&image.width().to_le_bytes());
        hash.update(&image.height().to_le_bytes());
        hash.update(image.data.as_deref()?);
        let thumbnail = make_thumbnail(&image);
        let texture = render_texture(thumbnail.as_ref().unwrap_or(&image).clone());
        Some(Self {
            asset: format!("{ORIGINALS}/{}.png", hash.finalize()),
            pixels: ImagePixels {
                original: image,
                thumbnail,
                prepared_preview: Some(texture),
            },
        })
    }

    pub(super) fn into_asset(self) -> Arc<ImageAsset> {
        Arc::new(ImageAsset {
            path: self.asset,
            pending: Some(Arc::new(Mutex::new(Some(self.pixels)))),
        })
    }
}

pub(super) fn make_thumbnail(image: &Image) -> Option<Image> {
    let size = image.size();
    if size.max_element() <= 256 {
        return None;
    }
    let size = (size / 8).max(UVec2::ONE);
    let pixels = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(
        image.width(),
        image.height(),
        image.data.as_deref()?,
    )?;
    Some(image_from_rgba(imageops::resize(
        &pixels,
        size.x,
        size.y,
        imageops::FilterType::Triangle,
    )))
}

pub(super) fn image_from_rgba(pixels: RgbaImage) -> Image {
    Image::new(
        Extent3d {
            width: pixels.width(),
            height: pixels.height(),
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        pixels.into_raw(),
        TextureFormat::Rgba8UnormSrgb,
        RenderAssetUsages::default(),
    )
}

pub(super) fn render_texture(mut image: Image) -> Image {
    // Bevy's default image sampler interpolates between the uploaded mip levels.
    mipmaps::generate(&mut image);
    image.asset_usage = RenderAssetUsages::RENDER_WORLD;
    image
}

#[derive(Resource, Default)]
pub(super) struct ImageLayers(f32);

impl ImageLayers {
    pub(super) fn next(&mut self) -> f32 {
        let layer = self.0;
        self.0 = if layer < 100.0 {
            (layer + 0.01).min(100.0)
        } else {
            // Keep distinct depths on large boards while reserving space for selection overlays.
            layer.next_up().min(150.0)
        };
        layer
    }
}

impl Plugin for ImagePastePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ImageLayers>()
            .add_systems(Startup, start_paste_worker)
            .add_systems(
                Update,
                (
                    paste_position.pipe(request_paste).run_if(paste_requested),
                    place_images.in_set(PlaceImages),
                )
                    .chain()
                    .after(EditImages),
            );
    }
}

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct PlaceImages;

#[derive(Resource)]
struct PasteWorker {
    requests: mpsc::Sender<(PastePosition, Image)>,
    results: Mutex<mpsc::Receiver<Option<PreparedPaste>>>,
    pending: usize,
    max_size: u32,
}

impl PasteWorker {
    fn submit(&mut self, position: PastePosition, image: Image) {
        if self.requests.send((position, image)).is_ok() {
            self.pending += 1;
        } else {
            error!("Paste worker stopped");
        }
    }
}

struct PastePosition {
    viewport: Vec2,
    cursor: Vec2,
    center: Vec2,
    scale: f32,
}

struct PreparedPaste {
    position: PastePosition,
    image: PreparedImage,
}

fn start_paste_worker(
    mut commands: Commands,
    device: Option<Res<RenderDevice>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
) {
    let Some(device) = device else { return };
    let max_size = device.limits().max_texture_dimension_2d;
    let wake = window_waker(proxy.as_deref());
    let (requests, jobs) = mpsc::channel();
    let (results, responses) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("board-paste".into())
        .spawn(move || {
            for (position, image) in jobs {
                let paste =
                    PreparedImage::new(image).map(|image| PreparedPaste { position, image });
                if results.send(paste).is_err() {
                    break;
                }
                wake();
            }
        });
    match thread {
        Ok(_) => commands.insert_resource(PasteWorker {
            requests,
            results: Mutex::new(responses),
            pending: 0,
            max_size,
        }),
        Err(error) => error!("Could not start paste worker: {error}"),
    }
}

fn paste_requested(
    keyboard: Res<ButtonInput<KeyCode>>,
    window: Single<&Window, With<PrimaryWindow>>,
) -> bool {
    window.focused
        && keyboard.just_pressed(KeyCode::KeyV)
        && keyboard.any_pressed(SHORTCUT_MODIFIERS)
}

fn read_clipboard_image(clipboard: &mut Clipboard, max_size: u32) -> Option<Image> {
    let image = match clipboard.fetch_image() {
        Ok(image) => image,
        Err(ClipboardError::ContentNotAvailable) => return None,
        Err(error) => {
            warn!("Could not paste an image: {error}");
            return None;
        }
    };

    if image.size().max_element() > max_size {
        warn!("The clipboard image exceeds the maximum texture size");
        return None;
    }

    Some(image)
}

fn paste_position(
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
) -> Option<PastePosition> {
    let (camera_transform, Projection::Orthographic(projection)) = *camera else {
        return None;
    };
    let viewport = window.size();
    if viewport.min_element() <= 0.0 {
        return None;
    }
    Some(PastePosition {
        viewport,
        cursor: cursor_offset(&window),
        center: camera_transform.translation.truncate(),
        scale: projection.scale,
    })
}

fn request_paste(
    In(position): In<Option<PastePosition>>,
    worker: Option<ResMut<PasteWorker>>,
    mut clipboard: ResMut<Clipboard>,
) {
    let (Some(position), Some(mut worker)) = (position, worker) else {
        return;
    };
    // Bevy's text editing systems also use the Clipboard resource.
    if let Some(image) = read_clipboard_image(&mut clipboard, worker.max_size) {
        worker.submit(position, image);
    }
}

fn place_images(
    worker: Option<ResMut<PasteWorker>>,
    mut images: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut history: ResMut<ImageHistory>,
    mut closing: MessageReader<WindowCloseRequested>,
    mut exiting: MessageReader<AppExit>,
) {
    let Some(mut worker) = worker else { return };
    let closing = closing.read().count() > 0;
    let exiting = exiting.read().count() > 0;
    while worker.pending > 0 {
        let results = worker.results.get_mut().unwrap();
        let result = if closing || exiting {
            results.recv().map_err(|_| mpsc::TryRecvError::Disconnected)
        } else {
            results.try_recv()
        };
        match result {
            Ok(paste) => {
                worker.pending -= 1;
                if let Some(paste) = paste {
                    paste.insert(&mut images, &mut layers, &mut history);
                }
            }
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                worker.pending = 0;
                error!("Paste worker stopped before finishing the paste");
            }
        }
    }
}

impl PreparedPaste {
    fn insert(
        self,
        images: &mut BoardImages,
        layers: &mut ImageLayers,
        history: &mut ImageHistory,
    ) {
        let PastePosition {
            viewport,
            cursor,
            center,
            scale,
        } = self.position;
        let pixels = self.image.pixels.original.size_f32();
        if pixels.min_element() <= 0.0 {
            return;
        }
        let fit = (viewport * 0.75 / pixels).min_element().min(1.0);
        let display_size = pixels * fit;
        let max_offset = (viewport - display_size) * 0.5;
        let position = center + cursor.clamp(-max_offset, max_offset) * scale;
        let snapshot = ImageSnapshot {
            id: Uuid::new_v4(),
            asset: self.image.into_asset(),
            geometry: ImageGeometry {
                translation: position.extend(layers.next()),
                size: display_size * scale,
            },
        };
        images.insert(snapshot.clone());
        history.record(ImageEdit::Insert(snapshot));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        asset::RenderAssetUsages,
        render::render_resource::{Extent3d, TextureDimension, TextureFormat},
        window::WindowEvent,
    };

    use crate::canvas::{
        board_images::BoardImagesPlugin,
        history::HistoryStep,
        image_editing::{ImageEditingPlugin, tests::queue_history_key},
    };

    #[derive(Resource, Default)]
    struct TestClipboard(Option<Image>);

    struct PasteFixture {
        requests: mpsc::Receiver<(PastePosition, Image)>,
        results: mpsc::Sender<Option<PreparedPaste>>,
    }

    impl PasteFixture {
        fn finish_paste(&self) {
            let (position, image) = self.requests.try_recv().unwrap();
            let image = PreparedImage::new(image).unwrap();
            self.results
                .send(Some(PreparedPaste { position, image }))
                .unwrap();
        }
    }

    fn test_app(window: Window, transform: Transform, scale: f32) -> (App, PasteFixture) {
        let mut app = App::new();
        let (requests, jobs) = mpsc::channel();
        let (results, responses) = mpsc::channel();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .init_resource::<ImageLayers>()
            .init_resource::<ButtonInput<KeyCode>>()
            .init_resource::<TestClipboard>()
            .add_message::<WindowEvent>()
            .add_message::<WindowCloseRequested>()
            .add_plugins((BoardImagesPlugin, ImageEditingPlugin))
            .insert_resource(PasteWorker {
                requests,
                results: Mutex::new(responses),
                pending: 0,
                max_size: u32::MAX,
            })
            .add_systems(
                Update,
                (
                    paste_position
                        .pipe(
                            |In(position): In<Option<PastePosition>>,
                             mut clipboard: ResMut<TestClipboard>,
                             mut worker: ResMut<PasteWorker>| {
                                if let (Some(position), Some(image)) =
                                    (position, clipboard.0.take())
                                {
                                    worker.submit(position, image);
                                }
                            },
                        )
                        .run_if(paste_requested),
                    place_images.in_set(PlaceImages),
                )
                    .chain()
                    .after(EditImages),
            );
        app.world_mut().spawn((window, PrimaryWindow));
        app.world_mut().spawn((
            CanvasCamera,
            transform,
            Projection::Orthographic(OrthographicProjection {
                scale,
                ..OrthographicProjection::default_2d()
            }),
        ));
        (
            app,
            PasteFixture {
                requests: jobs,
                results,
            },
        )
    }

    fn image(width: u32, height: u32, pixel: [u8; 4]) -> Image {
        Image::new_fill(
            Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            &pixel,
            TextureFormat::Rgba8UnormSrgb,
            RenderAssetUsages::default(),
        )
    }

    fn press_paste(app: &mut App, image: Image) {
        app.world_mut().resource_mut::<TestClipboard>().0 = Some(image);
        let mut keyboard = app.world_mut().resource_mut::<ButtonInput<KeyCode>>();
        keyboard.release(KeyCode::KeyV);
        keyboard.press(SHORTCUT_MODIFIERS[0]);
        keyboard.press(KeyCode::KeyV);
        app.update();
        app.world_mut()
            .resource_mut::<ButtonInput<KeyCode>>()
            .clear();
    }

    #[test]
    fn pastes_separate_images_and_retains_their_pixels() {
        let (mut app, paste) = test_app(Window::default(), Transform::IDENTITY, 1.0);
        let first_pixel = [255, 0, 0, 128];
        let second_pixel = [0, 255, 0, 255];
        app.world_mut().resource_mut::<TestClipboard>().0 = Some(image(1, 1, first_pixel));
        app.world_mut()
            .resource_mut::<ButtonInput<KeyCode>>()
            .press(KeyCode::KeyV);
        app.update();
        assert!(matches!(
            paste.requests.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        press_paste(&mut app, image(1, 1, first_pixel));
        assert_eq!(app.world().resource::<Assets<Image>>().len(), 0);
        paste.finish_paste();
        app.update();
        assert_eq!(app.world().resource::<Assets<Image>>().len(), 1);

        press_paste(&mut app, image(1, 1, second_pixel));
        paste.finish_paste();
        app.update();

        let world = app.world_mut();
        let mut query = world.query::<(&Sprite, &Transform)>();
        let mut sprites: Vec<_> = query.iter(world).collect();
        sprites.sort_by(|a, b| a.1.translation.z.total_cmp(&b.1.translation.z));
        assert_eq!(sprites.len(), 2);
        assert!(sprites[0].1.translation.z < sprites[1].1.translation.z);

        let assets = world.resource::<Assets<Image>>();
        for ((sprite, _), expected_pixel) in sprites.into_iter().zip([first_pixel, second_pixel]) {
            assert_eq!(
                assets.get(&sprite.image).unwrap().data.as_deref(),
                Some(expected_pixel.as_slice())
            );
        }
    }

    #[test]
    fn fits_large_image_inside_the_view_at_the_current_zoom() {
        let mut window = Window {
            resolution: (800, 600).into(),
            ..default()
        };
        window.set_cursor_position(Some(Vec2::new(795.0, 20.0)));
        let (mut app, paste) = test_app(window, Transform::from_xyz(30.0, -15.0, 0.0), 0.5);

        press_paste(&mut app, image(1200, 600, [0, 0, 0, 255]));
        let world = app.world_mut();
        let mut camera = world.query_filtered::<&mut Transform, With<CanvasCamera>>();
        camera.single_mut(world).unwrap().translation.x += 200.0;
        paste.finish_paste();
        app.update();

        let world = app.world_mut();
        let (sprite, transform) = world
            .query::<(&Sprite, &Transform)>()
            .single(world)
            .unwrap();
        assert_eq!(sprite.custom_size, Some(Vec2::new(300.0, 150.0)));
        assert_eq!(transform.translation, Vec3::new(80.0, 60.0, 0.0));
        let thumbnail = world
            .resource::<Assets<Image>>()
            .get(&sprite.image)
            .unwrap();
        assert_eq!(thumbnail.texture_descriptor.mip_level_count, 8);
    }

    #[test]
    fn undoes_and_redoes_a_paste_with_its_original_texture_and_geometry() {
        let (mut app, paste) = test_app(Window::default(), Transform::IDENTITY, 1.0);
        let world = app.world_mut();
        let window = world
            .query_filtered::<Entity, With<PrimaryWindow>>()
            .single(world)
            .unwrap();
        let mut images = world.query::<(&BoardImage, &Sprite, &Transform)>();
        let pixel = [40, 50, 80, 128];
        press_paste(&mut app, image(40, 30, pixel));
        paste.finish_paste();
        app.update();
        let (item, sprite, transform) = images.single(app.world()).unwrap();
        let original = (item.id, sprite.custom_size, *transform);

        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        assert_eq!(images.iter(app.world()).count(), 0);

        queue_history_key(&mut app, window, HistoryStep::Redo);
        app.update();
        let (item, sprite, transform) = images.single(app.world()).unwrap();
        assert_eq!((item.id, sprite.custom_size, *transform), original);
        let asset = app
            .world()
            .resource::<Assets<Image>>()
            .get(&sprite.image)
            .unwrap();
        assert_eq!(&asset.data.as_ref().unwrap()[..4], &pixel);
    }
}
