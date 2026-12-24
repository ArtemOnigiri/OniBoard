mod clipboard_gif;
mod gif;
mod mipmaps;
mod video_choice;

use std::{
    fs, io,
    path::{Path, PathBuf},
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
    window::{FileDragAndDrop, PrimaryWindow, WindowCloseRequested},
    winit::EventLoopProxyWrapper,
};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage, imageops};
use uuid::Uuid;

#[cfg(test)]
pub(super) use gif::test_gif;
pub(super) use gif::{GifAnimation, read_gif_bytes};
use video_choice::VideoChoices;

use super::{
    CanvasCamera,
    board_images::{
        BoardImages, ImageAsset, ImageContent, ImageGeometry, ImageLayers, ImageSnapshot,
    },
    history::{ImageEdit, ImageHistory},
    image_editing::EditImages,
    model::{MODEL_DISPLAY_SIZE, MODELS, ModelFile, model_extension, read_model},
    video::{AUDIO, MediaPlayback, MediaPreview, VIDEOS, clip_extension},
    window_waker,
    youtube::{self, FetchedVideo, YouTubeLink, YouTubeVideo},
};

pub(super) struct ImageImportPlugin;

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

pub(super) enum ImagePixels {
    Static {
        original: Image,
        thumbnail: Option<Image>,
        prepared_preview: Option<Image>,
    },
    Gif {
        bytes: Vec<u8>,
        animation: Arc<GifAnimation>,
    },
    Clip(MediaPreview),
    Model(Arc<ModelFile>),
}

pub(super) enum PreviewPixels {
    Static(Image, bool),
    Gif(Arc<GifAnimation>),
    Clip(MediaPreview),
    Model(Arc<ModelFile>),
}

impl ImagePixels {
    fn size(&self) -> UVec2 {
        match self {
            Self::Static { original, .. } => original.size(),
            Self::Gif { animation, .. } => animation.size(),
            Self::Clip(preview) => preview.poster.size(),
            Self::Model(_) => MODEL_DISPLAY_SIZE,
        }
    }

