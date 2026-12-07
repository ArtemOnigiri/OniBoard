mod camera;
mod microphone;
mod panel;

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

use bevy::{
    input_focus::InputFocus,
    prelude::*,
    window::{PrimaryWindow, WindowEvent},
    winit::EventLoopProxyWrapper,
};
use uuid::Uuid;

use super::{
    board_images::{BoardImages, SyncVisibleImages},
    fit_grid_to_window,
    image_editing::EditImages,
    model::is_model,
    navigate_canvas,
    persistence::{BoardStorage, SearchHit, SearchOutcome, search_images},
    settings_menu::{SettingsMenu, api_key_available},
    setup_canvas,
    shader::ShaderEditor,
    video::is_video,
    window_waker,
};
pub(super) use camera::CameraFlight;
use microphone::{Permission, Recorder, Recording};

pub(super) struct VoiceSearchPlugin;

impl Plugin for VoiceSearchPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<VoiceSearch>()
            .init_resource::<CameraFlight>()
            .insert_non_send(VoiceInput::default())
            .add_systems(Startup, panel::spawn.after(setup_canvas))
            .add_systems(
                Update,
                (read_voice_input, panel::sync, panel::style).chain(),
            )
            .add_systems(
                Update,
                camera::fly_to_result
                    .after(navigate_canvas)
                    .before(fit_grid_to_window)
                    .before(EditImages)
                    .before(SyncVisibleImages),
            );
    }
}

#[derive(Resource, Default)]
pub(super) struct VoiceSearch {
    status: Option<Status>,
}

impl VoiceSearch {
    pub(super) fn covers(&self, position: Vec2, window_width: f32) -> bool {
        self.status.as_ref().is_some_and(|status| {
            position.cmpge(Vec2::ZERO).all()
                && position.x < panel::width(window_width, status)
                && panel::height(status).is_none_or(|height| position.y < height)
        })
    }

    pub(super) fn covers_cursor(&self, window: &Window) -> bool {
        window
            .cursor_position()
            .is_some_and(|position| self.covers(position, window.width()))
    }

    fn width(&self, window: &Window) -> f32 {
        self.status.as_ref().map_or(0.0, |status| match status {
            Status::Results { .. } => panel::width(window.width(), status),
            _ => 0.0,
        })
    }
}

