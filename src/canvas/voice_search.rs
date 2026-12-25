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
    input_focus::{FocusCause, InputFocus},
    prelude::*,
    text::{EditableText, EditableTextSystems, FontCx, LayoutCx, TextEdit},
    window::{PrimaryWindow, RequestRedraw, WindowEvent},
    winit::EventLoopProxyWrapper,
};
use uuid::Uuid;

use super::{
    board_images::{BoardImages, SyncVisibleImages},
    fit_grid_to_window,
    history::HistoryStep,
    image_editing::{EditImages, history_shortcut},
    model::is_model,
    navigate_canvas,
    persistence::{BoardStorage, SearchHit, SearchOutcome, SearchQuery, search_images},
    settings_menu::{SearchLanguage, SettingsMenu, api_key_available},
    setup_canvas,
    text_history::TextHistory,
    video::is_clip,
    window_waker,
};
pub(super) use camera::CameraFlight;
use microphone::{Permission, Recorder, Recording};

#[derive(Component)]
pub(super) struct SearchField;

pub(super) struct VoiceSearchPlugin;

impl Plugin for VoiceSearchPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<VoiceSearch>()
            .init_resource::<CameraFlight>()
            .insert_non_send(VoiceInput::default())
            .add_systems(Startup, panel::spawn.after(setup_canvas))
            .add_systems(
                Update,
                (
                    read_voice_input,
                    panel::sync,
                    panel::style,
                    panel::animate_activity,
                )
                    .chain(),
            )
            .add_systems(
                PostUpdate,
                process_search
                    .after(EditableTextSystems)
                    .before(bevy::ui::UiSystems::PostLayout),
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
    Ready,
    VoiceLoading,
    TextLoading,
    Notice(&'static str),
    Results { hits: Vec<ResultTile> },
}

impl Status {
    fn has_field(&self) -> bool {
        !matches!(
            self,
            Self::Permission | Self::Listening | Self::VoiceLoading
        )
    }

    fn is_busy(&self) -> bool {
        matches!(self, Self::Permission | Self::Listening) || self.is_loading()
    }

    fn is_loading(&self) -> bool {
        matches!(self, Self::VoiceLoading | Self::TextLoading)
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
    draft: Arc<str>,
    history: TextHistory,
    step: Option<HistoryStep>,
    pending: Option<Request>,
    task: Option<SearchTask>,
    modifiers: ButtonInput<KeyCode>,
}

enum Request {
    Voice(Recording),
    Text,
}

struct SearchTask {
    transcript: Option<String>,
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
    mut focus: ResMut<InputFocus>,
    editors: Query<(), super::navigation::Editors>,
    field: Single<(Entity, &mut EditableText), With<SearchField>>,
    storage: Option<Res<BoardStorage>>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
    mut redraw: MessageWriter<RequestRedraw>,
    mut search: ResMut<VoiceSearch>,
    mut input: NonSendMut<VoiceInput>,
    mut field_was_visible: Local<bool>,
) {
    let (window_id, window) = *window;
    let (entity, mut field) = field.into_inner();
    if search.status.is_none() {
        if focus.get() == Some(entity) {
            focus.clear();
        }
        if search.is_changed() {
            input.reset_field(&mut field);
        }
        input.recorder = None;
        input.pending = None;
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
        search.status = Some(if granted {
            Status::Ready
        } else {
            Status::Notice(MIC_DENIED)
        });
    }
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
                if !window.focused || settings.blocks_board_input() {
                    continue;
                }
                if focus.get() == Some(entity) {
                    if pressed && !event.repeat && !field.is_composing() {
                        if matches!(event.key_code, KeyCode::Enter | KeyCode::NumpadEnter) {
                            input.pending = Some(Request::Text);
                        } else if let Some(step) =
                            history_shortcut(event.key_code, &input.modifiers)
                        {
                            input.step = Some(step);
                        }
                    }
                    continue;
                }
                if event.key_code != KeyCode::KeyF {
                    continue;
                }
                if pressed {
                    if !event.repeat
                        && !focus.get().is_some_and(|e| editors.contains(e))
                        && input.modifiers.get_pressed().next().is_none()
                        && input.recorder.is_none()
                    {
                        input.task = None;
                        input.pending = None;
                        input.reset_field(&mut field);
                        search.status = Some(input.start(storage.is_some(), proxy.as_deref()));
                    }
                } else if let Some(recorder) = input.recorder.take() {
                    search.status = Some(match recorder.stop() {
                        Ok(recording) if recording.is_tap() => Status::Ready,
                        Ok(recording) => {
                            input.pending = Some(Request::Voice(recording));
                            Status::VoiceLoading
                        }
                        Err(error) => Status::Notice(error),
                    });
                }
            }
            _ => {}
        }
    }
    let visible = search.status.as_ref().is_some_and(Status::has_field);
    if visible
        && !*field_was_visible
        && window.focused
        && !settings.blocks_board_input()
        && !focus.get().is_some_and(|e| editors.contains(e))
    {
        focus.set(entity, FocusCause::Navigated);
    }
    *field_was_visible = visible;
    if focus.get() == Some(entity) {
        redraw.write(RequestRedraw);
    }
}

