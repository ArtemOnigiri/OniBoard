use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use bevy::{prelude::Image, render::render_resource::TextureFormat};
use image::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::super::images::{
    GifAnimation, ORIGINALS, PreviewPixels, THUMBNAILS, image_from_rgba, make_thumbnail,
    read_gif_bytes, render_texture,
};
use super::super::model::{MODELS, ModelFile, ModelOrbit, is_model, model_extension};
use super::super::video::{
    AUDIO, MediaPlayback, MediaPreview, VIDEOS, audio_extension, is_audio, is_clip, video_extension,
};
use super::super::youtube::YouTubeLink;

const FORMAT_VERSION: u32 = 1;
const MANIFEST: &str = "board.json";

pub(super) type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct BoardDocument {
    format_version: u32,
    pub items: Vec<BoardItem>,
}

impl BoardDocument {
    pub(super) fn new(items: Vec<BoardItem>) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            items,
        }
    }

    fn validate(&self) -> Result<()> {
        if self.format_version != FORMAT_VERSION {
            return Err(
                invalid(format!("unsupported board version {}", self.format_version)).into(),
            );
        }

        let mut ids = HashSet::with_capacity(self.items.len());
        for item in &self.items {
            if !ids.insert(item.id) {
                return Err(invalid(format!("duplicate board item ID: {}", item.id)).into());
            }
            if !item.x.is_finite()
                || !item.y.is_finite()
                || !item.width.is_finite()
                || !item.height.is_finite()
                || item.width <= 0.0
                || item.height <= 0.0
            {
                return Err(invalid(format!("invalid geometry for item {}", item.id)).into());
            }
            match &item.content {
                ItemContent::Image { asset } => {
                    original_name(asset)?;
                }
                ItemContent::YouTube {
                    asset,
                    video,
                    start,
                    ..
                } => {
                    original_name(asset)?;
                    let link = YouTubeLink {
                        id: video.clone(),
                        start: start.clone(),
                    };
                    if !link.is_valid() {
                        return Err(invalid(format!("invalid YouTube video {}", item.id)).into());
                    }
                }
                ItemContent::Video { asset, .. } => {
                    clip_name(asset, false)?;
                }
                ItemContent::Audio { asset, .. } => {
                    clip_name(asset, true)?;
                }
                ItemContent::Model { asset, .. } => {
                    model_name(asset)?;
                }
                ItemContent::Shader { .. } => {}
                ItemContent::Text { font_size, .. } => {
                    if !font_size.is_finite() || *font_size <= 0.0 {
                        return Err(invalid(format!("invalid text {}", item.id)).into());
                    }
                }
                ItemContent::Stroke {
                    thickness,
                    quantum,
                    points,
                    ..
                } => {
                    if !thickness.is_finite()
                        || *thickness <= 0.0
                        || !quantum.is_finite()
                        || *quantum <= 0.0
                        || points.is_empty()
                        || !points.len().is_multiple_of(2)
                    {
                        return Err(invalid(format!("invalid stroke {}", item.id)).into());
                    }
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, PartialEq, Serialize)]
pub(super) struct BoardItem {
    pub id: Uuid,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(flatten)]
    pub content: ItemContent,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum ItemContent {
    Image {
        asset: String,
    },
    Video {
        asset: String,
        #[serde(default, skip_serializing_if = "MediaPlayback::is_default")]
        playback: MediaPlayback,
    },
    Audio {
        asset: String,
        #[serde(default, skip_serializing_if = "MediaPlayback::is_default")]
        playback: MediaPlayback,
    },
    Model {
        asset: String,
        #[serde(default, skip_serializing_if = "ModelOrbit::is_default")]
        view: ModelOrbit,
    },
    /// A YouTube video: its preview image, its title and the video it links to.
    #[serde(rename = "youtube")]
    YouTube {
        asset: String,
        video: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start: Option<String>,
        title: String,
    },
    Shader {
        source: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        code_hidden: bool,
    },
    /// A brush stroke: its simplified centre line as delta-encoded coordinate pairs in steps of
    /// `quantum` board units, drawn `thickness` thick before the item's own scaling.
    Stroke {
        #[serde(with = "hex_color")]
        color: [u8; 4],
        thickness: f32,
        quantum: f32,
        #[serde(with = "number_list")]
        points: Vec<i32>,
    },
    /// A text block. Its font size is in board units at the item's stored size; the text keeps
    /// its own line breaks and is not wrapped.
    Text {
        text: String,
        #[serde(with = "hex_color")]
        color: [u8; 4],
        font_size: f32,
    },
}

/// Colours as `#rrggbbaa`.
mod hex_color {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub(super) fn serialize<S: Serializer>(
        color: &[u8; 4],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let [red, green, blue, alpha] = color;
        serializer.serialize_str(&format!("#{red:02x}{green:02x}{blue:02x}{alpha:02x}"))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<[u8; 4], D::Error> {
        let text = String::deserialize(deserializer)?;
        let digits = text
            .strip_prefix('#')
            .filter(|digits| digits.len() == 8 && digits.is_ascii())
            .ok_or_else(|| D::Error::custom(format!("invalid colour {text:?}")))?;
        let mut color = [0; 4];
        for (channel, value) in color.iter_mut().enumerate() {
            *value = u8::from_str_radix(&digits[channel * 2..channel * 2 + 2], 16)
                .map_err(D::Error::custom)?;
        }
        Ok(color)
    }
}

/// Long lists of integers as one line of space-separated numbers, so that a pretty-printed
/// board does not spend a line on each.
mod number_list {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub(super) fn serialize<S: Serializer>(
        numbers: &[i32],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let text: Vec<_> = numbers.iter().map(i32::to_string).collect();
        serializer.serialize_str(&text.join(" "))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<i32>, D::Error> {
        String::deserialize(deserializer)?
            .split_ascii_whitespace()
            .map(|number| number.parse().map_err(D::Error::custom))
            .collect()
    }
}

pub(super) struct BoardDirectory {
    pub root: PathBuf,
    lock: Option<File>,
}

impl BoardDirectory {
    pub(super) fn open(root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join(".lock"))?;
        lock.try_lock()?;
        for folder in ["assets", ORIGINALS, THUMBNAILS, VIDEOS, AUDIO, MODELS] {
            let path = root.join(folder);
            fs::create_dir_all(&path)?;
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(
                    invalid(format!("{folder} must be a directory inside the board")).into(),
                );
            }
        }
        Ok(Self {
            root,
            lock: Some(lock),
        })
    }

    pub(super) fn read_only(root: PathBuf) -> Self {
        Self { root, lock: None }
    }

    pub(super) fn is_read_only(&self) -> bool {
        self.lock.is_none()
    }

    pub(super) fn read_document(&self) -> Result<Option<BoardDocument>> {
        let path = self.root.join(MANIFEST);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(invalid("board.json must be a regular file").into()),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let document: BoardDocument = serde_json::from_reader(BufReader::new(File::open(path)?))?;
        document.validate()?;
        Ok(Some(document))
    }

    pub(super) fn write_document(&self, document: &BoardDocument) -> Result<()> {
        document.validate()?;
        atomic_write(&self.root.join(MANIFEST), |file| {
            serde_json::to_writer_pretty(&mut *file, document)?;
            file.write_all(b"\n")?;
            Ok(())
        })
    }

    pub(super) fn read_display_image(&self, asset: &str, max_size: u32) -> Result<(Image, bool)> {
        let filename = original_name(asset)?;
        let original = self.root.join(asset);
        require_file(&original)?;
        let thumbnail_path = self.root.join(THUMBNAILS).join(filename);
        let has_thumbnail = file_exists(&thumbnail_path)?;
        if has_thumbnail && let Ok(image) = read_png(&thumbnail_path, max_size) {
            return Ok((image, true));
        }

        let original = read_png(&original, max_size)?;
        if let Some(thumbnail) = make_thumbnail(&original) {
            if !self.is_read_only() {
                write_png(&thumbnail_path, &thumbnail)?;
            }
            Ok((thumbnail, true))
        } else {
            Ok((original, false))
        }
    }

    pub(super) fn read_preview(&self, asset: &str, max_size: u32) -> Result<PreviewPixels> {
        if is_clip(asset) {
            let audio = is_audio(asset);
            let name = clip_name(asset, audio)?;
            let path = self.root.join(asset);
            require_file(&path)?;
            let cache = self.root.join(THUMBNAILS).join(format!("{name}.png"));
            let waveform = if audio && file_exists(&cache)? {
                read_png(&cache, max_size).ok()
            } else {
                None
            };
            let regenerate = audio && waveform.is_none() && !self.is_read_only();
            let preview = MediaPreview::restore(path, max_size, waveform)?;
            if regenerate {
                write_png(&cache, &preview.poster)?;
            }
            return Ok(PreviewPixels::Clip(preview));
        }
        if is_model(asset) {
            model_name(asset)?;
            let path = self.root.join(asset);
            require_file(&path)?;
            return Ok(PreviewPixels::Model(Arc::new(ModelFile::saved(path))));
        }
        if original_name(asset)?.ends_with(".gif") {
            let path = self.root.join(asset);
            require_file(&path)?;
            let bytes = read_gif_bytes(File::open(path)?)?;
            let animation = GifAnimation::decode(&bytes, max_size)?;
            return Ok(PreviewPixels::Gif(Arc::new(animation)));
        }
        let (image, is_thumbnail) = self.read_display_image(asset, max_size)?;
        Ok(PreviewPixels::Static(render_texture(image), is_thumbnail))
    }

    pub(super) fn read_index_image(&self, asset: &str) -> Result<DynamicImage> {
        let format = if original_name(asset)?.ends_with(".gif") {
            ImageFormat::Gif
        } else {
            ImageFormat::Png
        };
        let path = self.root.join(asset);
        require_file(&path)?;
        // Decoding a GIF as a still image yields its first frame.
        let reader = ImageReader::with_format(BufReader::new(File::open(path)?), format);
        Ok(reader.decode()?)
    }

    pub(super) fn read_search_thumbnail(&self, asset: &str) -> Result<Image> {
        const EDGE: u32 = 224;
        let filename = original_name(asset)?;
        let path = self.root.join(THUMBNAILS).join(filename);
        // Saved board thumbnails can be much larger than the search panel needs.
        let thumbnail = if !filename.ends_with(".gif") && file_exists(&path)? {
            File::open(path).ok().and_then(|file| {
                ImageReader::with_format(BufReader::new(file), ImageFormat::Png)
                    .decode()
                    .ok()
            })
        } else {
            None
        };
        let pixels = match thumbnail {
            Some(thumbnail) => thumbnail,
            None => self.read_index_image(asset)?,
        };
        Ok(image_from_rgba(pixels.thumbnail(EDGE, EDGE).into_rgba8()))
    }

    pub(super) fn write_gif(&self, asset: &str, bytes: &[u8]) -> Result<()> {
        original_name(asset)?;
        let path = self.root.join(asset);
        if !file_exists(&path)? {
            atomic_write(&path, |file| Ok(file.write_all(bytes)?))?;
        }
        Ok(())
    }

    pub(super) fn write_clip(&self, asset: &str, preview: &MediaPreview) -> Result<()> {
        let clip = &preview.clip;
        let name = clip_name(asset, clip.audio_only())?;
        if clip.audio_only() {
            let cache = self.root.join(THUMBNAILS).join(format!("{name}.png"));
            if !file_exists(&cache)? {
                write_png(&cache, &preview.poster)?;
            }
        }
        let path = self.root.join(asset);
        if !file_exists(&path)? {
            atomic_write(&path, |file| Ok(clip.copy_to(file)?))?;
        }
        clip.mark_saved(path);
        Ok(())
    }

    pub(super) fn write_model(&self, asset: &str, model: &ModelFile) -> Result<()> {
        model_name(asset)?;
        let path = self.root.join(asset);
        if !file_exists(&path)? {
            atomic_write(&path, |file| Ok(model.copy_to(file)?))?;
        }
        model.mark_saved(path);
        Ok(())
    }

    pub(super) fn write_images(
        &self,
        asset: &str,
        original: &Image,
        thumbnail: Option<&Image>,
    ) -> Result<()> {
        let filename = original_name(asset)?;
        let path = self.root.join(asset);
        if !file_exists(&path)? {
            write_png(&path, original)?;
        }
        if let Some(thumbnail) = thumbnail {
            let path = self.root.join(THUMBNAILS).join(filename);
            if !file_exists(&path)? {
                write_png(&path, thumbnail)?;
            }
        }
        Ok(())
    }
}

pub(super) fn read_original(root: &Path, asset: &str, max_size: u32) -> Result<Image> {
    original_name(asset)?;
    let path = root.join(asset);
    require_file(&path)?;
    read_png(&path, max_size)
}

fn require_file(path: &Path) -> io::Result<()> {
    if !file_exists(path)? {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            format!("missing asset file: {}", path.display()),
        ));
    }
    Ok(())
}

