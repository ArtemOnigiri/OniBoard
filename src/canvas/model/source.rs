use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

use bevy::{
    asset::io::{AssetReader, AssetReaderError, AssetSourceBuilder, PathStream, VecReader},
    prelude::*,
};
use serde_json::Value;

pub(in crate::canvas) const MODELS: &str = "assets/model";
pub(super) const MODEL_SOURCE: &str = "model";

pub(in crate::canvas) fn model_extension(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?;
    ["glb", "gltf"]
        .into_iter()
        .find(|known| extension.eq_ignore_ascii_case(known))
}

pub(in crate::canvas) fn is_model(asset: &str) -> bool {
    asset
        .strip_prefix(MODELS)
        .is_some_and(|name| name.starts_with('/'))
}

enum ModelData {
    Imported(Arc<[u8]>),
    Saved(PathBuf),
}

/// The glTF bytes of a model, kept in memory from import until the board saves them.
pub(in crate::canvas) struct ModelFile(Mutex<ModelData>);

impl ModelFile {
    pub(in crate::canvas) fn imported(bytes: Vec<u8>) -> Self {
        Self(Mutex::new(ModelData::Imported(bytes.into())))
    }

    pub(in crate::canvas) fn saved(path: PathBuf) -> Self {
        Self(Mutex::new(ModelData::Saved(path)))
    }

    fn read(&self) -> io::Result<Vec<u8>> {
        let data = self.0.lock().unwrap();
        match &*data {
            ModelData::Imported(bytes) => Ok(bytes.to_vec()),
            ModelData::Saved(path) => {
                let path = path.clone();
                drop(data);
                fs::read(path)
            }
        }
    }

    pub(in crate::canvas) fn copy_to(&self, target: &mut File) -> io::Result<()> {
        let data = self.0.lock().unwrap();
        match &*data {
            ModelData::Imported(bytes) => {
                let bytes = Arc::clone(bytes);
                drop(data);
                target.write_all(&bytes)
            }
            ModelData::Saved(path) => {
                let mut source = File::open(path)?;
                drop(data);
                io::copy(&mut source, target).map(drop)
            }
        }
    }

    pub(in crate::canvas) fn mark_saved(&self, path: PathBuf) {
        *self.0.lock().unwrap() = ModelData::Saved(path);
    }
}

/// Reads a dropped glTF file, embedding external buffers and textures of a `.gltf` so that the
/// board can store it as a single asset.
pub(in crate::canvas) fn read_model(path: &Path, extension: &str) -> io::Result<Vec<u8>> {
    if !fs::metadata(path)?.is_file() {
        return Err(invalid("Expected a regular model file"));
    }
    let bytes = fs::read(path)?;
    if extension == "glb" {
        return if bytes.starts_with(b"glTF") {
            Ok(bytes)
        } else {
            Err(invalid("Not a binary glTF file"))
        };
    }
    embed_resources(&bytes, path.parent().unwrap_or(Path::new(".")))
}

fn embed_resources(bytes: &[u8], directory: &Path) -> io::Result<Vec<u8>> {
    let mut document: Value = serde_json::from_slice(bytes).map_err(invalid)?;
    if document.get("asset").is_none() {
        return Err(invalid("Not a glTF document"));
    }
    for (key, default_type) in [
        ("buffers", "application/octet-stream"),
        ("images", "application/octet-stream"),
    ] {
        let Some(Value::Array(entries)) = document.get_mut(key) else {
            continue;
        };
        for entry in entries {
            let Some(uri) = entry.get("uri").and_then(Value::as_str) else {
                continue;
            };
            if uri.starts_with("data:") {
                continue;
            }
            let file = directory.join(percent_decode(uri)?);
            let data = fs::read(&file).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("Could not read {}: {error}", file.display()),
                )
            })?;
            let media_type = entry
                .get("mimeType")
                .and_then(Value::as_str)
                .or_else(|| image_type(&file))
                .unwrap_or(default_type);
            let uri = format!("data:{media_type};base64,{}", base64(&data));
            entry["uri"] = Value::String(uri);
        }
    }
    serde_json::to_vec(&document).map_err(invalid)
}