// Read the field after Bevy applies typing, paste and IME edits for this frame.
fn process_search(
    mut input: NonSendMut<VoiceInput>,
    mut search: ResMut<VoiceSearch>,
    mut field: Single<&mut EditableText, With<SearchField>>,
    storage: Option<Res<BoardStorage>>,
    settings: Res<SettingsMenu>,
    proxy: Option<Res<EventLoopProxyWrapper>>,
    board: Res<BoardImages>,
    mut images: ResMut<Assets<Image>>,
    mut fonts: ResMut<FontCx>,
    mut layout: ResMut<LayoutCx>,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    let input = &mut *input;
    let voice_loading = matches!(search.status, Some(Status::VoiceLoading));
    if search.status.as_ref().is_some_and(Status::has_field) {
        // Editing a text query supersedes the in-flight request.
        if field.is_composing() {
            input.pending = None;
            input.step = None;
            if input.task.take().is_some() {
                search.status = Some(Status::Ready);
                redraw.write(RequestRedraw);
            }
            return;
        }
        let edit = input.history.capture(&input.draft, &field);
        let restored = input.step.take().and_then(|step| {
            input
                .history
                .step(step, &mut field, &mut fonts, &mut layout)
        });
        if let Some(draft) = restored.or(edit) {
            input.draft = draft;
            input.task = None;
            search.status = Some(Status::Ready);
            redraw.write(RequestRedraw);
        }
    } else if !voice_loading {
        return;
    }
    if let Some(request) = input.pending.take() {
        if input.task.is_some() {
            return;
        }
        if matches!(request, Request::Text) && input.draft.trim().is_empty() {
            search.status = Some(Status::Ready);
        } else {
            let task = storage
                .as_ref()
                .ok_or("The board could not be opened.")
                .and_then(|storage| {
                    submit(
                        request,
                        &input.draft,
                        storage.root(),
                        &board,
                        settings.search_language(),
                        proxy.as_deref(),
                    )
                });
            search.status = Some(match task {
                Ok(task) => {
                    input.task = Some(task);
                    if voice_loading {
                        Status::VoiceLoading
                    } else {
                        Status::TextLoading
                    }
                }
                Err(error) => Status::Notice(error),
            });
        }
        redraw.write(RequestRedraw);
    }

    while let Some(task) = &mut input.task {
        let outcome = match task.response.try_recv() {
            Ok(outcome) => outcome,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Search interrupted."),
        };
        let status = match outcome {
            Ok(SearchOutcome::Transcript(text)) => {
                // Keep the transcript with its request until ranking and previews finish.
                task.transcript = Some(text);
                continue;
            }
            Ok(SearchOutcome::NoSpeech) => Status::Ready,
            Ok(SearchOutcome::NoIndexedImages) => Status::Notice("No indexed images."),
            Ok(SearchOutcome::Found(hits)) => {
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
                Status::Results { hits }
            }
            Err(error) => Status::Notice(error),
        };
        if let Some(text) = task.transcript.take() {
            field.editor_mut().set_text(&text);
            field.queue_edit(TextEdit::TextEnd(false));
            input.draft = Arc::from(text);
            input.history = TextHistory::default();
        }
        search.status = Some(status);
        input.task = None;
        redraw.write(RequestRedraw);
    }
}

