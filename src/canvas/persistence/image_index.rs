mod openai;
mod search;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{self, BufReader, BufWriter, Cursor, Write},
    path::Path,
    sync::{Arc, RwLock, mpsc},
    thread,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use bevy::log::{info, warn};
use bevy::prelude::Resource;
use image::ImageFormat;
use serde::{Deserialize, Serialize};

use super::store::{BoardDirectory, BoardDocument, ItemContent, Result, atomic_write};
use crate::canvas::settings_menu::SearchLanguage;
use openai::{DESCRIPTION_MODEL, EMBEDDING_MODEL, Error, IndexApi, OpenAi, valid_embedding};
pub(in crate::canvas) use search::{
    RESULT_COUNT, SearchHit, SearchOutcome, SearchQuery, search_images,
};

const INDEX_FILE: &str = "image-index.json";
const FORMAT_VERSION: u32 = 2;
const BATCH_SIZE: usize = 10;
const MAX_IMAGE_EDGE: u32 = 1024;
const RETRY_DELAY: Duration = Duration::from_secs(60);

type DescriptionEntries = Vec<(String, Arc<str>)>;

#[derive(Clone, Default, Resource)]
pub(in crate::canvas) struct ImageDescriptions(Arc<RwLock<HashMap<String, Arc<str>>>>);

impl ImageDescriptions {
    pub(in crate::canvas) fn get(&self, asset: &str) -> Option<Arc<str>> {
        self.0.read().unwrap().get(asset).cloned()
    }

    pub(in crate::canvas) fn extend(&self, entries: DescriptionEntries) {
        self.0.write().unwrap().extend(entries);
    }
}

pub(super) struct ImageIndexer {
    sender: mpsc::Sender<Event>,
    descriptions: ImageDescriptions,
}

pub(super) struct IndexUpdates {
    sender: mpsc::Sender<Event>,
    assets: BTreeSet<String>,
}

enum Event {
    Assets(BTreeSet<String>),
    CredentialsChanged,
    LanguageChanged(SearchLanguage),
    Stop,
}

impl ImageIndexer {
    pub(super) fn start(
        directory: Arc<BoardDirectory>,
        document: &BoardDocument,
        language: SearchLanguage,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<(Self, IndexUpdates)> {
        let (sender, events) = mpsc::channel();
        let assets = image_assets(document);
        let initial_assets = assets.clone();
        let descriptions = ImageDescriptions::default();
        let view = descriptions.clone();
        thread::Builder::new()
            .name("board-image-index".into())
            .spawn(move || {
                run(&directory, events, initial_assets, language, |entries| {
                    view.extend(entries);
                    wake();
                });
            })?;
        Ok((
            Self {
                sender: sender.clone(),
                descriptions,
            },
            IndexUpdates { sender, assets },
        ))
    }

    pub(super) fn descriptions(&self) -> ImageDescriptions {
        self.descriptions.clone()
    }

    pub(super) fn credentials_changed(&self) {
        let _ = self.sender.send(Event::CredentialsChanged);
    }

    pub(super) fn language_changed(&self, language: SearchLanguage) {
        let _ = self.sender.send(Event::LanguageChanged(language));
    }
}

impl Drop for ImageIndexer {
    fn drop(&mut self) {
        let _ = self.sender.send(Event::Stop);
    }
}

impl IndexUpdates {
    pub(super) fn document_saved(&mut self, document: &BoardDocument) {
        let assets = image_assets(document);
        if assets != self.assets {
            self.assets = assets.clone();
            let _ = self.sender.send(Event::Assets(assets));
        }
    }
}

fn image_assets(document: &BoardDocument) -> BTreeSet<String> {
    document
        .items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Image { asset } => Some(asset.clone()),
            _ => None,
        })
        .collect()
}

#[derive(Deserialize, Serialize)]
struct ImageIndex {
    format_version: u32,
    /// Version 1 recorded one description model for the entire index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description_model: Option<String>,
    embedding_model: String,
    images: BTreeMap<String, ImageMetadata>,
}

#[derive(Deserialize, Serialize)]
struct ImageMetadata {
    #[serde(default)]
    description_model: String,
    #[serde(default)]
    description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    embedding: Option<Vec<f32>>,
}

impl Default for ImageIndex {
    fn default() -> Self {
        Self {
            format_version: FORMAT_VERSION,
            description_model: None,
            embedding_model: EMBEDDING_MODEL.into(),
            images: BTreeMap::new(),
        }
    }
}

