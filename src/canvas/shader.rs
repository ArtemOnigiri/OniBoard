mod code_view;
mod editor;
mod glsl;
mod indent;
mod input;
mod preview;
mod text_history;
mod word_select;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use bevy::{
    input::{
        keyboard::{Key, KeyboardInput},
        mouse::{MouseScrollUnit, MouseWheel},
    },
    input_focus::{FocusedInput, InputFocus, InputFocusSystems},
    picking::PickingSystems,
    prelude::*,
    text::EditableTextSystems,
    ui::UiSystems,
    window::{PrimaryWindow, RequestRedraw},
};
use chrono::{Datelike, Timelike};
use uuid::Uuid;

use super::{
    CanvasCamera,
    board_images::{
        BoardImages, ImageContent, ImageGeometry, ImageLayers, ImageSnapshot, SyncVisibleImages,
    },
    history::{ImageEdit, ImageHistory},
    video::{control_icon, pause_distance, play_distance},
};
use editor::EditorSurface;
use preview::{Preview, Program};
pub(super) use text_history::{ShaderHistory, ShaderHistoryStep, save_source};

/// The header's share of the item height. A model's header matches a shader's.
pub(super) const HEADER_SHARE: f32 = 1.0 / 16.0;
pub(super) const FRAME_COLOR: Color = Color::srgb_u8(52, 53, 58);
/// The header icons' share of the header height.
const ICON_SHARE: f32 = 0.85;
/// The code toggle icon's opacity while the code is hidden.
const HIDDEN_CODE_ICON_ALPHA: f32 = 0.45;

pub(super) struct ShaderItemPlugin;

impl Plugin for ShaderItemPlugin {
    fn build(&self, app: &mut App) {
        preview::install(app);
        app.init_resource::<PlaybackIcons>()
            .add_message::<ShaderCompile>()
            .add_systems(
                First,
                input::drive_editor_pointer
                    .after(super::settings_menu::SettingsInput)
                    .after(PickingSystems::Input)
                    .before(PickingSystems::PostInput),
            )
            .configure_sets(
                PreUpdate,
                PickingSystems::Last.before(InputFocusSystems::Dispatch),
            )
            .add_systems(
                Update,
                (
                    spawn_views,
                    editor::sync_editor_views,
                    // Zoom changes the editor's font and padding here, before UI layout, so the
                    // layers follow in the same frame. The PostUpdate run catches typing and scrolling.
                    code_view::sync_code_layers,
                    preview::sync_preview_targets,
                    sync_views,
                )
                    .chain()
                    .after(SyncVisibleImages),
            )
            .add_systems(
                PostUpdate,
                (save_source, code_view::sync_code_layers)
                    .after(EditableTextSystems)
                    .before(UiSystems::PostLayout),
            )
            .add_observer(despawn_editor);
    }
}

#[derive(Component)]
pub(super) struct ShaderItem {
    pub id: Uuid,
}

#[derive(Component)]
pub(super) struct ShaderEditor(pub Uuid);

#[derive(Component)]
struct ShaderView {
    editor: EditorSurface,
    /// Header, preview, playback icon and code toggle icon sprites.
    panels: [Entity; 4],
    /// The source last compiled. Edits compile when the editor loses focus or on
    /// Cmd+Enter (Ctrl+Enter), not while typing.
    source: Arc<str>,
    compile: bool,
    compile_error: Option<glsl::CompileError>,
    /// Shader time; it only advances while playing.
    elapsed: Duration,
    last_frame: Option<Instant>,
    frame: i32,
    /// The preview view last drawn, see [`Preview::view`].
    drawn: Option<(UVec2, Vec2, Vec2)>,
    mouse: PreviewMouse,
    /// Shaders open paused and render one still frame until played.
    playing: bool,
}

/// Compiles a shader's current source although its editor keeps the focus.
#[derive(Message)]
pub(super) struct ShaderCompile(pub Uuid);