enum Status {
    Permission,
    Listening,
    Working,
    Notice(&'static str),
    Results {
        transcript: String,
        hits: Vec<ResultTile>,
    },
}

impl Status {
    fn is_busy(&self) -> bool {
        matches!(self, Self::Permission | Self::Listening | Self::Working)
    }
}

struct ResultTile {
    id: Uuid,
    asset: String,
    thumbnail: Option<(Handle<Image>, Vec2)>,
}

#[derive(Default)]
struct VoiceInput {
    recorder: Option<Recorder>,
    permission: Option<mpsc::Receiver<bool>>,
    task: Option<SearchTask>,
    modifiers: ButtonInput<KeyCode>,
}

struct SearchTask {
    cancelled: Arc<AtomicBool>,
    response: mpsc::Receiver<Result<SearchOutcome, &'static str>>,
}

impl Drop for SearchTask {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

const KEY_MISSING: &str = "OpenAI API key missing.";
const MIC_DENIED: &str = "Microphone access denied.";
const MODIFIERS: [KeyCode; 8] = [
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::SuperLeft,
    KeyCode::SuperRight,
    KeyCode::AltLeft,
    KeyCode::AltRight,
    KeyCode::ShiftLeft,
    KeyCode::ShiftRight,
];

fn read_voice_input(
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    mut events: MessageReader<WindowEvent>,
    settings: Res<SettingsMenu>,
    focus: Res<InputFocus>,
    editors: Query<(), Or<(With<ShaderEditor>, With<super::text::TextEditor>)>>,
    storage: Option<Res<BoardStorage>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
    board: Res<BoardImages>,
    mut images: ResMut<Assets<Image>>,
    mut search: ResMut<VoiceSearch>,
    mut input: NonSendMut<VoiceInput>,
) {
    let (window_id, window) = *window;
    if search.status.is_none() {
        input.recorder = None;
        input.task = None;
    }
    if !window.focused {
        input.modifiers.reset_all();
    }
    if input.recorder.is_some() && (!window.focused || settings.blocks_board_input()) {
        input.cancel_recording(&mut search);
    }
    if input.recorder.as_ref().is_some_and(Recorder::failed) {
        input.recorder = None;
        search.status = Some(Status::Notice("Microphone disconnected."));
    }
    if let Some(granted) = input.poll_permission()
        && matches!(search.status, Some(Status::Permission))
    {
        search.status = (!granted).then_some(Status::Notice(MIC_DENIED));
    }
    let typing = focus.get().is_some_and(|entity| editors.contains(entity));
    for event in events.read() {
        match event {
            WindowEvent::WindowFocused(event) if event.window == window_id && !event.focused => {
                input.modifiers.reset_all();
                if input.recorder.is_some() {
                    input.cancel_recording(&mut search);
                }
            }
            WindowEvent::KeyboardInput(event) if event.window == window_id => {
                let pressed = event.state.is_pressed();
                if MODIFIERS.contains(&event.key_code) {
                    if pressed {
                        input.modifiers.press(event.key_code);
                    } else {
                        input.modifiers.release(event.key_code);
                    }
                }
                if event.key_code != KeyCode::KeyF
                    || !window.focused
                    || settings.blocks_board_input()
                {
                    continue;
                }
                if pressed {
                    if !event.repeat
                        && !typing
                        && input.modifiers.get_pressed().next().is_none()
                        && input.recorder.is_none()
                    {
                        input.task = None;
                        search.status = Some(input.start(storage.is_some(), proxy.as_deref()));
                    }
                } else if let Some(recorder) = input.recorder.take() {
                    match recorder.stop() {
                        Ok(recording) => {
                            let task = storage
                                .as_ref()
                                .ok_or("The board could not be opened.")
                                .and_then(|storage| {
                                    submit(recording, storage.root(), &board, proxy.as_deref())
                                });
                            match task {
                                Ok(task) => {
                                    input.task = Some(task);
                                    search.status = Some(Status::Working);
                                }
                                Err(error) => search.status = Some(Status::Notice(error)),
                            }
                        }
                        Err(error) => search.status = Some(Status::Notice(error)),
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(task) = &input.task {
        let outcome = match task.response.try_recv() {
            Ok(outcome) => outcome,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Search interrupted."),
        };
        input.task = None;
        search.status = match outcome {
            Ok(SearchOutcome::NoSpeech) => None,
            Ok(SearchOutcome::NoIndexedImages) => Some(Status::Notice("No indexed images.")),
            Ok(SearchOutcome::Found { transcript, hits }) => {
                let hits = hits
                    .into_iter()
                    .filter(|hit| matches_asset(&board, hit.id, &hit.asset))
                    .map(|hit: SearchHit| ResultTile {
                        id: hit.id,
                        asset: hit.asset,
                        thumbnail: hit.thumbnail.map(|image| {
                            let size = image.size().as_vec2();
                            (images.add(image), size)
                        }),
                    })
                    .collect();
                Some(Status::Results { transcript, hits })
            }
            Err(error) => Some(Status::Notice(error)),
        };
    }
}

impl VoiceInput {
    fn start(&mut self, has_board: bool, proxy: Option<&EventLoopProxyWrapper>) -> Status {
        if !has_board {
            return Status::Notice("The board could not be opened.");
        }
        match api_key_available() {
            Ok(true) => {}
            Ok(false) => return Status::Notice(KEY_MISSING),
            Err(error) => return Status::Notice(error),
        }
        if self.permission.is_some() {
            return Status::Permission;
        }
        match microphone::permission(window_waker(proxy)) {
            Permission::Granted => match Recorder::start(window_waker(proxy)) {
                Ok(recorder) => {
                    self.recorder = Some(recorder);
                    Status::Listening
                }
                Err(error) => Status::Notice(error),
            },
            #[cfg(target_os = "macos")]
            Permission::Denied => Status::Notice(MIC_DENIED),
            #[cfg(target_os = "macos")]
            Permission::Pending(permission) => {
                self.permission = Some(permission);
                Status::Permission
            }
        }
    }

    fn poll_permission(&mut self) -> Option<bool> {
        let permission = self.permission.as_ref()?;
        let granted = match permission.try_recv() {
            Ok(granted) => granted,
            Err(mpsc::TryRecvError::Disconnected) => false,
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        self.permission = None;
        Some(granted)
    }

    fn cancel_recording(&mut self, search: &mut VoiceSearch) {
        if self.recorder.take().is_some() {
            search.status = None;
        }
    }
}

fn submit(
    recording: Recording,
    root: &Path,
    board: &BoardImages,
    proxy: Option<&EventLoopProxyWrapper>,
) -> Result<SearchTask, &'static str> {
    let root = root.to_owned();
    let candidates = board
        .iter()
        .filter_map(|item| {
            let asset = &item.media()?.path;
            (!is_model(asset) && !is_video(asset)).then(|| (item.id, asset.clone()))
        })
        .collect();
    let (sender, response) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancelled);
    let wake = window_waker(proxy);
    thread::Builder::new()
        .name("board-voice-search".into())
        .spawn(move || {
            let outcome = match recording.into_wav() {
                Some(wav) => search_images(&root, candidates, wav, || stop.load(Ordering::Relaxed)),
                None => Ok(SearchOutcome::NoSpeech),
            };
            if sender.send(outcome).is_ok() {
                wake();
            }
        })
        .map_err(|_| "Could not start voice search.")?;
    Ok(SearchTask {
        cancelled,
        response,
    })
}

fn matches_asset(board: &BoardImages, id: Uuid, asset: &str) -> bool {
    board
        .get(id)
        .and_then(|item| item.media())
        .is_some_and(|media| media.path == asset)
}

#[cfg(test)]
mod tests {
    use bevy::{ui_widgets::Activate, window::RequestRedraw};

    use crate::canvas::{
        CanvasCamera,
        board_images::{ImageAsset, ImageContent, ImageGeometry, ImageSnapshot},
    };

    use super::*;

    #[test]
    fn shows_worker_results_navigates_and_closes_in_the_update_schedule() {
        let mut app = App::new();
        app.add_message::<WindowEvent>()
            .add_message::<RequestRedraw>()
            .init_resource::<Assets<Image>>()
            .init_resource::<BoardImages>()
            .init_resource::<InputFocus>()
            .init_resource::<SettingsMenu>()
            .add_plugins(VoiceSearchPlugin);
        let world = app.world_mut();
        world.spawn((Window::default(), PrimaryWindow));
        let camera = world
            .spawn((
                CanvasCamera,
                Transform::IDENTITY,
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        let id = Uuid::new_v4();
        let asset = "assets/img/thumbnail.png".to_owned();
        world.resource_mut::<BoardImages>().insert(ImageSnapshot {
            id,
            content: ImageContent::Media(Arc::new(ImageAsset {
                path: asset.clone(),
                pending: None,
            })),
            geometry: ImageGeometry {
                translation: Vec3::X * 1500.0,
                size: Vec2::splat(80.0),
            },
            playback: Default::default(),
            orbit: Default::default(),
            code_hidden: false,
        });
        let (sender, response) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        world.resource_mut::<VoiceSearch>().status = Some(Status::Working);
        world.non_send_mut::<VoiceInput>().task = Some(SearchTask {
            cancelled,
            response,
        });
        app.update();
        let world = app.world_mut();
        let search = world.resource::<VoiceSearch>();
        assert!(search.covers(Vec2::new(20.0, 20.0), 800.0));
        assert!(!search.covers(Vec2::new(20.0, 100.0), 800.0));
        let activity = world
            .query_filtered::<&Node, With<panel::Activity>>()
            .single(world)
            .unwrap();
        assert_eq!(activity.display, Display::Flex);
        let notice = world
            .query_filtered::<&Node, With<panel::NoticeText>>()
            .single(world)
            .unwrap();
        assert_eq!(notice.display, Display::None);

        let transcript = "синяя чашка";
        sender
            .send(Ok(SearchOutcome::Found {
                transcript: transcript.into(),
                hits: vec![SearchHit {
                    id,
                    asset,
                    thumbnail: Some(Image::default()),
                }],
            }))
            .unwrap();
        app.update();

        let world = app.world_mut();
        let (query, parent) = world
            .query_filtered::<(&Text, &ChildOf), With<panel::TranscriptText>>()
            .single(world)
            .unwrap();
        assert_eq!(query.0, transcript);
        assert_eq!(
            world.get::<Node>(parent.parent()).unwrap().display,
            Display::Flex
        );
        let activity = world
            .query_filtered::<&Node, With<panel::Activity>>()
            .single(world)
            .unwrap();
        assert_eq!(activity.display, Display::None);
        let mut buttons = world.query::<(Entity, &panel::PanelButton, &Node)>();
        let hit = buttons
            .iter(world)
            .find_map(|(entity, button, node)| {
                matches!(button, panel::PanelButton::Hit(0)).then(|| {
                    assert_eq!(node.display, Display::Flex);
                    entity
                })
            })
            .unwrap();
        world.trigger(Activate { entity: hit });
        app.update();
        assert!(!app.world().resource::<Messages<RequestRedraw>>().is_empty());
        assert_eq!(
            app.world().get::<Transform>(camera).unwrap().translation,
            Vec3::ZERO
        );

        let world = app.world_mut();
        let close = buttons
            .iter(world)
            .find_map(|(entity, button, _)| {
                matches!(button, panel::PanelButton::Close).then_some(entity)
            })
            .unwrap();
        world.trigger(Activate { entity: close });
        app.update();
        let world = app.world_mut();
        let panel = world
            .query_filtered::<&Node, With<panel::Panel>>()
            .single(world)
            .unwrap();
        assert_eq!(panel.display, Display::None);
        let query = world
            .query_filtered::<&Text, With<panel::TranscriptText>>()
            .single(world)
            .unwrap();
        assert!(query.0.is_empty());
    }
}