impl ImageIndex {
    fn read(path: &Path) -> Result<Self> {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_file() => {}
            Ok(_) => return Err(io::Error::other("image index must be a regular file").into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        }
        let mut index: Self = serde_json::from_reader(BufReader::new(File::open(path)?))?;
        if !matches!(index.format_version, 1 | FORMAT_VERSION)
            || index.embedding_model != EMBEDDING_MODEL
        {
            return Err(io::Error::other("unsupported image index format or model").into());
        }
        if index.format_version == 1 {
            let model = index
                .description_model
                .take()
                .ok_or_else(|| io::Error::other("missing description model in image index"))?;
            for image in index.images.values_mut() {
                image.description_model.clone_from(&model);
            }
            index.format_version = FORMAT_VERSION;
        }
        index
            .images
            .retain(|_, image| !image.description.trim().is_empty());
        for image in index.images.values_mut() {
            if image
                .embedding
                .as_deref()
                .is_some_and(|value| !valid_embedding(value))
            {
                image.embedding = None;
            }
        }
        Ok(index)
    }

    fn write(&self, path: &Path) -> Result<()> {
        atomic_write(path, |file| {
            let mut writer = BufWriter::new(file);
            serde_json::to_writer(&mut writer, self)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
            Ok(())
        })
    }
}

struct Worker<A> {
    index: ImageIndex,
    assets: BTreeSet<String>,
    /// An absent deadline leaves the asset alone until restart or a credential change.
    failed: HashMap<String, Option<Instant>>,
    api: Option<A>,
    tried_credentials: bool,
    rate_limit: Option<Instant>,
    dirty: bool,
    pending_descriptions: Vec<String>,
}

enum Batch {
    Describe(Vec<String>),
    Embed(Vec<String>),
}