fn image_type(path: &Path) -> Option<&'static str> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ktx2" => "image/ktx2",
        _ => return None,
    })
}

fn percent_decode(uri: &str) -> io::Result<String> {
    let bytes = uri.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        let escaped = (byte == b'%')
            .then(|| bytes.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(escaped) = escaped {
            decoded.push(escaped);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(invalid)
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let bits = chunk.iter().enumerate().fold(0u32, |bits, (index, &byte)| {
            bits | u32::from(byte) << (16 - 8 * index)
        });
        for index in 0..4 {
            if index <= chunk.len() {
                encoded.push(ALPHABET[(bits >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                encoded.push('=');
            }
        }
    }
    encoded
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// Board model assets by their board path, served to Bevy's glTF loader.
#[derive(Resource, Clone, Default)]
pub(in crate::canvas) struct ModelSources(Arc<RwLock<HashMap<String, Arc<ModelFile>>>>);

impl ModelSources {
    pub(super) fn register(&self, asset: &str, file: Arc<ModelFile>) {
        self.0.write().unwrap().insert(asset.to_owned(), file);
    }

    fn get(&self, path: &Path) -> Option<Arc<ModelFile>> {
        self.0.read().unwrap().get(path.to_str()?).cloned()
    }
}

struct ModelReader(ModelSources);

impl AssetReader for ModelReader {
    async fn read<'a>(&'a self, path: &'a Path) -> Result<VecReader, AssetReaderError> {
        let file = self
            .0
            .get(path)
            .ok_or_else(|| AssetReaderError::NotFound(path.to_owned()))?;
        file.read()
            .map(VecReader::new)
            .map_err(|error| AssetReaderError::Io(Arc::new(error)))
    }

    async fn read_meta<'a>(&'a self, path: &'a Path) -> Result<VecReader, AssetReaderError> {
        Err(AssetReaderError::NotFound(path.to_owned()))
    }

    async fn read_directory<'a>(
        &'a self,
        path: &'a Path,
    ) -> Result<Box<PathStream>, AssetReaderError> {
        Err(AssetReaderError::NotFound(path.to_owned()))
    }

    async fn is_directory<'a>(&'a self, _path: &'a Path) -> Result<bool, AssetReaderError> {
        Ok(false)
    }
}

/// Registers the asset source for board models. Add it before `DefaultPlugins`.
pub(crate) struct ModelSourcePlugin;

impl Plugin for ModelSourcePlugin {
    fn build(&self, app: &mut App) {
        let sources = ModelSources::default();
        let reader = sources.clone();
        app.insert_resource(sources).register_asset_source(
            MODEL_SOURCE,
            AssetSourceBuilder::new(move || Box::new(ModelReader(reader.clone()))),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_base64_with_padding() {
        for (input, expected) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foobar", "Zm9vYmFy"),
            (&[0xff, 0xfe, 0x00], "//4A"),
        ] {
            assert_eq!(base64(input), expected);
        }
    }

    #[test]
    fn embeds_external_buffers_and_textures_of_a_gltf() {
        let directory =
            std::env::temp_dir().join(format!("board-model-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("mesh data.bin"), b"foo").unwrap();
        fs::write(directory.join("albedo.png"), b"fo").unwrap();
        let gltf = directory.join("scene.GLTF");
        fs::write(
            &gltf,
            br#"{"asset":{"version":"2.0"},
                "buffers":[{"uri":"mesh%20data.bin","byteLength":3},{"uri":"data:,x"}],
                "images":[{"uri":"albedo.png"}]}"#,
        )
        .unwrap();

        let bytes = read_model(&gltf, model_extension(&gltf).unwrap()).unwrap();
        fs::remove_dir_all(&directory).unwrap();
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            document["buffers"][0]["uri"],
            "data:application/octet-stream;base64,Zm9v"
        );
        assert_eq!(document["buffers"][1]["uri"], "data:,x");
        assert_eq!(document["images"][0]["uri"], "data:image/png;base64,Zm8=");
        assert!(read_model(&directory.join("missing.glb"), "glb").is_err());
    }
}