fn file_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(invalid(format!(
            "not a regular asset file: {}",
            path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn read_png(path: &Path, max_size: u32) -> Result<Image> {
    let mut reader = ImageReader::with_format(BufReader::new(File::open(path)?), ImageFormat::Png);
    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(max_size);
    limits.max_image_height = Some(max_size);
    reader.limits(limits);
    Ok(image_from_rgba(reader.decode()?.into_rgba8()))
}

fn write_png(path: &Path, image: &Image) -> Result<()> {
    let width = image.width();
    let height = image.height();
    let pixels = image
        .data
        .as_deref()
        .ok_or_else(|| invalid("image pixels unavailable"))?;
    let expected = u64::from(width) * u64::from(height);
    if !matches!(
        image.texture_descriptor.format,
        TextureFormat::Rgba8Unorm | TextureFormat::Rgba8UnormSrgb
    ) || expected.checked_mul(4) != Some(pixels.len() as u64)
        || width == 0
        || height == 0
    {
        return Err(invalid("expected packed RGBA8 pixels").into());
    }

    atomic_write(path, |file| {
        image::codecs::png::PngEncoder::new(file).write_image(
            pixels,
            width,
            height,
            ExtendedColorType::Rgba8,
        )?;
        Ok(())
    })
}

fn original_name(asset: &str) -> io::Result<&str> {
    asset
        .rsplit_once('/')
        .filter(|&(folder, name)| folder == ORIGINALS && valid_image_name(name))
        .map(|(_, name)| name)
        .ok_or_else(|| invalid(format!("invalid image path: {asset}")))
}

fn valid_image_name(filename: &str) -> bool {
    filename.rsplit_once('.').is_some_and(|(name, extension)| {
        matches!(extension, "png" | "gif") && valid_asset_stem(name)
    })
}

fn clip_name(asset: &str, audio: bool) -> io::Result<&str> {
    asset
        .rsplit_once('/')
        .filter(|&(folder, name)| {
            if audio {
                folder == AUDIO && audio_extension(Path::new(name)).is_some()
            } else {
                folder == VIDEOS && video_extension(Path::new(name)).is_some()
            }
        })
        .map(|(_, name)| name)
        .filter(|name| {
            name.rsplit_once('.')
                .is_some_and(|(stem, _)| valid_asset_stem(stem))
        })
        .ok_or_else(|| invalid(format!("invalid media path: {asset}")))
}

fn model_name(asset: &str) -> io::Result<&str> {
    asset
        .rsplit_once('/')
        .filter(|&(folder, _)| folder == MODELS)
        .map(|(_, name)| name)
        .filter(|name| {
            name.rsplit_once('.').is_some_and(|(stem, extension)| {
                valid_asset_stem(stem) && model_extension(Path::new(name)) == Some(extension)
            })
        })
        .ok_or_else(|| invalid(format!("invalid model path: {asset}")))
}

fn valid_asset_stem(stem: &str) -> bool {
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

pub(super) fn atomic_write(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let parent = path.parent().expect("saved files have a parent directory");
    let temporary = parent.join(format!(".write-{}", Uuid::new_v4()));
    let mut file = File::create_new(&temporary)?;
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