impl VoiceInput {
    fn reset_field(&mut self, field: &mut EditableText) {
        field.clear();
        self.draft = Arc::default();
        self.step = None;
        self.history = TextHistory::default();
    }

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
    request: Request,
    draft: &str,
    root: &Path,
    board: &BoardImages,
    language: SearchLanguage,
    proxy: Option<&EventLoopProxyWrapper>,
) -> Result<SearchTask, &'static str> {
    let root = root.to_owned();
    let text = draft.trim().to_owned();
    let candidates = board
        .iter()
        .filter_map(|item| {
            let asset = &item.media()?.path;
            (!is_model(asset) && !is_clip(asset)).then(|| (item.id, asset.clone()))
        })
        .collect();
    let (sender, response) = mpsc::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&cancelled);
    let wake = window_waker(proxy);
    thread::Builder::new()
        .name("board-image-search".into())
        .spawn(move || {
            let query = match request {
                Request::Voice(recording) => recording.speech_wav().map(SearchQuery::Voice),
                Request::Text => Some(SearchQuery::Text(text)),
            };
            let outcome = match query {
                Some(query) => search_images(
                    &root,
                    candidates,
                    query,
                    language,
                    || stop.load(Ordering::Relaxed),
                    |text| {
                        let _ = sender.send(Ok(SearchOutcome::Transcript(text)));
                    },
                ),
                None => Ok(SearchOutcome::NoSpeech),
            };
            if sender.send(outcome).is_ok() {
                wake();
            }
        })
        .map_err(|_| "Could not start image search.")?;
    Ok(SearchTask {
        transcript: None,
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
    use bevy::{
        clipboard::Clipboard,
        input::{
            ButtonState,
            keyboard::{Key, KeyboardInput},
        },
        input_focus::FocusedInput,
        text::apply_text_edits,
        ui_widgets::{Activate, TextInput, TextInputPlugin},
    };

    use crate::canvas::{
        CanvasCamera,
        board_images::{ImageAsset, ImageContent, ImageGeometry, ImageSnapshot},
    };

    use super::*;

    fn test_app() -> (App, Entity, Entity) {
        let mut app = App::new();
        app.add_message::<WindowEvent>()
            .add_message::<RequestRedraw>()
            .init_resource::<Assets<Image>>()
            .init_resource::<BoardImages>()
            .init_resource::<Time<Real>>()
            .init_resource::<Clipboard>()
            .add_systems(PostUpdate, apply_text_edits.in_set(EditableTextSystems))
            .init_resource::<FontCx>()
            .init_resource::<LayoutCx>()
            .init_resource::<InputFocus>()
            .init_resource::<SettingsMenu>()
            .add_plugins(VoiceSearchPlugin);
        let world = app.world_mut();
        // Parley needs a font to map a selection to the Cyrillic text in these tests.
        let font = Font::from_bytes(include_bytes!("../fonts/kurale/Kurale-Regular.ttf").to_vec());
        let mut fonts = world.resource_mut::<FontCx>();
        fonts.collection.register_fonts(font.data, None);
        fonts.set_sans_serif_family("Kurale").unwrap();
        let window = world.spawn((Window::default(), PrimaryWindow)).id();
        let camera = world
            .spawn((
                CanvasCamera,
                Transform::IDENTITY,
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        (app, window, camera)
    }

    fn key(window: Entity, key_code: KeyCode, logical_key: Key) -> KeyboardInput {
        KeyboardInput {
            window,
            key_code,
            logical_key,
            state: ButtonState::Pressed,
            repeat: false,
            text: None,
        }
    }

    fn start_worker(world: &mut World) -> mpsc::Sender<Result<SearchOutcome, &'static str>> {
        let (sender, response) = mpsc::channel();
        world.resource_mut::<VoiceSearch>().status = Some(Status::VoiceLoading);
        world.non_send_mut::<VoiceInput>().task = Some(SearchTask {
            transcript: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            response,
        });
        sender
    }

    #[test]
    fn silent_search_stays_focused_and_enter_uses_the_latest_edit() {
        let (mut app, window, _) = test_app();
        let worker = start_worker(app.world_mut());
        app.update();
        worker.send(Ok(SearchOutcome::NoSpeech)).unwrap();
        app.update();
        app.update();
        let world = app.world_mut();
        assert!(matches!(
            world.resource::<VoiceSearch>().status,
            Some(Status::Ready)
        ));
        let field = world.resource::<InputFocus>().get().unwrap();
        assert!(world.get::<TextInput>(field).is_some());
        assert_eq!(world.get::<EditableText>(field).unwrap().value(), "");
        let enter = WindowEvent::KeyboardInput(key(window, KeyCode::Enter, Key::Enter));
        world.write_message(enter.clone());
        app.update();
        let world = app.world_mut();
        assert!(matches!(
            world.resource::<VoiceSearch>().status,
            Some(Status::Ready)
        ));
        world
            .get_mut::<EditableText>(field)
            .unwrap()
            .queue_edit(TextEdit::Insert("синяя чашка".into()));
        world.write_message(enter);
        app.update();
        let world = app.world_mut();
        assert!(matches!(
            world.resource::<VoiceSearch>().status,
            Some(Status::Notice("The board could not be opened."))
        ));
        assert_eq!(
            world.get::<EditableText>(field).unwrap().value(),
            "синяя чашка"
        );
    }

    #[test]
    fn closing_during_loading_discards_the_transcript() {
        let (mut app, _, _) = test_app();
        let worker = start_worker(app.world_mut());
        worker
            .send(Ok(SearchOutcome::Transcript("лес".into())))
            .unwrap();
        app.update();
        let world = app.world_mut();
        let close = world
            .query::<(Entity, &panel::PanelButton)>()
            .iter(world)
            .find_map(|(id, button)| matches!(button, panel::PanelButton::Close).then_some(id))
            .unwrap();
        world.trigger(Activate { entity: close });
        app.update();
        assert!(worker.send(Ok(SearchOutcome::Found(vec![]))).is_err());
        let world = app.world_mut();
        assert!(world.resource::<VoiceSearch>().status.is_none());
        assert_eq!(
            world
                .query_filtered::<&EditableText, With<SearchField>>()
                .single(world)
                .unwrap()
                .value(),
            ""
        );
    }

    #[test]
    fn typing_supersedes_late_results_and_can_be_undone_and_redone() {
        use crate::canvas::image_editing::tests::queue_history_key;
        let (mut app, window, _) = test_app();
        let worker = start_worker(app.world_mut());
        worker
            .send(Ok(SearchOutcome::Transcript("красный дом".into())))
            .unwrap();
        worker.send(Ok(SearchOutcome::Found(vec![]))).unwrap();
        app.update();
        app.update();
        let world = app.world_mut();
        let field = world
            .query_filtered::<Entity, With<SearchField>>()
            .single(world)
            .unwrap();
        assert_eq!(world.resource::<InputFocus>().get(), Some(field));
        let worker = start_worker(world);
        world.resource_mut::<VoiceSearch>().status = Some(Status::TextLoading);
        let mut text = world.get_mut::<EditableText>(field).unwrap();
        assert_eq!(text.value(), "красный дом");
        text.queue_edit(TextEdit::SelectAll);
        text.queue_edit(TextEdit::Insert("синий дом".into()));
        worker.send(Ok(SearchOutcome::Found(vec![]))).unwrap();
        app.update();
        assert!(matches!(
            app.world().resource::<VoiceSearch>().status,
            Some(Status::Ready)
        ));
        for (step, expected) in [
            (HistoryStep::Undo, "красный дом"),
            (HistoryStep::Redo, "синий дом"),
        ] {
            queue_history_key(&mut app, window, step);
            app.update();
            assert_eq!(
                app.world().get::<EditableText>(field).unwrap().value(),
                expected
            );
        }
    }

    #[test]
    fn clipboard_shortcuts_with_a_cyrillic_layout_target_the_field() {
        let mut app = App::new();
        app.add_plugins(TextInputPlugin)
            .init_resource::<InputFocus>()
            .init_resource::<ButtonInput<Key>>();
        let world = app.world_mut();
        let field = world.spawn((SearchField, TextInput)).id();
        let window = world.spawn_empty().id();
        world
            .resource_mut::<InputFocus>()
            .set(field, FocusCause::Navigated);
        world
            .resource_mut::<ButtonInput<Key>>()
            .press(if cfg!(target_os = "macos") {
                Key::Super
            } else {
                Key::Control
            });
        for (code, letter) in [
            (KeyCode::KeyA, "ф"),
            (KeyCode::KeyC, "с"),
            (KeyCode::KeyX, "ч"),
            (KeyCode::KeyV, "м"),
        ] {
            world.trigger(FocusedInput::new(
                field,
                key(window, code, Key::Character(letter.into())),
                window,
            ));
        }
        // Check the queued operations without reading or changing the system clipboard.
        assert!(matches!(
            world
                .get::<EditableText>(field)
                .unwrap()
                .pending_edits
                .as_slice(),
            [
                TextEdit::SelectAll,
                TextEdit::Copy,
                TextEdit::Cut,
                TextEdit::Paste
            ]
        ));
    }

    #[test]
    fn recording_requests_redraw_and_resets_the_scale_for_loading() {
        let (mut app, _, _) = test_app();
        app.world_mut().resource_mut::<VoiceSearch>().status = Some(Status::Listening);
        app.update();
        let world = app.world_mut();
        let mut indicator = world.query_filtered::<&UiTransform, With<panel::Activity>>();
        assert_eq!(indicator.single(world).unwrap().scale, Vec2::splat(0.5));
        assert!(!world.resource::<Messages<RequestRedraw>>().is_empty());
        let _worker = start_worker(world);
        app.update();
        assert_eq!(indicator.single(app.world()).unwrap().scale, Vec2::ONE);
    }

    #[test]
    fn shows_worker_results_navigates_and_closes_in_the_update_schedule() {
        let (mut app, _, camera) = test_app();
        let world = app.world_mut();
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
        let sender = start_worker(world);
        app.update();
        let world = app.world_mut();
        let search = world.resource::<VoiceSearch>();
        assert!(search.covers(Vec2::new(20.0, 20.0), 800.0));
        assert!(!search.covers(Vec2::new(20.0, 150.0), 800.0));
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

        let transcript = "blue cup";
        sender
            .send(Ok(SearchOutcome::Transcript(transcript.into())))
            .unwrap();
        app.world_mut()
            .resource_mut::<Time<Real>>()
            .advance_by(std::time::Duration::from_millis(100));
        app.update();
        app.update();
        let world = app.world_mut();
        let (field, node) = world
            .query_filtered::<(&EditableText, &Node), With<SearchField>>()
            .single(world)
            .unwrap();
        assert_eq!(field.value(), "");
        assert_eq!(node.display, Display::None);
        assert!(world.resource::<InputFocus>().get().is_none());
        assert_ne!(
            world
                .query_filtered::<&UiTransform, With<panel::Activity>>()
                .single(world)
                .unwrap()
                .rotation,
            Rot2::IDENTITY
        );
        sender
            .send(Ok(SearchOutcome::Found(vec![SearchHit {
                id,
                asset,
                thumbnail: Some(Image::default()),
            }])))
            .unwrap();
        app.update();
        app.update();
        let world = app.world_mut();
        let (query, node) = world
            .query_filtered::<(&EditableText, &Node), With<SearchField>>()
            .single(world)
            .unwrap();
        assert_eq!(query.value().to_string(), transcript);
        assert_eq!(node.display, Display::Flex);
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
            .query_filtered::<&EditableText, With<SearchField>>()
            .single(world)
            .unwrap();
        assert!(query.value().to_string().is_empty());
    }
}