fn run(
    directory: &BoardDirectory,
    events: mpsc::Receiver<Event>,
    assets: BTreeSet<String>,
    mut language: SearchLanguage,
    publish_descriptions: impl Fn(DescriptionEntries),
) {
    let path = directory.root.join(INDEX_FILE);
    let index = match ImageIndex::read(&path) {
        Ok(index) => index,
        Err(error) => {
            warn!("Could not read the image index: {error}");
            return;
        }
    };
    if !index.images.is_empty() {
        publish_descriptions(
            index
                .images
                .iter()
                .map(|(asset, image)| (asset.clone(), Arc::from(image.description.as_str())))
                .collect(),
        );
    }
    let mut worker = Worker::<OpenAi>::new(index, assets);
    let mut next_event = None;
    loop {
        for event in next_event.take().into_iter().chain(events.try_iter()) {
            match event {
                Event::Assets(assets) => {
                    worker.failed.retain(|asset, _| assets.contains(asset));
                    worker.assets = assets;
                }
                Event::LanguageChanged(selected) => {
                    language = selected;
                    if let Some(api) = &mut worker.api {
                        api.language = selected;
                    }
                }
                Event::CredentialsChanged => {
                    worker.api = None;
                    worker.tried_credentials = false;
                    worker.failed.clear();
                    worker.rate_limit = None;
                }
                Event::Stop => {
                    worker.checkpoint(&path, &publish_descriptions);
                    return;
                }
            }
        }
        let wait = worker.step(directory, &path, &publish_descriptions, || {
            OpenAi::from_storage(language)
        });
        next_event = match wait {
            Some(wait) => match events.recv_timeout(wait) {
                Ok(event) => Some(event),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
            None => match events.recv() {
                Ok(event) => Some(event),
                Err(_) => break,
            },
        };
    }
    worker.checkpoint(&path, &publish_descriptions);
}

impl<A: IndexApi> Worker<A> {
    fn new(index: ImageIndex, assets: BTreeSet<String>) -> Self {
        Self {
            index,
            assets,
            failed: HashMap::new(),
            api: None,
            tried_credentials: false,
            rate_limit: None,
            dirty: false,
            pending_descriptions: Vec::new(),
        }
    }

    fn checkpoint(
        &mut self,
        path: &Path,
        publish_descriptions: &impl Fn(DescriptionEntries),
    ) -> bool {
        if self.dirty {
            match self.index.write(path) {
                Ok(()) => {
                    self.dirty = false;
                    if !self.pending_descriptions.is_empty() {
                        publish_descriptions(
                            self.pending_descriptions
                                .drain(..)
                                .map(|asset| {
                                    let description =
                                        Arc::from(self.index.images[&asset].description.as_str());
                                    (asset, description)
                                })
                                .collect(),
                        );
                    }
                }
                Err(error) => warn!("Could not save the image index: {error}"),
            }
        }
        !self.dirty
    }

    fn step(
        &mut self,
        directory: &BoardDirectory,
        path: &Path,
        publish_descriptions: &impl Fn(DescriptionEntries),
        load_api: impl FnOnce() -> std::result::Result<Option<A>, ()>,
    ) -> Option<Duration> {
        // Save successful descriptions before issuing any embedding requests.
        if !self.checkpoint(path, publish_descriptions) {
            return Some(RETRY_DELAY);
        }
        if self.tried_credentials && self.api.is_none() {
            return None;
        }
        let now = Instant::now();
        if let Some(until) = self.rate_limit.take()
            && until > now
        {
            self.rate_limit = Some(until);
            return Some(until - now);
        }
        let Some(batch) = self.next_batch(now) else {
            return self
                .failed
                .values()
                .flatten()
                .min()
                .map(|time| time.saturating_duration_since(now));
        };
        if !self.tried_credentials {
            self.tried_credentials = true;
            match load_api() {
                Ok(api) => self.api = api,
                Err(()) => {
                    warn!("Could not read the OpenAI API key from storage");
                    self.tried_credentials = false;
                    return Some(RETRY_DELAY);
                }
            }
        }
        let api = self.api.as_ref()?;
        match batch {
            Batch::Describe(assets) => {
                for (asset, result) in describe_batch(directory, api, assets) {
                    match result {
                        Ok(description) => {
                            self.failed.remove(&asset);
                            self.pending_descriptions.push(asset.clone());
                            self.index.images.insert(
                                asset,
                                ImageMetadata {
                                    description_model: DESCRIPTION_MODEL.into(),
                                    description,
                                    embedding: None,
                                },
                            );
                            self.dirty = true;
                        }
                        Err(DescriptionError::Image) => {
                            warn!("Could not prepare image for indexing: {asset}");
                            self.failed.insert(asset, None);
                        }
                        Err(DescriptionError::Api(error)) => self.api_failed(&[asset], error),
                    }
                }
            }
            Batch::Embed(assets) => {
                let descriptions: Vec<_> = assets
                    .iter()
                    .map(|asset| self.index.images[asset].description.as_str())
                    .collect();
                match api.embed(&descriptions) {
                    Ok(vectors) => {
                        for (asset, embedding) in assets.iter().zip(vectors) {
                            self.index.images.get_mut(asset).unwrap().embedding = Some(embedding);
                            self.failed.remove(asset);
                        }
                        self.dirty = true;
                        info!("Indexed {} board images for semantic search", assets.len());
                    }
                    Err(error) => self.api_failed(&assets, error),
                }
            }
        }
        // Check for saved board changes, a removed key, or shutdown before the next batch.
        Some(Duration::ZERO)
    }

    fn next_batch(&self, now: Instant) -> Option<Batch> {
        let available = self.assets.iter().filter(|&asset| {
            self.failed
                .get(asset)
                .is_none_or(|time| time.is_some_and(|time| time <= now))
        });
        let ready: Vec<_> = available
            .clone()
            .filter(|&asset| {
                self.index
                    .images
                    .get(asset)
                    .is_some_and(|image| image.embedding.is_none())
            })
            .take(BATCH_SIZE)
            .cloned()
            .collect();
        if !ready.is_empty() {
            return Some(Batch::Embed(ready));
        }
        let missing: Vec<_> = available
            .filter(|&asset| !self.index.images.contains_key(asset))
            .take(BATCH_SIZE)
            .cloned()
            .collect();
        (!missing.is_empty()).then_some(Batch::Describe(missing))
    }

    fn api_failed(&mut self, assets: &[String], error: Error) {
        let retry = match error {
            Error::Http(401 | 403) => {
                if self.api.take().is_some() {
                    warn!("Image indexing paused because OpenAI denied access ({error:?})");
                }
                return;
            }
            Error::Http(429) => {
                if self.rate_limit.is_none() {
                    warn!("OpenAI rate limited image indexing. Retrying in one minute.");
                }
                self.rate_limit = Some(Instant::now() + RETRY_DELAY);
                return;
            }
            Error::Http(400..=499) if !matches!(error, Error::Http(408 | 409)) => None,
            Error::InvalidResponse => None,
            _ => Some(Instant::now() + RETRY_DELAY),
        };
        warn!(
            "OpenAI image indexing failed for {} image(s): {error:?}",
            assets.len()
        );
        self.failed
            .extend(assets.iter().map(|asset| (asset.clone(), retry)));
    }
}

enum DescriptionError {
    Image,
    Api(Error),
}

fn describe_batch(
    directory: &BoardDirectory,
    api: &impl IndexApi,
    assets: Vec<String>,
) -> Vec<(String, std::result::Result<String, DescriptionError>)> {
    thread::scope(|scope| {
        let mut requests = Vec::with_capacity(assets.len());
        let mut results = Vec::with_capacity(assets.len());
        for asset in assets {
            // Prepare one image at a time to bound the memory used by decoding large originals.
            match image_url(directory, &asset) {
                Ok(url) => requests.push((asset, scope.spawn(move || api.describe(url)))),
                Err(_) => results.push((asset, Err(DescriptionError::Image))),
            }
        }
        for (asset, request) in requests {
            let result = request.join().unwrap_or(Err(Error::Transport));
            results.push((asset, result.map_err(DescriptionError::Api)));
        }
        results
    })
}

fn image_url(directory: &BoardDirectory, asset: &str) -> Result<String> {
    let mut image = directory.read_index_image(asset)?;
    if image.width().max(image.height()) > MAX_IMAGE_EDGE {
        image = image.thumbnail(MAX_IMAGE_EDGE, MAX_IMAGE_EDGE);
    }
    let mut encoded = Cursor::new(Vec::new());
    image.write_to(&mut encoded, ImageFormat::Png)?;
    Ok(format!(
        "data:image/png;base64,{}",
        STANDARD.encode(encoded.into_inner())
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use uuid::Uuid;

    use super::{super::store::BoardItem, openai::EMBEDDING_DIMENSIONS, *};

    struct TempBoard(PathBuf);

    impl Drop for TempBoard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct FakeApi<'a> {
        path: &'a Path,
        described: &'a AtomicUsize,
        embedding_batches: &'a Mutex<Vec<usize>>,
        fail_embedding: bool,
    }

    impl IndexApi for FakeApi<'_> {
        fn describe(&self, url: String) -> std::result::Result<String, Error> {
            assert!(url.starts_with("data:image/png;base64,"));
            let number = self.described.fetch_add(1, Ordering::Relaxed);
            Ok(format!("Description {number}"))
        }

        fn embed(&self, descriptions: &[&str]) -> std::result::Result<Vec<Vec<f32>>, Error> {
            let persisted = ImageIndex::read(self.path).unwrap();
            for &description in descriptions {
                assert!(
                    persisted
                        .images
                        .values()
                        .any(|image| image.description == description)
                );
            }
            self.embedding_batches
                .lock()
                .unwrap()
                .push(descriptions.len());
            if self.fail_embedding {
                return Err(Error::Transport);
            }
            Ok(vec![vec![0.01; EMBEDDING_DIMENSIONS]; descriptions.len()])
        }
    }

    #[test]
    fn opens_a_version_one_index_after_changing_the_description_model() {
        let temp =
            TempBoard(std::env::temp_dir().join(format!("board-index-test-{}", Uuid::new_v4())));
        let directory = BoardDirectory::open(temp.0.clone()).unwrap();
        let path = directory.root.join(INDEX_FILE);
        let embedding = vec![0.01_f32; EMBEDDING_DIMENSIONS];
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "format_version": 1,
                "description_model": "gpt-4.1-mini",
                "embedding_model": EMBEDDING_MODEL,
                "images": {
                    "complete": {"description": "A blue mug.", "embedding": &embedding},
                    "partial": {"description": "A red mug."}
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let (loaded, ready) = mpsc::channel();
        let (indexer, _) = ImageIndexer::start(
            Arc::new(BoardDirectory::read_only(directory.root.clone())),
            &BoardDocument::new(Vec::new()),
            SearchLanguage::English,
            move || {
                let _ = loaded.send(());
            },
        )
        .unwrap();
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            indexer.descriptions().get("partial").as_deref(),
            Some("A red mug.")
        );
        drop(indexer);

        let index = ImageIndex::read(&path).unwrap();
        index.write(&path).unwrap();
        let index = ImageIndex::read(&path).unwrap();
        assert_eq!(index.format_version, FORMAT_VERSION);
        assert_eq!(index.description_model, None);
        assert_eq!(
            index.images["complete"].embedding.as_ref(),
            Some(&embedding)
        );
        assert_eq!(index.images["partial"].description, "A red mug.");
        assert!(
            index
                .images
                .values()
                .all(|entry| entry.description_model == "gpt-4.1-mini")
        );

        let worker = Worker::<FakeApi<'_>>::new(
            index,
            BTreeSet::from(["complete".into(), "partial".into()]),
        );
        assert!(
            matches!(worker.next_batch(Instant::now()), Some(Batch::Embed(assets)) if assets == ["partial"])
        );
    }

    #[test]
    fn resumes_from_saved_descriptions_and_indexes_only_unique_image_assets() {
        let temp =
            TempBoard(std::env::temp_dir().join(format!("board-index-test-{}", Uuid::new_v4())));
        let directory = BoardDirectory::open(temp.0.clone()).unwrap();
        let path = directory.root.join(INDEX_FILE);
        let item = |content| BoardItem {
            id: Uuid::new_v4(),
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            content,
        };
        let mut items = Vec::new();
        for number in 0..11 {
            let asset = format!("assets/img/{number:064x}.png");
            image::RgbImage::from_pixel(1, 1, image::Rgb([number, 0, 0]))
                .save(directory.root.join(&asset))
                .unwrap();
            items.push(item(ItemContent::Image { asset }));
        }
        items.push(item(ItemContent::Image {
            asset: format!("assets/img/{:064x}.png", 0),
        }));
        items.push(item(ItemContent::Shader {
            source: String::new(),
            code_hidden: false,
        }));
        items.push(item(ItemContent::Video {
            asset: "assets/video/clip.mov".into(),
            playback: Default::default(),
        }));
        items.push(item(ItemContent::Model {
            asset: "assets/model/shape.glb".into(),
            view: Default::default(),
        }));
        items.push(item(ItemContent::Stroke {
            color: [0; 4],
            thickness: 1.0,
            quantum: 1.0,
            points: vec![],
        }));
        let assets = image_assets(&BoardDocument::new(items));
        assert_eq!(assets.len(), 11);

        let described = AtomicUsize::new(0);
        let embedding_batches = Mutex::new(Vec::new());
        let api = |fail_embedding| {
            Ok(Some(FakeApi {
                path: &path,
                described: &described,
                embedding_batches: &embedding_batches,
                fail_embedding,
            }))
        };

        let descriptions = ImageDescriptions::default();
        let publish = |entries| descriptions.extend(entries);
        let first_asset = assets.first().unwrap().clone();
        let mut worker = Worker::new(ImageIndex::default(), assets.clone());
        assert_eq!(
            worker.step(&directory, &path, &publish, || api(true)),
            Some(Duration::ZERO)
        );
        assert!(descriptions.get(&first_asset).is_none());
        assert_eq!(
            worker.step(&directory, &path, &publish, || panic!("key loaded twice")),
            Some(Duration::ZERO)
        );
        let partial = ImageIndex::read(&path).unwrap();
        assert_eq!(partial.images.len(), 10);
        assert_eq!(
            descriptions.get(&first_asset).as_deref(),
            Some(partial.images[&first_asset].description.as_str())
        );
        assert!(
            partial
                .images
                .values()
                .all(|entry| entry.embedding.is_none())
        );

        let mut restarted = Worker::new(partial, assets);
        assert_eq!(
            restarted.step(&directory, &path, &publish, || api(false)),
            Some(Duration::ZERO)
        );
        for _ in 0..2 {
            assert_eq!(
                restarted.step(&directory, &path, &publish, || panic!("key loaded twice")),
                Some(Duration::ZERO)
            );
        }
        assert_eq!(
            restarted.step(&directory, &path, &publish, || panic!("key loaded twice")),
            None
        );
        let indexed = ImageIndex::read(&path).unwrap();
        assert_eq!(indexed.images.len(), 11);
        assert!(
            indexed
                .images
                .values()
                .all(|entry| entry.embedding.is_some()
                    && entry.description_model == DESCRIPTION_MODEL)
        );
        assert_eq!(described.load(Ordering::Relaxed), 11);
        assert_eq!(*embedding_batches.lock().unwrap(), [10, 10, 1]);
    }
}
