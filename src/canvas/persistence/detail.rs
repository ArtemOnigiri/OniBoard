use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{Mutex, mpsc},
    thread,
    time::Instant,
};

use bevy::{prelude::*, window::PrimaryWindow};

use super::{
    super::{
        CanvasCamera,
        images::{BoardImage, IMAGE_CACHE_KEEP_ALIVE, render_texture},
    },
    store::{Result, read_original},
};

#[derive(Resource)]
pub(super) struct DetailLoader {
    requests: mpsc::Sender<DetailRequest>,
    results: Mutex<mpsc::Receiver<Result<Image>>>,
    loading: Option<LoadingDetail>,
    textures: HashMap<String, CachedDetail>,
    failed: HashSet<String>,
    next_expiry: Option<Instant>,
}

enum DetailRequest {
    Load(String),
    WakeAt(Option<Instant>),
}

struct LoadingDetail {
    asset: String,
    expires_at: Option<Instant>,
}

struct CachedDetail {
    handle: Handle<Image>,
    expires_at: Option<Instant>,
}

impl DetailLoader {
    pub(super) fn start(
        root: PathBuf,
        max_size: u32,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (requests, jobs) = mpsc::channel();
        let (results, responses) = mpsc::channel();
        thread::Builder::new()
            .name("board-image-detail".into())
            .spawn(move || {
                let mut deadline = None::<Instant>;
                loop {
                    let request = match deadline {
                        Some(at) => jobs.recv_timeout(at.saturating_duration_since(Instant::now())),
                        None => jobs
                            .recv()
                            .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
                    };
                    match request {
                        Ok(DetailRequest::Load(asset)) => {
                            let image = read_original(&root, &asset, max_size).map(render_texture);
                            if results.send(image).is_err() {
                                break;
                            }
                            wake();
                        }
                        Ok(DetailRequest::WakeAt(at)) => deadline = at,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            deadline = None;
                            wake();
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })?;
        Ok(Self {
            requests,
            results: Mutex::new(responses),
            loading: None,
            textures: HashMap::new(),
            failed: HashSet::new(),
            next_expiry: None,
        })
    }

    fn take_result(&mut self) -> Option<(LoadingDetail, Result<Image>)> {
        self.loading.as_ref()?;
        match self.results.get_mut().unwrap().try_recv() {
            Ok(result) => self.loading.take().map(|loading| (loading, result)),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.loading = None;
                error!("Full-size image loader stopped");
                None
            }
        }
    }

    fn update_expiry(&mut self) {
        let next_expiry = self
            .textures
            .values()
            .filter_map(|entry| entry.expires_at)
            .min();
        if self.next_expiry != next_expiry {
            self.next_expiry = next_expiry;
            let _ = self.requests.send(DetailRequest::WakeAt(next_expiry));
        }
    }
}

pub(super) fn expire_image_detail(In(now): In<Instant>, loader: Option<ResMut<DetailLoader>>) {
    let Some(mut loader) = loader else { return };
    if loader.next_expiry.is_some_and(|at| at <= now) {
        loader
            .textures
            .retain(|_, entry| entry.expires_at.is_none_or(|at| at > now));
        loader.update_expiry();
    }
}

fn unused_deadline(current: Option<Instant>, wanted: bool, now: Instant) -> Option<Instant> {
    (!wanted).then(|| current.unwrap_or_else(|| now + IMAGE_CACHE_KEEP_ALIVE))
}

pub(super) fn update_image_detail(
    loader: Option<ResMut<DetailLoader>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut objects: Query<(&BoardImage, &Transform, &mut Sprite)>,
    mut images: ResMut<Assets<Image>>,
) {
    let Some(mut loader) = loader else { return };
    let (camera, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let center = camera.translation.truncate();
    let viewport = Rect::from_center_size(center, window.size() * projection.scale);
    let pixels_per_unit = window.scale_factor() / projection.scale;
    let visible_bounds = |object: &BoardImage, transform: &Transform, sprite: &Sprite| {
        let thumbnail = object.thumbnail.as_ref()?;
        let size = sprite.custom_size?;
        if !(size * pixels_per_unit)
            .cmpgt(thumbnail.size.as_vec2())
            .any()
        {
            return None;
        }
        let bounds = Rect::from_center_size(transform.translation.truncate(), size);
        let visible = viewport.intersect(bounds);
        (!visible.is_empty()).then_some(visible)
    };

    let wanted: HashSet<_> = objects
        .iter()
        .filter(|(object, transform, sprite)| visible_bounds(object, transform, sprite).is_some())
        .map(|(object, ..)| object.asset.as_str())
        .collect();
    let now = Instant::now();
    for (asset, entry) in &mut loader.textures {
        entry.expires_at = unused_deadline(entry.expires_at, wanted.contains(asset.as_str()), now);
    }
    if let Some(loading) = &mut loader.loading {
        loading.expires_at = unused_deadline(
            loading.expires_at,
            wanted.contains(loading.asset.as_str()),
            now,
        );
    }
    loader
        .failed
        .retain(|asset| wanted.contains(asset.as_str()));
    if let Some((LoadingDetail { asset, expires_at }, result)) = loader.take_result() {
        match result {
            Ok(image) if expires_at.is_none_or(|at| at > now) => {
                loader.textures.insert(
                    asset,
                    CachedDetail {
                        handle: images.add(image),
                        expires_at,
                    },
                );
            }
            Err(error) if expires_at.is_none() => {
                warn!("Could not load full-size image {asset}: {error}");
                loader.failed.insert(asset);
            }
            _ => {}
        }
    }
    loader.update_expiry();

    // Keep a single decode in flight so a zoom gesture cannot queue a backlog of originals.
    if loader.loading.is_none() {
        let half_diagonal_squared = viewport.half_size().length_squared();
        let next = objects
            .iter()
            .filter_map(|(object, transform, sprite)| {
                let visible = visible_bounds(object, transform, sprite)?;
                if loader.textures.contains_key(&object.asset)
                    || loader.failed.contains(&object.asset)
                    || object.pending.as_ref().is_some_and(|pending| {
                        !pending.try_lock().is_ok_and(|pixels| pixels.is_none())
                    })
                {
                    return None;
                }

                // Weigh the visible area by its distance from the center relative to the viewport.
                let area = visible.width() * visible.height();
                let distance_squared = visible.center().distance_squared(center);
                let priority = area / (1.0 + distance_squared / half_diagonal_squared);
                Some((priority, &object.asset))
            })
            .max_by(|(left, _), (right, _)| left.total_cmp(right));
        if let Some((_, asset)) = next {
            if loader
                .requests
                .send(DetailRequest::Load(asset.clone()))
                .is_ok()
            {
                loader.loading = Some(LoadingDetail {
                    asset: asset.clone(),
                    expires_at: None,
                });
            } else {
                loader.failed.insert(asset.clone());
            }
        }
    }

    for (object, transform, mut sprite) in &mut objects {
        let Some(thumbnail) = &object.thumbnail else {
            continue;
        };
        let mut texture = &thumbnail.handle;
        if let Some(original) = loader.textures.get(&object.asset)
            && visible_bounds(object, transform, &sprite).is_some()
        {
            texture = &original.handle;
        }
        if sprite.image != *texture {
            sprite.image = texture.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::canvas::images::ImageThumbnail;
    use bevy::asset::AssetPlugin;
    use uuid::Uuid;

    fn test_loader() -> (
        App,
        Entity,
        mpsc::Receiver<DetailRequest>,
        mpsc::Sender<Result<Image>>,
    ) {
        let (requests, jobs) = mpsc::channel();
        let (responses, results) = mpsc::channel();
        let mut app = App::new();
        app.add_plugins(AssetPlugin::default())
            .init_asset::<Image>()
            .insert_resource(DetailLoader {
                requests,
                results: Mutex::new(results),
                loading: None,
                textures: HashMap::new(),
                failed: HashSet::new(),
                next_expiry: None,
            })
            .add_systems(Update, update_image_detail);

        let world = app.world_mut();
        world.spawn((
            PrimaryWindow,
            Window {
                resolution: (800, 600).into(),
                ..default()
            },
        ));
        let camera = world
            .spawn((
                CanvasCamera,
                Transform::default(),
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        (app, camera, jobs, responses)
    }

    fn spawn_image(
        world: &mut World,
        thumbnail: &Handle<Image>,
        asset: &str,
        x: f32,
        size: Vec2,
    ) -> Entity {
        world
            .spawn((
                BoardImage {
                    id: Uuid::new_v4(),
                    asset: asset.into(),
                    pending: None,
                    thumbnail: Some(ImageThumbnail {
                        handle: thumbnail.clone(),
                        size: UVec2::splat(32),
                    }),
                },
                Transform::from_xyz(x, 0.0, 0.0),
                Sprite {
                    custom_size: Some(size),
                    ..Sprite::from_image(thumbnail.clone())
                },
            ))
            .id()
    }

    #[test]
    fn prioritizes_visible_size_and_distance_using_the_latest_camera_position() {
        let (mut app, camera, jobs, responses) = test_loader();
        let world = app.world_mut();
        let thumbnail = world.resource_mut::<Assets<Image>>().add(Image::default());
        for (asset, x, size) in [
            ("offscreen", 1100.0, Vec2::splat(400.0)),
            ("clipped", 690.0, Vec2::new(600.0, 320.0)),
            ("center", 0.0, Vec2::splat(200.0)),
            ("edge", 230.0, Vec2::splat(200.0)),
            ("small", 0.0, Vec2::splat(100.0)),
        ] {
            spawn_image(world, &thumbnail, asset, x, size);
        }

        app.update();
        assert!(matches!(jobs.try_recv(), Ok(DetailRequest::Load(asset)) if asset == "center"));

        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x = 450.0;
        app.update();
        assert!(matches!(jobs.try_recv(), Err(mpsc::TryRecvError::Empty)));
        responses.send(Ok(Image::default())).unwrap();
        app.update();
        assert!(matches!(jobs.try_recv(), Ok(DetailRequest::Load(asset)) if asset == "clipped"));

        app.world_mut()
            .get_mut::<Transform>(camera)
            .unwrap()
            .translation
            .x = 0.0;
        responses.send(Ok(Image::default())).unwrap();
        app.update();
        assert!(matches!(jobs.try_recv(), Ok(DetailRequest::Load(asset)) if asset == "edge"));
    }

    #[test]
    fn retains_full_size_textures_after_pan_and_zoom_until_the_grace_period_expires() {
        let (mut app, camera, jobs, responses) = test_loader();
        let world = app.world_mut();
        let thumbnail = world.resource_mut::<Assets<Image>>().add(Image::default());
        let image = spawn_image(world, &thumbnail, "photo", 0.0, Vec2::splat(200.0));
        app.update();
        assert!(matches!(jobs.try_recv(), Ok(DetailRequest::Load(asset)) if asset == "photo"));

        let pan = |app: &mut App, x| {
            app.world_mut()
                .get_mut::<Transform>(camera)
                .unwrap()
                .translation
                .x = x;
            app.update();
        };
        let zoom = |app: &mut App, scale| {
            let mut projection = app.world_mut().get_mut::<Projection>(camera).unwrap();
            let Projection::Orthographic(projection) = &mut *projection else {
                unreachable!()
            };
            projection.scale = scale;
            app.update();
        };
        let expire = |app: &mut App, now| {
            app.world_mut()
                .run_system_cached_with(expire_image_detail, now)
                .unwrap();
            app.update();
        };
        let sprite_image = |app: &App| app.world().get::<Sprite>(image).unwrap().image.id();

        pan(&mut app, 1_000.0);
        let first_expiry = app
            .world()
            .resource::<DetailLoader>()
            .loading
            .as_ref()
            .unwrap()
            .expires_at
            .unwrap();
        responses.send(Ok(Image::default())).unwrap();
        app.update();
        let cached = &app.world().resource::<DetailLoader>().textures["photo"];
        assert_eq!(cached.expires_at, Some(first_expiry));
        let original = cached.handle.id();
        assert_eq!(sprite_image(&app), thumbnail.id());

        pan(&mut app, 0.0);
        expire(&mut app, first_expiry);
        assert_eq!(sprite_image(&app), original);
        assert!(
            jobs.try_iter()
                .all(|request| matches!(request, DetailRequest::WakeAt(_)))
        );

        let before_zoom = Instant::now();
        zoom(&mut app, 8.0);
        let expiry = app.world().resource::<DetailLoader>().next_expiry.unwrap();
        assert!(expiry >= before_zoom + Duration::from_secs(5));
        assert!(expiry <= Instant::now() + Duration::from_secs(5));
        assert_eq!(sprite_image(&app), thumbnail.id());
        expire(&mut app, expiry - Duration::from_nanos(1));
        assert!(
            app.world()
                .resource::<Assets<Image>>()
                .get(original)
                .is_some()
        );
        expire(&mut app, expiry);
        assert!(
            app.world()
                .resource::<Assets<Image>>()
                .get(original)
                .is_none()
        );

        zoom(&mut app, 1.0);
        assert!(
            jobs.try_iter()
                .any(|request| matches!(request, DetailRequest::Load(asset) if asset == "photo"))
        );
    }

    #[test]
    fn wakes_the_app_at_an_expiry_without_loading_a_texture() {
        let (wake, events) = mpsc::channel();
        let loader = DetailLoader::start(PathBuf::new(), 0, move || {
            let _ = wake.send(());
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_millis(5);
        loader
            .requests
            .send(DetailRequest::WakeAt(Some(deadline)))
            .unwrap();
        events.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(Instant::now() >= deadline);
    }
}