/// Cmd+Enter (Ctrl+Enter) in an editor compiles its shader.
fn on_compile_key(
    mut event: On<FocusedInput<KeyboardInput>>,
    editors: Query<&ShaderEditor>,
    keys: Res<ButtonInput<Key>>,
    mut compile: MessageWriter<ShaderCompile>,
) {
    let (key, pressed, repeat) = (
        event.input.logical_key.clone(),
        event.input.state.is_pressed(),
        event.input.repeat,
    );
    if key != Key::Enter
        || !keys.any_pressed([Key::Super, Key::Control])
        || keys.any_pressed([Key::Alt, Key::Shift])
    {
        return;
    }
    event.propagate(false);
    if pressed
        && !repeat
        && let Ok(editor) = editors.get(event.focused_entity)
    {
        compile.write(ShaderCompile(editor.0));
    }
}

/// Toggles a shader preview between playing and paused.
#[derive(Message)]
pub(super) struct ShaderPlayback(pub Uuid);

#[derive(Resource)]
struct PlaybackIcons {
    play: Handle<Image>,
    pause: Handle<Image>,
    code: Handle<Image>,
}

impl FromWorld for PlaybackIcons {
    fn from_world(world: &mut World) -> Self {
        let mut images = world.resource_mut::<Assets<Image>>();
        Self {
            play: images.add(control_icon(play_distance)),
            pause: images.add(control_icon(pause_distance)),
            code: images.add(control_icon(code_distance)),
        }
    }
}

/// A `</>` sign in the 24-point icon space of [`control_icon`].
fn code_distance(x: f32, y: f32) -> f32 {
    let point = Vec2::new(x, y);
    let segment = |a: Vec2, b: Vec2| {
        let along = b - a;
        let t = ((point - a).dot(along) / along.length_squared()).clamp(0.0, 1.0);
        point.distance(a + along * t)
    };
    [
        (Vec2::new(8.0, 7.0), Vec2::new(3.0, 12.0)),
        (Vec2::new(3.0, 12.0), Vec2::new(8.0, 17.0)),
        (Vec2::new(16.0, 7.0), Vec2::new(21.0, 12.0)),
        (Vec2::new(21.0, 12.0), Vec2::new(16.0, 17.0)),
        (Vec2::new(14.0, 5.0), Vec2::new(10.0, 19.0)),
    ]
    .into_iter()
    .map(|(a, b)| segment(a, b))
    .fold(f32::INFINITY, f32::min)
        - 1.25
}

#[derive(Message)]
pub(super) enum ShaderMouse {
    Press(Uuid, Vec2),
    Move(Uuid, Vec2),
    Release(Uuid),
}

#[derive(Default)]
struct PreviewMouse {
    position: Vec2,
    origin: Option<Vec2>,
    held: bool,
    clicked: bool,
}

impl PreviewMouse {
    fn uniforms(&mut self) -> Vec4 {
        let origin = self.origin.unwrap_or_default();
        let down = if self.held {
            origin.x.max(f32::EPSILON)
        } else {
            -origin.x
        };
        let click = if self.clicked {
            origin.y.max(f32::EPSILON)
        } else {
            -origin.y
        };
        self.clicked = false;
        self.position.extend(down).extend(click)
    }
}