    pub(super) fn take_prepared_preview(&mut self) -> Option<PreviewPixels> {
        match self {
            Self::Static {
                thumbnail,
                prepared_preview,
                ..
            } => Some(PreviewPixels::Static(
                prepared_preview.take()?,
                thumbnail.is_some(),
            )),
            Self::Gif { animation, .. } => Some(PreviewPixels::Gif(Arc::clone(animation))),
            Self::Clip(preview) => Some(PreviewPixels::Clip(preview.clone())),
            Self::Model(file) => Some(PreviewPixels::Model(Arc::clone(file))),
        }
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
            pixels: ImagePixels::Static {
                original: image,
                thumbnail,
                prepared_preview: Some(texture),
            },
        })
    }

    pub(super) fn gif(bytes: Vec<u8>, max_size: u32) -> image::ImageResult<Self> {
        let animation = Arc::new(GifAnimation::decode(&bytes, max_size)?);
        let hash = blake3::hash(&bytes);
        Ok(Self {
            asset: format!("{ORIGINALS}/{hash}.gif"),
            pixels: ImagePixels::Gif { bytes, animation },
        })
    }

    pub(super) fn clip(path: &Path, extension: &str, max_size: u32) -> io::Result<Self> {
        let preview = MediaPreview::import(path, extension, max_size)?;
        let folder = if preview.clip.audio_only() {
            AUDIO
        } else {
            VIDEOS
        };
        Ok(Self {
            asset: format!("{folder}/{}.{extension}", Uuid::new_v4()),
            pixels: ImagePixels::Clip(preview),
        })
    }

    pub(super) fn model(path: &Path, extension: &str) -> io::Result<Self> {
        let bytes = read_model(path, extension)?;
        // Identical files share one asset, as with images.
        let hash = blake3::hash(&bytes);
        Ok(Self {
            asset: format!("{MODELS}/{hash}.{extension}"),
            pixels: ImagePixels::Model(Arc::new(ModelFile::imported(bytes))),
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

impl Plugin for ImageImportPlugin {
    fn build(&self, app: &mut App) {
        video_choice::build(app);
        app.add_systems(Startup, start_image_import_worker)
            .add_systems(
                Update,
                (
                    request_paste,
                    import_dropped_files,
                    place_images.in_set(PlaceImages),
                )
                    .chain()
                    .after(EditImages),
            );
    }
}

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct PlaceImages;

#[derive(Message)]
pub(super) struct PasteImage(pub Vec2);

#[derive(Resource)]
struct ImageImportWorker {
    requests: mpsc::Sender<(ImagePlacement, ImageSource)>,
    results: Mutex<mpsc::Receiver<Option<PreparedPlacement>>>,
    pending: usize,
    max_size: u32,
}

impl ImageImportWorker {
    fn submit(&mut self, position: ImagePlacement, source: ImageSource) {
        if self.requests.send((position, source)).is_ok() {
            self.pending += 1;
        } else {
            error!("Image import worker stopped");
        }
    }
}

enum ImageSource {
    Clipboard(Image),
    ClipboardGif(Vec<u8>),
    File(PathBuf),
    YouTube(YouTubeLink),
}

impl ImageSource {
    fn prepare(self, position: ImagePlacement, max_size: u32) -> Option<PreparedPlacement> {
        if let Self::YouTube(link) = self {
            let video = FetchedVideo::fetch(link, max_size)?;
            return Some(PreparedPlacement {
                position,
                image: video.image,
                video: Some((video.link, video.title)),
                silent_video: false,
            });
        }
        let image = match self {
            Self::Clipboard(image) => PreparedImage::new(image),
            Self::ClipboardGif(bytes) => PreparedImage::gif(bytes, max_size)
                .inspect_err(|error| warn!("Could not paste GIF: {error}"))
                .ok(),
            Self::File(path) => {
                if let Some(extension) = clip_extension(&path) {
                    PreparedImage::clip(&path, extension, max_size)
                        .inspect_err(|error| {
                            warn!("Could not import media {}: {error}", path.display())
                        })
                        .ok()
                } else if let Some(extension) = model_extension(&path) {
                    PreparedImage::model(&path, extension)
                        .inspect_err(|error| {
                            warn!("Could not import model {}: {error}", path.display())
                        })
                        .ok()
                } else {
                    read_file_image(&path, max_size)
                        .inspect_err(|error| {
                            warn!("Could not import image {}: {error}", path.display())
                        })
                        .ok()
                        .flatten()
                }
            }
            Self::YouTube(_) => unreachable!("handled above"),
        }?;
        // Only a video without sound may be shown as a GIF.
        let silent_video = matches!(&image.pixels, ImagePixels::Clip(preview) if !preview.clip.audio_only() && !preview.clip.has_sound());
        Some(PreparedPlacement {
            position,
            image,
            video: None,
            silent_video,
        })
    }
}

fn read_file_image(path: &Path, max_size: u32) -> image::ImageResult<Option<PreparedImage>> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Expected a regular file").into());
    }

    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    if reader.format() == Some(ImageFormat::Gif) {
        let bytes = read_gif_bytes(reader.into_inner())?;
        return PreparedImage::gif(bytes, max_size).map(Some);
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_size);
    limits.max_image_height = Some(max_size);
    reader.limits(limits.clone());

    let mut decoder = reader.into_decoder()?;
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let orientation = decoder.orientation()?;
    let mut pixels = DynamicImage::from_decoder(decoder)?;
    pixels.apply_orientation(orientation);
    Ok(PreparedImage::new(image_from_rgba(pixels.into_rgba8())))
}

#[derive(Clone, Copy)]
struct ImagePlacement {
    viewport: Vec2,
    cursor: Vec2,
    center: Vec2,
    scale: f32,
}

struct PreparedPlacement {
    position: ImagePlacement,
    image: PreparedImage,
    /// The link and title of a YouTube video whose preview `image` is.
    video: Option<(YouTubeLink, Arc<str>)>,
    /// A video file without sound, inserted as a video or a GIF as the user chooses.
    silent_video: bool,
}

fn start_image_import_worker(
    mut commands: Commands,
    device: Option<Res<RenderDevice>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
) {
    let Some(device) = device else { return };
    let max_size = device.limits().max_texture_dimension_2d;
    let wake = window_waker(proxy.as_deref());
    let (requests, jobs) = mpsc::channel::<(ImagePlacement, ImageSource)>();
    let (results, responses) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("board-image-import".into())
        .spawn(move || {
            for (position, source) in jobs {
                if results.send(source.prepare(position, max_size)).is_err() {
                    break;
                }
                wake();
            }
        });
    match thread {
        Ok(_) => commands.insert_resource(ImageImportWorker {
            requests,
            results: Mutex::new(responses),
            pending: 0,
            max_size,
        }),
        Err(error) => error!("Could not start image import worker: {error}"),
    }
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

fn image_placement(
    window: &Window,
    camera: (&Transform, &Projection),
    cursor: Vec2,
) -> Option<ImagePlacement> {
    let (camera_transform, Projection::Orthographic(projection)) = camera else {
        return None;
    };
    let viewport = window.size();
    if viewport.min_element() <= 0.0 {
        return None;
    }
    Some(ImagePlacement {
        viewport,
        cursor,
        center: camera_transform.translation.truncate(),
        scale: projection.scale,
    })
}

fn request_paste(
    mut requests: MessageReader<PasteImage>,
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    worker: Option<ResMut<ImageImportWorker>>,
    mut clipboard: ResMut<Clipboard>,
) {
    let Some(mut worker) = worker else { return };
    for request in requests.read() {
        let Some(position) = image_placement(&window, *camera, request.0) else {
            continue;
        };
        if let Some(bytes) = clipboard_gif::read_data() {
            worker.submit(position, ImageSource::ClipboardGif(bytes));
            continue;
        }
        let files = clipboard_gif::read_files();
        if !files.is_empty() {
            for path in files {
                worker.submit(position, ImageSource::File(path));
            }
            continue;
        }
        // Bevy's text editing systems also use the Clipboard resource.
        if let Some(Ok(text)) = clipboard.fetch_text().poll_result()
            && let Some(link) = YouTubeLink::parse(&text)
        {
            worker.submit(position, ImageSource::YouTube(link));
            continue;
        }
        if let Some(image) = read_clipboard_image(&mut clipboard, worker.max_size) {
            worker.submit(position, ImageSource::Clipboard(image));
        }
    }
}

fn import_dropped_files(
    mut drops: MessageReader<FileDragAndDrop>,
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    worker: Option<ResMut<ImageImportWorker>>,
    menu: Option<Res<super::settings_menu::SettingsMenu>>,
) {
    if menu.is_some_and(|menu| menu.blocks_board_input()) {
        drops.clear();
        return;
    }
    let (window_entity, window) = *window;
    let Some(mut worker) = worker else { return };
    // File-drop events carry no cursor coordinates, and the cursor may be stale during a drag.
    let Some(position) = image_placement(window, *camera, Vec2::ZERO) else {
        return;
    };
    for drop in drops.read() {
        if let FileDragAndDrop::DroppedFile { window, path_buf } = drop
            && *window == window_entity
        {
            worker.submit(position, ImageSource::File(path_buf.clone()));
        }
    }
}

fn place_images(
    worker: Option<ResMut<ImageImportWorker>>,
    mut images: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut history: ResMut<ImageHistory>,
    mut choices: ResMut<VideoChoices>,
    mut closing: MessageReader<WindowCloseRequested>,
    mut exiting: MessageReader<AppExit>,
) {
    let closing = closing.read().count() > 0;
    let exiting = exiting.read().count() > 0;
    let Some(mut worker) = worker else { return };
    while worker.pending > 0 {
        let results = worker.results.get_mut().unwrap();
        let result = if closing || exiting {
            results.recv().map_err(|_| mpsc::TryRecvError::Disconnected)
        } else {
            results.try_recv()
        };
        match result {
            Ok(image) => {
                worker.pending -= 1;
                if let Some(image) = image {
                    if image.silent_video && !(closing || exiting) {
                        choices.push(image);
                    } else {
                        image.insert(false, &mut images, &mut layers, &mut history);
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                worker.pending = 0;
                error!("Image import worker stopped before finishing all requests");
            }
        }
    }
    // Silent videos still waiting for a choice are kept as videos.
    if closing || exiting {
        for video in choices.take_all() {
            video.insert(false, &mut images, &mut layers, &mut history);
        }
    }
}

impl PreparedPlacement {
    /// Adds the item to the board; a `looping` video plays like a GIF.
    fn insert(
        self,
        looping: bool,
        images: &mut BoardImages,
        layers: &mut ImageLayers,
        history: &mut ImageHistory,
    ) {
        let ImagePlacement {
            viewport,
            cursor,
            center,
            scale,
        } = self.position;
        // Videos from links are cards of one size whatever their preview's resolution.
        let pixels = if self.video.is_some() {
            youtube::CARD_SIZE
        } else {
            self.image.pixels.size().as_vec2()
        };
        if pixels.min_element() <= 0.0 {
            return;
        }
        let fit = (viewport * 0.75 / pixels).min_element().min(1.0);
        let display_size = pixels * fit * super::NEW_ITEM_SCALE;
        let max_offset = (viewport - display_size) * 0.5;
        let position = center + cursor.clamp(-max_offset, max_offset) * scale;
        let asset = self.image.into_asset();
        let content = match self.video {
            Some((link, title)) => {
                ImageContent::YouTube(Arc::new(YouTubeVideo { asset, link, title }))
            }
            None => ImageContent::Media(asset),
        };
        let snapshot = ImageSnapshot {
            id: Uuid::new_v4(),
            content,
            playback: MediaPlayback {
                looping,
                ..default()
            },
            orbit: Default::default(),
            code_hidden: false,
            geometry: ImageGeometry {
                translation: position.extend(layers.next()),
                size: display_size * scale,
            },
        };
        images.insert(snapshot.clone());
        history.record(ImageEdit::Insert(vec![snapshot]));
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
        image_editing::{
            ImageEditingPlugin,
            tests::{queue_clipboard_key, queue_history_key},
        },
    };

    #[derive(Resource, Default)]
    struct TestClipboard(Option<ImageSource>);

    struct ImportFixture {
        requests: mpsc::Receiver<(ImagePlacement, ImageSource)>,
        results: mpsc::Sender<Option<PreparedPlacement>>,
    }

    impl ImportFixture {
        fn finish_import(&self) {
            let (position, source) = self.requests.try_recv().unwrap();
            self.results
                .send(source.prepare(position, u32::MAX))
                .unwrap();
        }
    }

    fn test_app(window: Window, transform: Transform, scale: f32) -> (App, ImportFixture) {
        let mut app = App::new();
        let (requests, jobs) = mpsc::channel();
        let (results, responses) = mpsc::channel();
        app.init_resource::<Assets<Image>>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .init_resource::<TestClipboard>()
            .init_resource::<VideoChoices>()
            .add_message::<FileDragAndDrop>()
            .add_message::<WindowEvent>()
            .add_message::<WindowCloseRequested>()
            .add_plugins((BoardImagesPlugin, ImageEditingPlugin))
            .insert_resource(ImageImportWorker {
                requests,
                results: Mutex::new(responses),
                pending: 0,
                max_size: u32::MAX,
            })
            .add_systems(
                Update,
                (
                    |mut requests: MessageReader<PasteImage>,
                     window: Single<&Window, With<PrimaryWindow>>,
                     camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
                     mut clipboard: ResMut<TestClipboard>,
                     mut worker: ResMut<ImageImportWorker>| {
                        for request in requests.read() {
                            if let (Some(position), Some(source)) = (
                                image_placement(&window, *camera, request.0),
                                clipboard.0.take(),
                            ) {
                                worker.submit(position, source);
                            }
                        }
                    },
                    import_dropped_files,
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
            ImportFixture {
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
        press_paste_source(app, ImageSource::Clipboard(image));
    }

    fn press_paste_source(app: &mut App, source: ImageSource) {
        app.world_mut().resource_mut::<TestClipboard>().0 = Some(source);
        let window = primary_window(app.world_mut());
        queue_clipboard_key(app, window, KeyCode::KeyV, true);
        app.update();
    }

    fn primary_window(world: &mut World) -> Entity {
        world
            .query_filtered::<Entity, With<PrimaryWindow>>()
            .single(world)
            .unwrap()
    }

    #[test]
    fn pastes_separate_images_and_retains_their_pixels() {
        let (mut app, paste) = test_app(Window::default(), Transform::IDENTITY, 1.0);
        let first_pixel = [255, 0, 0, 128];
        let second_pixel = [0, 255, 0, 255];
        app.world_mut().resource_mut::<TestClipboard>().0 =
            Some(ImageSource::Clipboard(image(1, 1, first_pixel)));
        let window = primary_window(app.world_mut());
        queue_clipboard_key(&mut app, window, KeyCode::KeyV, false);
        app.update();
        assert!(matches!(
            paste.requests.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        press_paste(&mut app, image(1, 1, first_pixel));
        assert_eq!(app.world().resource::<Assets<Image>>().len(), 0);
        paste.finish_import();
        app.update();
        assert_eq!(app.world().resource::<Assets<Image>>().len(), 1);

        press_paste(&mut app, image(1, 1, second_pixel));
        paste.finish_import();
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
    fn imports_a_dropped_image_file_at_the_center_of_the_current_view() {
        let mut window = Window::default();
        window.set_cursor_position(Some(Vec2::new(50.0, 50.0)));
        let (mut app, importer) = test_app(window, Transform::from_xyz(30.0, -15.0, 0.0), 0.5);
        let world = app.world_mut();
        let window = world
            .query_filtered::<Entity, With<PrimaryWindow>>()
            .single(world)
            .unwrap();
        let pixel = [30, 60, 120, 128];
        let path = std::env::temp_dir().join(format!("board-drop-test-{}.tmp", Uuid::new_v4()));
        RgbaImage::from_pixel(8, 4, image::Rgba(pixel))
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();

        world.write_message(FileDragAndDrop::HoveredFile {
            window,
            path_buf: path.clone(),
        });
        world.write_message(FileDragAndDrop::DroppedFile {
            window,
            path_buf: path.clone(),
        });
        app.update();
        importer.finish_import();
        fs::remove_file(path).unwrap();
        assert!(matches!(
            importer.requests.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        app.update();

        let world = app.world_mut();
        let (sprite, transform) = world
            .query::<(&Sprite, &Transform)>()
            .single(world)
            .unwrap();
        assert_eq!(sprite.custom_size, Some(Vec2::new(4.0, 2.0) / 3.0));
        assert_eq!(transform.translation, Vec3::new(30.0, -15.0, 0.0));
        let asset = world
            .resource::<Assets<Image>>()
            .get(&sprite.image)
            .unwrap();
        assert_eq!(&asset.data.as_ref().unwrap()[..4], &pixel);
    }

    #[test]
    fn dropped_and_pasted_audio_skip_the_silent_video_dialog() {
        let path = std::env::temp_dir().join(format!("board-audio-{}.MP3", Uuid::new_v4()));
        if !crate::canvas::video::write_test_audio(&path) {
            return;
        }
        let (mut app, importer) = test_app(Window::default(), Transform::IDENTITY, 1.0);
        let window = primary_window(app.world_mut());
        app.world_mut().write_message(FileDragAndDrop::DroppedFile {
            window,
            path_buf: path.clone(),
        });
        app.update();
        importer.finish_import();
        app.update();
        press_paste_source(&mut app, ImageSource::File(path.clone()));
        importer.finish_import();
        fs::remove_file(path).unwrap();
        app.update();

        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.iter().count(), 2);
        for item in board.iter() {
            assert!(item.has_playback_controls());
            let path = &item.media().unwrap().path;
            assert!(path.starts_with("assets/audio/") && path.ends_with(".mp3"));
            assert!(
                item.geometry
                    .size
                    .abs_diff_eq(Vec2::new(128.0, 88.0 / 3.0), 1e-4)
            );
        }
    }

    #[test]
    fn dropped_and_pasted_gifs_keep_the_animation_as_a_shared_asset() {
        let (mut app, importer) = test_app(Window::default(), Transform::IDENTITY, 1.0);
        let world = app.world_mut();
        let window = world
            .query_filtered::<Entity, With<PrimaryWindow>>()
            .single(world)
            .unwrap();
        let bytes = test_gif();
        let path = std::env::temp_dir().join(format!("board-gif-test-{}.tmp", Uuid::new_v4()));
        fs::write(&path, &bytes).unwrap();
        world.write_message(FileDragAndDrop::DroppedFile {
            window,
            path_buf: path.clone(),
        });
        app.update();
        importer.finish_import();
        fs::remove_file(path).unwrap();
        app.update();

        press_paste_source(&mut app, ImageSource::ClipboardGif(bytes));
        importer.finish_import();
        app.update();

        let world = app.world_mut();
        let mut sprites = world.query::<(&BoardImage, &Sprite)>();
        let mut sprites = sprites.iter(world);
        let (dropped, dropped_sprite) = sprites.next().unwrap();
        let (pasted, pasted_sprite) = sprites.next().unwrap();
        assert!(sprites.next().is_none());
        assert!(dropped.asset.ends_with(".gif"));
        assert_eq!(dropped.asset, pasted.asset);
        assert_eq!(dropped_sprite.image, pasted_sprite.image);
        assert_eq!(dropped_sprite.custom_size, Some(Vec2::new(2.0, 1.0) / 3.0));
        assert_eq!(pasted_sprite.custom_size, dropped_sprite.custom_size);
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
        paste.finish_import();
        app.update();

        let world = app.world_mut();
        let (sprite, transform) = world
            .query::<(&Sprite, &Transform)>()
            .single(world)
            .unwrap();
        assert_eq!(sprite.custom_size, Some(Vec2::new(100.0, 50.0)));
        assert_eq!(transform.translation, Vec3::new(180.0, 110.0, 0.0));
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
        paste.finish_import();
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
