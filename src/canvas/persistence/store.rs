use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, ErrorKind, Write},
    path::{Path, PathBuf},
};

use bevy::{prelude::Image, render::render_resource::TextureFormat};
use image::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader, Limits, RgbaImage};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
            let ItemContent::Image { asset } = &item.content;
            validate_image_path(asset)?;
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
    Image { asset: String },
}

pub(super) struct BoardDirectory {
    pub root: PathBuf,
    _lock: File,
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
        let assets = root.join("assets");
        fs::create_dir_all(&assets)?;
        if !fs::symlink_metadata(assets)?.is_dir() {
            return Err(invalid("assets must be a directory inside the board").into());
        }
        Ok(Self { root, _lock: lock })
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

    pub(super) fn read_image(&self, asset: &str, max_size: u32) -> Result<RgbaImage> {
        validate_image_path(asset)?;
        let path = self.root.join(asset);
        if !fs::symlink_metadata(&path)?.is_file() {
            return Err(invalid(format!("not a regular image file: {asset}")).into());
        }
        let mut reader =
            ImageReader::with_format(BufReader::new(File::open(path)?), ImageFormat::Png);
        let mut limits = Limits::no_limits();
        limits.max_image_width = Some(max_size);
        limits.max_image_height = Some(max_size);
        reader.limits(limits);
        Ok(reader.decode()?.into_rgba8())
    }

    pub(super) fn write_image(&self, asset: &str, image: &Image) -> Result<()> {
        validate_image_path(asset)?;
        let path = self.root.join(asset);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() => return Ok(()),
            Ok(_) => return Err(invalid(format!("not a regular image file: {asset}")).into()),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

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

        atomic_write(&path, |file| {
            image::codecs::png::PngEncoder::new(file).write_image(
                pixels,
                width,
                height,
                ExtendedColorType::Rgba8,
            )?;
            Ok(())
        })
    }
}

fn validate_image_path(asset: &str) -> io::Result<()> {
    let name = asset
        .strip_prefix("assets/")
        .and_then(|name| name.strip_suffix(".png"));
    if name.is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) {
        Ok(())
    } else {
        Err(invalid(format!("invalid image path: {asset}")))
    }
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, message.into())
}

fn atomic_write(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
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