pub(super) fn add_shader(
    center: Vec2,
    window: Vec2,
    scale: f32,
    board: &mut BoardImages,
    layers: &mut ImageLayers,
    history: &mut ImageHistory,
) -> Uuid {
    let preferred_size = Vec2::new(960.0, 384.0);
    let fit = (window * 0.8 / preferred_size).min_element().min(1.0);
    let item = ImageSnapshot {
        id: Uuid::new_v4(),
        content: ImageContent::Shader(Arc::from(glsl::DEFAULT_SOURCE)),
        geometry: ImageGeometry {
            translation: center.extend(layers.next()),
            size: preferred_size * fit * super::NEW_ITEM_SCALE * scale,
        },
        playback: default(),
        orbit: default(),
        code_hidden: false,
    };
    let id = item.id;
    board.insert(item.clone());
    history.record(ImageEdit::Insert(vec![item]));
    id
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ShaderPanel {
    Editor,
    Preview,
    Playback,
    CodeToggle,
}

/// Header, editor and preview rects. With the code hidden the item is only the preview's half
/// (see [`BoardImages::toggle_shader_code`]), so the editor is empty and the preview fills it.
fn panel_rects(geometry: ImageGeometry, code_hidden: bool) -> [Rect; 3] {
    let bounds = geometry.rect();
    let divider = if code_hidden {
        bounds.min.x
    } else {
        bounds.center().x
    };
    let seam = bounds.max.y - bounds.height() * HEADER_SHARE;
    [
        Rect::from_corners(Vec2::new(bounds.min.x, seam), bounds.max),
        Rect::from_corners(bounds.min, Vec2::new(divider, seam)),
        Rect::from_corners(
            Vec2::new(divider, bounds.min.y),
            Vec2::new(bounds.max.x, seam),
        ),
    ]
}

/// The play/pause button at the right end of the header, above the preview.
fn playback_rect(header: Rect) -> Rect {
    Rect::from_corners(
        Vec2::new(header.max.x - header.height(), header.min.y),
        header.max,
    )
}

/// The code show/hide button, left of the play/pause button.
fn code_toggle_rect(header: Rect) -> Rect {
    let playback = playback_rect(header);
    Rect::from_corners(
        Vec2::new(playback.min.x - header.height(), header.min.y),
        Vec2::new(playback.min.x, header.max.y),
    )
}

pub(super) fn panel_at(board: &BoardImages, point: Vec2) -> Option<(Uuid, ShaderPanel)> {
    let item = board.at(point)?;
    item.shader()?;
    let code_hidden = item.code_hidden;
    let [header, editor, preview] = panel_rects(item.geometry, code_hidden);
    if playback_rect(header).contains(point) {
        Some((item.id, ShaderPanel::Playback))
    } else if code_toggle_rect(header).contains(point) {
        Some((item.id, ShaderPanel::CodeToggle))
    } else if !code_hidden && editor.contains(point) {
        Some((item.id, ShaderPanel::Editor))
    } else if preview.contains(point) {
        Some((item.id, ShaderPanel::Preview))
    } else {
        None
    }
}

pub(super) fn editor_scroll(
    geometry: ImageGeometry,
    scroll: &MouseWheel,
    scale: f32,
    scale_factor: f32,
) -> Vec2 {
    let delta = -Vec2::new(scroll.x, scroll.y);
    let height_pixels = panel_rects(geometry, false)[1].height() / (scale / scale_factor);
    let editor_scale = editor::EditorScale::new(height_pixels);
    match scroll.unit {
        MouseScrollUnit::Line => {
            delta * 24.0 * (editor_scale.raster_font_pixels / editor::BASE_FONT_PIXELS)
        }
        MouseScrollUnit::Pixel => delta / editor_scale.screen_per_layout_pixel,
    }
}

fn spawn_views(
    mut commands: Commands,
    board: Res<BoardImages>,
    mut images: ResMut<Assets<Image>>,
    icons: Res<PlaybackIcons>,
    items: Query<(Entity, &ShaderItem), Added<ShaderItem>>,
) {
    for (entity, item) in &items {
        let Some(source) = board.get(item.id).and_then(ImageSnapshot::shader) else {
            continue;
        };
        let preview = Preview::new(&mut images);
        let editor = EditorSurface::spawn(&mut commands, &mut images, entity, item.id, source);

        let panels = [
            Sprite::from_color(FRAME_COLOR, Vec2::ONE),
            Sprite::from_image(preview.target.clone()),
            Sprite::from_image(icons.play.clone()),
            Sprite::from_image(icons.code.clone()),
        ]
        .map(|sprite| {
            commands
                .spawn((sprite, Pickable::IGNORE, ChildOf(entity)))
                .id()
        });
        commands.entity(entity).insert((
            Transform::default(),
            Visibility::default(),
            ShaderView {
                editor,
                panels,
                source: Arc::clone(source),
                compile: true,
                compile_error: None,
                elapsed: Duration::ZERO,
                last_frame: None,
                frame: 0,
                drawn: None,
                mouse: default(),
                playing: false,
            },
            preview,
        ));
    }
}

fn despawn_editor(
    remove: On<Remove<ShaderView>>,
    views: Query<&ShaderView>,
    mut focus: ResMut<InputFocus>,
    mut commands: Commands,
) {
    if let Ok(view) = views.get(remove.entity) {
        if focus.get() == Some(view.editor.input) {
            focus.clear();
        }
        commands.entity(view.editor.root).try_despawn();
    }
}

fn sync_views(
    board: Res<BoardImages>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut focus: ResMut<InputFocus>,
    editors: Query<(), With<ShaderEditor>>,
    mut redraw: MessageWriter<RequestRedraw>,
    mut input: MessageReader<ShaderMouse>,
    mut playback: MessageReader<ShaderPlayback>,
    mut compiles: MessageReader<ShaderCompile>,
    icons: Res<PlaybackIcons>,
    mut views: Query<(&ShaderItem, &mut ShaderView, &mut Preview)>,
    mut panels: Query<(&mut Transform, &mut Sprite)>,
    mut diagnostics: Query<(&mut Node, &mut Text)>,
) {
    let events: Vec<_> = input.read().collect();
    let toggles: Vec<_> = playback.read().map(|toggle| toggle.0).collect();
    let compiles: Vec<_> = compiles.read().map(|compile| compile.0).collect();
    let now = Instant::now();
    let mut date = None;
    let mut needs_redraw = focus.get().is_some_and(|entity| editors.contains(entity));
    for (item, mut view, mut preview) in &mut views {
        let Some(item) = board.get(item.id) else {
            continue;
        };
        let Some(source) = item.shader() else {
            continue;
        };
        let code_hidden = item.code_hidden;
        // Hiding the code also takes the keyboard away from its editor.
        if code_hidden && focus.get() == Some(view.editor.input) {
            focus.clear();
        }
        if toggles.iter().filter(|&&id| id == item.id).count() % 2 == 1 {
            view.playing = !view.playing;
            // Time resumes where it stopped instead of jumping over the pause.
            view.last_frame = None;
        }
        let [header_rect, _, preview_rect] = panel_rects(item.geometry, code_hidden);
        let depth = item.geometry.translation.z;
        let step = if depth < 100.0 {
            0.001
        } else {
            depth.next_up() - depth
        };
        let icon_rect =
            |button: Rect| Rect::from_center_size(button.center(), button.size() * ICON_SHARE);
        // The preview sprite follows its on-screen part in `preview::sync_preview_targets`.
        let playback_icon = icon_rect(playback_rect(header_rect));
        let code_icon = icon_rect(code_toggle_rect(header_rect));
        let layout = [
            (view.panels[0], header_rect, depth),
            (view.panels[2], playback_icon, depth + step),
            (view.panels[3], code_icon, depth + step),
        ];
        for (panel, rect, z) in layout {
            if let Ok((mut transform, sprite)) = panels.get_mut(panel) {
                transform.set_if_neq(Transform::from_translation(rect.center().extend(z)));
                sprite
                    .map_unchanged(|sprite| &mut sprite.custom_size)
                    .set_if_neq(Some(rect.size()));
            }
        }
        if let Ok((_, mut sprite)) = panels.get_mut(view.panels[2]) {
            let icon = if view.playing {
                &icons.pause
            } else {
                &icons.play
            };
            if sprite.image != *icon {
                sprite.image = icon.clone();
            }
        }
        if let Ok((_, sprite)) = panels.get_mut(view.panels[3]) {
            let alpha = if code_hidden {
                HIDDEN_CODE_ICON_ALPHA
            } else {
                1.0
            };
            sprite
                .map_unchanged(|sprite| &mut sprite.color)
                .set_if_neq(Color::WHITE.with_alpha(alpha));
        }
        let resolution = preview.resolution;
        let coords = |point| (point - preview_rect.min) / preview_rect.size() * resolution;
        for event in &events {
            match **event {
                ShaderMouse::Press(id, point) if id == item.id => {
                    let position = coords(point);
                    view.mouse.position = position;
                    view.mouse.origin = Some(position);
                    view.mouse.held = true;
                    view.mouse.clicked = true;
                }
                ShaderMouse::Move(id, point) if id == item.id && view.mouse.held => {
                    view.mouse.position = coords(preview_rect.clamp_point(point));
                }
                ShaderMouse::Release(id) if id == item.id => view.mouse.held = false,
                _ => {}
            }
        }
        let editing = focus.get() == Some(view.editor.input);
        if !Arc::ptr_eq(&view.source, source) && (!editing || compiles.contains(&item.id)) {
            view.source = Arc::clone(source);
            view.compile = true;
        }
        if view.compile {
            view.compile = false;
            match glsl::compile(source) {
                Ok(wgsl) => {
                    preview.program = Some(Arc::new(Program {
                        wgsl,
                        gpu_error: Mutex::new(None),
                        rendered: AtomicBool::new(false),
                    }));
                    view.elapsed = Duration::ZERO;
                    view.last_frame = None;
                    view.frame = 0;
                    view.compile_error = None;
                }
                Err(error) => view.compile_error = Some(error),
            }
        }
        let gpu_error = preview
            .program
            .as_ref()
            .and_then(|program| program.gpu_error.lock().unwrap().clone());
        let runnable = preview.program.is_some() && gpu_error.is_none();
        let rendered = preview
            .program
            .as_ref()
            .is_some_and(|program| program.rendered.load(Ordering::Relaxed));
        let animate = runnable && view.playing;
        let delta = if animate {
            view.last_frame.map_or(Duration::ZERO, |last| now - last)
        } else {
            Duration::ZERO
        };
        if animate {
            view.elapsed += delta;
            view.last_frame = Some(now);
        }
        // A paused shader still draws once per program, and again when zooming or panning
        // changes the pixels it covers. Without a program the target is cleared to black.
        let visible = preview.size.cmpgt(UVec2::ZERO).all();
        let moved = view.drawn != Some(preview.view());
        let render = visible && (animate || moved || (runnable && !rendered));
        if render {
            let date = *date.get_or_insert_with(local_date);
            preview.uniforms = uniforms(
                view.mouse.uniforms(),
                date,
                view.elapsed.as_secs_f32(),
                delta.as_secs_f32(),
                view.frame,
                preview.resolution,
                preview.offset,
            );
            if animate {
                view.frame = view.frame.saturating_add(1);
            }
            view.drawn = Some(preview.view());
            needs_redraw = true;
        }
        if preview.render != render {
            preview.render = render;
        }
        set_diagnostic(
            &mut diagnostics,
            view.editor.diagnostic,
            view.compile_error
                .as_ref()
                .map(|error| error.message.as_str())
                .or(gpu_error.as_deref())
                .unwrap_or_default(),
        );
    }
    if window.visible && needs_redraw {
        redraw.write(RequestRedraw);
    }
}

fn set_diagnostic(diagnostics: &mut Query<(&mut Node, &mut Text)>, entity: Entity, message: &str) {
    if let Ok((node, mut text)) = diagnostics.get_mut(entity) {
        let display = if message.is_empty() {
            Display::None
        } else {
            Display::Flex
        };
        node.map_unchanged(|node| &mut node.display)
            .set_if_neq(display);
        if text.0 != message {
            text.0 = message.to_owned();
        }
    }
}

fn local_date() -> Vec4 {
    let date = chrono::Local::now();
    Vec4::new(
        date.year() as f32,
        date.month0() as f32,
        date.day() as f32,
        date.num_seconds_from_midnight() as f32 + date.nanosecond() as f32 / 1e9,
    )
}

fn uniforms(
    mouse: Vec4,
    date: Vec4,
    elapsed: f32,
    delta: f32,
    frame: i32,
    resolution: Vec2,
    offset: Vec2,
) -> [u8; preview::UNIFORM_BYTES] {
    // std140 layout of BoardInputs in the GLSL wrapper, including the padding after iResolution.
    let floats = [
        resolution.x,
        resolution.y,
        1.0,
        0.0,
        mouse.x,
        mouse.y,
        mouse.z,
        mouse.w,
        date.x,
        date.y,
        date.z,
        date.w,
        elapsed,
        delta,
        if delta > 0.0 { delta.recip() } else { 0.0 },
    ];
    let mut bytes = [0; preview::UNIFORM_BYTES];
    for (slot, value) in bytes.chunks_exact_mut(4).zip(floats) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
    bytes[60..64].copy_from_slice(&frame.to_le_bytes());
    bytes[64..68].copy_from_slice(&offset.x.to_le_bytes());
    bytes[68..72].copy_from_slice(&offset.y.to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::history::{GeometryChange, HistoryStep};

    fn preview_rect(board: &BoardImages, id: Uuid) -> Rect {
        let item = board.get(id).unwrap();
        panel_rects(item.geometry, item.code_hidden)[2]
    }

    fn assert_same_rect(left: Rect, right: Rect) {
        assert!(
            (left.min - right.min).abs().max_element() < 1e-3
                && (left.max - right.max).abs().max_element() < 1e-3,
            "{left:?} != {right:?}"
        );
    }

    #[test]
    fn hiding_the_code_keeps_the_preview_in_place() {
        let mut board = BoardImages::default();
        let mut layers = ImageLayers::default();
        let mut history = ImageHistory::default();
        let id = add_shader(
            Vec2::new(30.0, -20.0),
            Vec2::new(2000.0, 2000.0),
            1.0,
            &mut board,
            &mut layers,
            &mut history,
        );
        let shown = board.get(id).unwrap().geometry;
        assert_eq!(shown.size, Vec2::new(320.0, 128.0));
        let preview = preview_rect(&board, id);

        let (before, after) = board.toggle_shader_code(id).unwrap();
        assert!(board.get(id).unwrap().code_hidden);
        assert_eq!(before, shown);
        assert_same_rect(board.get(id).unwrap().geometry.rect(), {
            let full = shown.rect();
            Rect::from_corners(Vec2::new(full.center().x, full.min.y), full.max)
        });
        assert_same_rect(preview_rect(&board, id), preview);
        assert!(panel_at(&board, shown.rect().min + Vec2::splat(1.0)).is_none());

        history.record(ImageEdit::ShaderCode(GeometryChange {
            image: id,
            before,
            after,
        }));
        history.step(&mut board, HistoryStep::Undo);
        assert!(!board.get(id).unwrap().code_hidden);
        assert_eq!(board.get(id).unwrap().geometry, shown);
        history.step(&mut board, HistoryStep::Redo);
        assert!(board.get(id).unwrap().code_hidden);
        assert_same_rect(preview_rect(&board, id), preview);

        board.toggle_shader_code(id).unwrap();
        assert!(!board.get(id).unwrap().code_hidden);
        assert_same_rect(board.get(id).unwrap().geometry.rect(), shown.rect());
        assert_same_rect(preview_rect(&board, id), preview);
    }
}
