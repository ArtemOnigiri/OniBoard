use bevy::{
    input::{ButtonState, keyboard::KeyboardInput},
    input_focus::InputFocus,
    prelude::*,
    render::render_resource::{AsBindGroup, ShaderType},
    shader::ShaderRef,
    sprite_render::{AlphaMode2d, Material2d},
    window::{CursorIcon, PrimaryWindow, RawHandleWrapper, SystemCursorIcon, WindowEvent},
};

use bevy::platform::collections::HashSet;
use uuid::Uuid;

use super::{
    CanvasCamera, SHORTCUT_MODIFIERS,
    board_images::{BoardImages, ImageGeometry, ImageLayers, ImageSnapshot},
    clipboard::BoardClipboard,
    cursor_offset,
    drawing::{Brush, HIT_SLOP},
    history::{GeometryChange, HistoryStep, ImageEdit, ImageHistory},
    images::PasteImage,
    model::{ModelAction, ModelAnimations, animation_row_at, model_viewport_at},
    navigate_canvas, navigation,
    quad_tree::Bounds,
    rectangle_outline::RectangleOutline,
    screen_offset,
    shader::{
        ShaderEditor, ShaderHistoryStep, ShaderMouse, ShaderPanel, ShaderPlayback, add_shader,
        panel_at,
    },
    text::TextTool,
    video::{MediaAction, MediaControl, control_at},
    youtube,
};

mod snapping;

use snapping::{SnapGuide, Snapping, snap_move, snap_resize};

const CORNERS: [Vec2; 4] = [
    Vec2::new(-1.0, 1.0),
    Vec2::new(1.0, 1.0),
    Vec2::new(-1.0, -1.0),
    Vec2::new(1.0, -1.0),
];
const HANDLE_RADIUS: f32 = 6.0;
const HANDLE_HIT_RADIUS: f32 = 8.0;
const HANDLE_OUTLINE: f32 = 1.25;
const HANDLE_DEPTH: f32 = 200.0;
const SELECTION_OUTLINE_DEPTH: f32 = HANDLE_DEPTH - 1.0;
const SNAP_GUIDE_DEPTH: f32 = SELECTION_OUTLINE_DEPTH + 0.5;
const MARQUEE_OUTLINE_DEPTH: f32 = SELECTION_OUTLINE_DEPTH - 1.0;
const MEMBER_OUTLINE_DEPTH: f32 = MARQUEE_OUTLINE_DEPTH - 0.5;
const SELECTION_OUTLINE_THICKNESS: f32 = 2.0;
const SELECTION_BLUE: Color = Color::srgb_u8(72, 148, 255);
const SNAP_GUIDE_COLOR: Color = Color::srgb_u8(255, 64, 129);
const SNAP_GUIDE_THICKNESS: f32 = 1.0;
/// Dash and gap lengths of the guides in logical pixels.
const SNAP_GUIDE_DASH: f32 = 4.0;
const SNAP_GUIDE_GAP: f32 = 3.0;
/// How close, in logical pixels, an edge or a centre has to come to a neighbour's to snap.
const SNAP_TOLERANCE: f32 = 6.0;
const MARQUEE_FILL_OPACITY: f32 = 0.18;
const MIN_SELECTION_LONG_EDGE: f32 = 16.0;
const PASTE_OFFSET: Vec2 = Vec2::new(24.0, -24.0);
/// How far, in screen points, the pointer may move between a press and its release for a click.
const CLICK_SLOP: f32 = 4.0;
const SHIFT_KEYS: [KeyCode; 2] = [KeyCode::ShiftLeft, KeyCode::ShiftRight];

pub(super) struct ImageEditingPlugin;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct EditImages;

impl Plugin for ImageEditingPlugin {
    fn build(&self, app: &mut App) {
        if navigation::ENABLED {
            app.add_systems(
                First,
                navigation::route_space_drag
                    .after(super::settings_menu::SettingsInput)
                    .before(bevy::picking::PickingSystems::Input),
            );
        }
        // The canvas registers the material for rendering; this keeps headless apps working.
        app.init_resource::<Assets<SnapGuideMaterial>>()
            .init_resource::<ImageSelection>()
            .init_resource::<ImageHistory>()
            .init_resource::<BoardClipboard<Vec<ImageSnapshot>>>()
            .add_message::<PasteImage>()
            .add_message::<MediaAction>()
            .add_message::<ModelAction>()
            .add_message::<ShaderMouse>()
            .add_message::<ShaderPlayback>()
            .add_message::<ShaderHistoryStep>()
            .init_resource::<ModelAnimations>()
            .add_systems(Startup, spawn_selection_overlay)
            .add_systems(
                Update,
                (
                    edit_images.in_set(EditImages),
                    sync_selection_overlay,
                    sync_member_outlines,
                    sync_snap_guides,
                )
                    .chain()
                    .after(navigate_canvas),
            );
    }
}

#[derive(Resource, Default)]
pub(super) struct ImageSelection {
    images: Vec<Uuid>,
    drag: Option<Drag>,
    volume_popup: Option<Uuid>,
}

impl ImageSelection {
    pub(super) fn contains(&self, id: Uuid) -> bool {
        self.images.contains(&id)
    }

    pub(super) fn images(&self) -> &[Uuid] {
        &self.images
    }

    pub(super) fn select_only(&mut self, id: Uuid) {
        self.images = vec![id];
    }

    pub(super) fn deselect(&mut self, id: Uuid) {
        self.images.retain(|&selected| selected != id);
    }

    pub(super) fn resize_handle_at(&self, images: &BoardImages, point: Vec2, scale: f32) -> bool {
        self.bounds(images)
            .is_some_and(|bounds| corner_at(bounds, point, scale).is_some())
    }

    pub(super) fn is_dragging(&self) -> bool {
        matches!(
            self.drag,
            Some(Drag::Transform(_) | Drag::MediaSlider(_) | Drag::ModelOrbit { .. })
        )
    }

    pub(super) fn media_seek(&self) -> Option<(Uuid, f32)> {
        match self.drag {
            Some(Drag::MediaSlider(MediaSlider {
                id,
                fraction,
                kind: SliderKind::Seek,
                ..
            })) => Some((id, fraction)),
            _ => None,
        }
    }

    pub(super) fn volume_popup(&self) -> Option<Uuid> {
        self.volume_popup
    }

    fn hover_media_control(&mut self, control: Option<(Uuid, MediaControl)>) {
        self.volume_popup = match self.drag {
            Some(Drag::MediaSlider(MediaSlider {
                id,
                kind: SliderKind::Volume,
                ..
            })) => Some(id),
            None => control.and_then(|(id, control)| match control {
                MediaControl::Speaker | MediaControl::Volume(_) => Some(id),
                MediaControl::Playback | MediaControl::Seek(_) => None,
            }),
            _ => None,
        };
    }

    fn press_media_control(&mut self, id: Uuid, control: MediaControl, point: Vec2) {
        let (kind, bar) = match control {
            MediaControl::Playback => {
                self.drag = Some(Drag::PlaybackButton(id));
                return;
            }
            MediaControl::Seek(bar) => (SliderKind::Seek, bar),
            MediaControl::Volume(bar) => (SliderKind::Volume, bar),
            MediaControl::Speaker => {
                self.volume_popup = Some(id);
                return;
            }
        };
        let mut slider = MediaSlider {
            id,
            kind,
            bar,
            fraction: 0.0,
        };
        slider.drag_to(point);
        self.drag = Some(Drag::MediaSlider(slider));
    }

    fn bounds(&self, images: &BoardImages) -> Option<Rect> {
        self.images
            .iter()
            .copied()
            .filter_map(|id| images.get(id).map(|image| image.geometry.rect()))
            .reduce(|bounds, image| bounds.union(image))
    }

    fn snap_guides(&self) -> &[SnapGuide] {
        match &self.drag {
            Some(Drag::Transform(drag)) => &drag.guides,
            _ => &[],
        }
    }

    fn marquee_bounds(&self) -> Option<Rect> {
        match self.drag {
            Some(Drag::Marquee { start, end }) if start != end => {
                Some(Rect::from_corners(start, end))
            }
            _ => None,
        }
    }
}

#[derive(Component)]
struct ResizeHandle(Vec2);

#[derive(Component)]
struct ImageSelectionOutline;

#[derive(Component)]
struct SelectionMemberOutline;

/// A dashed line that runs along `axis` on the board.
#[derive(Asset, TypePath, AsBindGroup, Clone)]
pub(super) struct SnapGuideMaterial {
    #[uniform(0)]
    style: SnapGuideStyle,
}

#[derive(Clone, ShaderType)]
struct SnapGuideStyle {
    color: LinearRgba,
    axis: Vec2,
    world_units_per_point: f32,
    dash: f32,
    gap: f32,
}

impl SnapGuideMaterial {
    fn new(axis: Vec2) -> Self {
        Self {
            style: SnapGuideStyle {
                color: SNAP_GUIDE_COLOR.to_linear(),
                axis,
                world_units_per_point: 1.0,
                dash: SNAP_GUIDE_DASH,
                gap: SNAP_GUIDE_GAP,
            },
        }
    }
}

impl Material2d for SnapGuideMaterial {
    fn fragment_shader() -> ShaderRef {
        "embedded://board/snap_guide.wesl".into()
    }

    fn alpha_mode(&self) -> AlphaMode2d {
        AlphaMode2d::Blend
    }
}

#[derive(Component)]
struct SnapGuideLine;

#[derive(Resource)]
struct SelectionOutlineAssets {
    rectangle: Handle<Mesh>,
    blue: Handle<ColorMaterial>,
    /// Guide materials for vertical and horizontal lines.
    guides: [Handle<SnapGuideMaterial>; 2],
}

#[derive(Component)]
struct MarqueeOutline;

#[derive(Component)]
struct MarqueeFill;

enum Drag {
    Marquee {
        start: Vec2,
        end: Vec2,
    },
    Transform(ImageDrag),
    MediaSlider(MediaSlider),
    PlaybackButton(Uuid),
    /// A press on a row of a model's animation list.
    ModelAnimation(Uuid, usize),
    ModelOrbit {
        id: Uuid,
        pointer: Vec2,
    },
    ShaderPreview(Uuid),
}

/// A button or slider drawn next to an item.
#[derive(Clone, Copy, PartialEq)]
enum BoardControl {
    Media(Uuid, MediaControl),
    Animation(Uuid, usize),
}

impl BoardControl {
    fn media(self) -> Option<(Uuid, MediaControl)> {
        match self {
            Self::Media(id, control) => Some((id, control)),
            Self::Animation(..) => None,
        }
    }
}

/// Returns the frontmost control under `point`.
fn board_control_at(
    images: &BoardImages,
    animations: &ModelAnimations,
    point: Vec2,
    scale: f32,
    bottom: f32,
    open_volume: Option<Uuid>,
) -> Option<BoardControl> {
    let media = control_at(images, point, scale, bottom, open_volume);
    let animation = animation_row_at(images, animations, point);
    match (media, animation) {
        (Some((media_id, media)), Some((animation_id, index))) => {
            let depth = |id| images.get(id).map(|image| image.geometry.translation.z);
            if depth(animation_id) > depth(media_id) {
                Some(BoardControl::Animation(animation_id, index))
            } else {
                Some(BoardControl::Media(media_id, media))
            }
        }
        (Some((id, control)), None) => Some(BoardControl::Media(id, control)),
        (None, Some((id, control))) => Some(BoardControl::Animation(id, control)),
        (None, None) => None,
    }
}

struct MediaSlider {
    id: Uuid,
    kind: SliderKind,
    bar: Rect,
    fraction: f32,
}

enum SliderKind {
    Seek,
    Volume,
}

impl MediaSlider {
    fn drag_to(&mut self, point: Vec2) {
        let offset = point - self.bar.min;
        let size = self.bar.size();
        let fraction = match self.kind {
            SliderKind::Seek => offset.x / size.x,
            SliderKind::Volume => offset.y / size.y,
        };
        if fraction.is_finite() {
            self.fraction = fraction.clamp(0.0, 1.0);
        }
    }

    fn action(&self) -> MediaAction {
        match self.kind {
            SliderKind::Seek => MediaAction::Seek(self.id, self.fraction),
            SliderKind::Volume => MediaAction::Volume(self.id, self.fraction),
        }
    }
}

struct ImageDrag {
    kind: DragKind,
    start: Vec2,
    images: Vec<(Uuid, ImageGeometry)>,
    /// The bounds of `images` before the drag.
    bounds: Option<Rect>,
    guides: Vec<SnapGuide>,
}

#[derive(Clone, Copy)]
enum DragKind {
    Move,
    Resize {
        corner: Vec2,
        anchor: Vec2,
        diagonal: Vec2,
        offset: Vec2,
        min_scale: f32,
    },
}

#[derive(Default)]
struct EditorInput {
    pointer: Option<Vec2>,
    modifiers: ButtonInput<KeyCode>,
    space_tap: bool,
    /// Where a press on the board started, while the pointer stays near it.
    click: Option<Vec2>,
}

fn edit_images(
    mut commands: Commands,
    window: Single<
        (
            Entity,
            &Window,
            Option<&CursorIcon>,
            Option<&RawHandleWrapper>,
        ),
        With<PrimaryWindow>,
    >,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    mut events: MessageReader<WindowEvent>,
    mut images: ResMut<BoardImages>,
    mut selection: ResMut<ImageSelection>,
    mut history: ResMut<ImageHistory>,
    mut clipboard: ResMut<BoardClipboard<Vec<ImageSnapshot>>>,
    mut layers: ResMut<ImageLayers>,
    mut paste_image: MessageWriter<PasteImage>,
    mut media_action: MessageWriter<MediaAction>,
    mut model_action: MessageWriter<ModelAction>,
    (focus, editors, mut shader_mouse, mut shader_history, brush, menu, search, text): (
        Option<Res<InputFocus>>,
        Query<(), With<ShaderEditor>>,
        MessageWriter<ShaderMouse>,
        MessageWriter<ShaderHistoryStep>,
        Option<Res<Brush>>,
        Option<Res<super::settings_menu::SettingsMenu>>,
        Option<Res<super::voice_search::VoiceSearch>>,
        (Option<Res<TextTool>>, Query<(), navigation::TextFields>),
    ),
    mut shader_playback: MessageWriter<ShaderPlayback>,
    animations: Res<ModelAnimations>,
    mut local: Local<EditorInput>,
) {
    let (window_entity, window, cursor_icon, handle) = *window;
    if menu.is_some_and(|menu| menu.blocks_board_input()) {
        events.clear();
        local.pointer = window.cursor_position();
        local.modifiers.reset_all();
        local.space_tap = false;
        finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
        selection.hover_media_control(None);
        if cursor_icon.and_then(CursorIcon::as_system) != Some(&SystemCursorIcon::Default) {
            commands
                .entity(window_entity)
                .insert(CursorIcon::from(SystemCursorIcon::Default));
        }
        return;
    }
    let (camera_transform, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let viewport = Rect::from_corners(Vec2::ZERO, window.size());
    let over_search = |position| {
        search
            .as_ref()
            .is_some_and(|panel| panel.covers(position, window.width()))
    };
    let scale = projection.scale;
    let focused = window.focused;
    let cursor_icon = cursor_icon.and_then(CursorIcon::as_system).copied();
    let center = camera_transform.translation.truncate();
    let to_world = |point| center + screen_offset(point, viewport.size()) * scale;
    let bottom = center.y - viewport.height() * scale * 0.5;
    // Holding the shortcut modifier places images freely.
    let snapping = |modifiers: &ButtonInput<KeyCode>| {
        (!modifiers.any_pressed(SHORTCUT_MODIFIERS)).then_some(Snapping {
            area: Rect::from_center_size(center, viewport.size() * scale),
            tolerance: SNAP_TOLERANCE * scale,
        })
    };
    let EditorInput {
        pointer,
        modifiers,
        space_tap,
        click,
    } = &mut *local;
    let focused_entity = focus.as_deref().and_then(InputFocus::get);
    let shader_editor = focused_entity.filter(|&entity| editors.contains(entity));
    let (text, text_editors) = text;
    // A focused text field takes the keyboard, including the editing shortcuts.
    let typing_text = focused_entity.is_some_and(|entity| text_editors.contains(entity));
    let typing = shader_editor.is_some() || typing_text;
    // The text block being edited and the colour panel for text take presses over them.
    let text_takes = |position: Vec2, images: &BoardImages, selection: &ImageSelection| {
        let point = to_world(position);
        text.as_ref().is_some_and(|text| {
            let on_handle = selection.resize_handle_at(images, point, scale);
            text.takes_press(images, viewport.size(), position, point, on_handle)
        })
    };
    // The brush takes the left button while it is on.
    let drawing = brush.is_some_and(|brush| brush.is_active());

    for event in events.read() {
        match event {
            WindowEvent::CursorMoved(event) if event.window == window_entity => {
                *pointer = Some(event.position);
                if click.is_some_and(|start| start.distance(event.position) > CLICK_SLOP) {
                    *click = None;
                }
                if let Some(Drag::ModelOrbit { id, pointer }) = &mut selection.drag {
                    model_action.write(ModelAction::Orbit(*id, event.position - *pointer));
                    *pointer = event.position;
                }
                let point = to_world(event.position);
                if let Some(Drag::ShaderPreview(id)) = selection.drag {
                    shader_mouse.write(ShaderMouse::Move(id, point));
                }
                if focused && selection.drag.is_none() && !over_search(event.position) {
                    let control = board_control_at(
                        &images,
                        &animations,
                        point,
                        scale,
                        bottom,
                        selection.volume_popup,
                    );
                    selection.hover_media_control(control.and_then(BoardControl::media));
                }
            }
            WindowEvent::CursorLeft(event) if event.window == window_entity => {
                if let Some(position) = pointer.take() {
                    apply_drag(
                        &mut images,
                        &mut selection,
                        to_world(position),
                        snapping(modifiers),
                    );
                }
            }
            WindowEvent::WindowFocused(event)
                if event.window == window_entity && !event.focused =>
            {
                modifiers.reset_all();
                *space_tap = false;
                finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
            }
            WindowEvent::MouseWheel(event) if event.window == window_entity => {
                *space_tap = false;
            }
            WindowEvent::MouseButtonInput(event) if event.window == window_entity => {
                if event.state.is_pressed() {
                    *space_tap = false;
                }
                if event.button != MouseButton::Left {
                    continue;
                }
                match event.state {
                    ButtonState::Pressed => {
                        *click = None;
                        if focused
                            && !drawing
                            && let Some(position) =
                                pointer.filter(|p| viewport.contains(*p) && !over_search(*p))
                            && !text_takes(position, &images, &selection)
                        {
                            finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
                            let point = to_world(position);
                            if !selection.resize_handle_at(&images, point, scale)
                                && let Some((id, panel)) = panel_at(&images, point)
                            {
                                if !selection.contains(id) {
                                    selection.images = vec![id];
                                }
                                match panel {
                                    ShaderPanel::Preview => {
                                        selection.drag = Some(Drag::ShaderPreview(id));
                                        shader_mouse.write(ShaderMouse::Press(id, point));
                                    }
                                    ShaderPanel::Playback => {
                                        shader_playback.write(ShaderPlayback(id));
                                    }
                                    ShaderPanel::CodeToggle => {
                                        if let Some((before, after)) = images.toggle_shader_code(id)
                                        {
                                            history.record(ImageEdit::ShaderCode(GeometryChange {
                                                image: id,
                                                before,
                                                after,
                                            }));
                                        }
                                    }
                                    ShaderPanel::Editor => {}
                                }
                                continue;
                            }
                            match board_control_at(
                                &images,
                                &animations,
                                point,
                                scale,
                                bottom,
                                selection.volume_popup,
                            ) {
                                Some(BoardControl::Media(id, control)) => {
                                    selection.press_media_control(id, control, point);
                                }
                                Some(BoardControl::Animation(id, index)) => {
                                    selection.drag = Some(Drag::ModelAnimation(id, index));
                                }
                                None => {
                                    *click = Some(position);
                                    begin_press(&images, &mut selection, point, position, scale)
                                }
                            }
                        }
                    }
                    ButtonState::Released => {
                        // A click on a YouTube card's button, without moving the card, opens the video.
                        let video = click
                            .take()
                            .filter(|_| {
                                focused
                                    && matches!(
                                        &selection.drag,
                                        Some(Drag::Transform(ImageDrag {
                                            kind: DragKind::Move,
                                            ..
                                        }))
                                    )
                                    && !modifiers.any_pressed(SHORTCUT_MODIFIERS)
                                    && !modifiers.any_pressed(SHIFT_KEYS)
                            })
                            .and_then(|start| youtube::button_at(&images, to_world(start)));
                        if let Some(position) = *pointer {
                            apply_drag(
                                &mut images,
                                &mut selection,
                                to_world(position),
                                snapping(modifiers),
                            );
                        }
                        match &selection.drag {
                            Some(Drag::PlaybackButton(id))
                                if focused
                                    && let Some(position) = pointer
                                        .filter(|p| viewport.contains(*p) && !over_search(*p))
                                    && let Some(BoardControl::Media(
                                        target,
                                        MediaControl::Playback,
                                    )) = board_control_at(
                                        &images,
                                        &animations,
                                        to_world(position),
                                        scale,
                                        bottom,
                                        selection.volume_popup,
                                    )
                                    && target == *id =>
                            {
                                media_action.write(MediaAction::Toggle(*id));
                            }
                            // A press counts when it is released over the same button.
                            Some(Drag::ModelAnimation(id, index))
                                if focused
                                    && let Some(position) = pointer
                                        .filter(|p| viewport.contains(*p) && !over_search(*p))
                                    && board_control_at(
                                        &images,
                                        &animations,
                                        to_world(position),
                                        scale,
                                        bottom,
                                        selection.volume_popup,
                                    ) == Some(BoardControl::Animation(*id, *index)) =>
                            {
                                model_action.write(ModelAction::ToggleAnimation(*id, *index));
                            }
                            Some(Drag::MediaSlider(slider)) => {
                                media_action.write(slider.action());
                            }
                            _ => {}
                        }
                        finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
                        if let Some(link) = video {
                            youtube::open_in_browser(&link);
                        }
                    }
                }
            }
            WindowEvent::KeyboardInput(event) if event.window == window_entity && focused => {
                if event.key_code == KeyCode::Space {
                    if event.repeat {
                        continue;
                    }
                    let plain = !typing && modifiers.get_pressed().next().is_none();
                    // On Windows and Linux, wait for release to distinguish a tap from a pan.
                    if navigation::ENABLED && event.state.is_pressed() {
                        *space_tap = plain;
                        continue;
                    }
                    let toggle = if navigation::ENABLED {
                        std::mem::take(space_tap)
                    } else {
                        event.state.is_pressed()
                    };
                    if toggle && plain {
                        for &id in &selection.images {
                            if images
                                .get(id)
                                .is_some_and(ImageSnapshot::has_playback_controls)
                            {
                                media_action.write(MediaAction::Toggle(id));
                            }
                        }
                    }
                    continue;
                }
                // G adds a shader item in the middle of the view.
                if event.key_code == KeyCode::KeyG
                    && !typing
                    && modifiers.get_pressed().next().is_none()
                {
                    if event.state == ButtonState::Pressed && !event.repeat {
                        finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
                        let id = add_shader(
                            center,
                            viewport.size(),
                            scale,
                            &mut images,
                            &mut layers,
                            &mut history,
                        );
                        selection.images = vec![id];
                    }
                    continue;
                }
                if let Some(shortcut) = edit_shortcut(event, modifiers) {
                    if let Some(editor) = shader_editor {
                        if let EditShortcut::History(step) = shortcut {
                            shader_history.write(ShaderHistoryStep { editor, step });
                        }
                        continue;
                    }
                    if typing_text {
                        continue;
                    }
                    if let Some(position) = *pointer {
                        apply_drag(
                            &mut images,
                            &mut selection,
                            to_world(position),
                            snapping(modifiers),
                        );
                    }
                    finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
                    match shortcut {
                        EditShortcut::Copy => {
                            let mut objects: Vec<_> = selection
                                .images
                                .iter()
                                .filter_map(|&id| images.get(id).cloned())
                                .collect();
                            if !objects.is_empty() {
                                objects.sort_unstable_by(ImageSnapshot::compare_depth);
                                clipboard.copy(objects, handle);
                            }
                        }
                        EditShortcut::Paste => {
                            let cursor = pointer.map_or_else(
                                || cursor_offset(window),
                                |position| screen_offset(position, viewport.size()),
                            );
                            if let Some(objects) = clipboard.read() {
                                paste_selection(
                                    objects,
                                    center + cursor * scale,
                                    scale,
                                    &mut images,
                                    &mut selection,
                                    &mut layers,
                                    &mut history,
                                );
                            } else {
                                paste_image.write(PasteImage(cursor));
                            }
                        }
                        EditShortcut::Delete => {
                            delete_selection(&mut images, &mut history, &mut selection)
                        }
                        EditShortcut::History(step) => {
                            history.step(&mut images, step);
                            selection.images.retain(|&id| images.get(id).is_some());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !focused {
        modifiers.reset_all();
        *space_tap = false;
        finish_drag(&images, &mut history, &mut selection, &mut shader_mouse);
    }
    if let Some(position) = *pointer {
        apply_drag(
            &mut images,
            &mut selection,
            to_world(position),
            snapping(modifiers),
        );
    }

    if let Some(Drag::MediaSlider(
        slider @ MediaSlider {
            kind: SliderKind::Volume,
            ..
        },
    )) = &selection.drag
    {
        media_action.write(slider.action());
    }
    let point = pointer
        .filter(|p| focused && viewport.contains(*p) && !over_search(*p))
        .map(to_world);
    let control = point.and_then(|point| {
        board_control_at(
            &images,
            &animations,
            point,
            scale,
            bottom,
            selection.volume_popup,
        )
    });
    selection.hover_media_control(control.and_then(BoardControl::media));
    let text_icon = pointer
        .filter(|p| {
            focused && viewport.contains(*p) && !over_search(*p) && selection.drag.is_none()
        })
        .and_then(|position| {
            let point = to_world(position);
            let on_handle = selection.resize_handle_at(&images, point, scale);
            text.as_ref()?
                .cursor(&images, viewport.size(), position, point, on_handle)
        });
    let icon = point.map_or(SystemCursorIcon::Default, |point| {
        if let Some(icon) = text_icon {
            icon
        } else if selection.drag.is_none() && control.is_some() {
            SystemCursorIcon::Pointer
        } else {
            cursor_at(&images, &selection, point, scale)
        }
    });
    // The brush system also handles the cursor over the search panel.
    if !drawing && !pointer.is_some_and(over_search) && cursor_icon != Some(icon) {
        commands
            .entity(window_entity)
            .insert(CursorIcon::from(icon));
    }
}

enum EditShortcut {
    Copy,
    Paste,
    Delete,
    History(HistoryStep),
}

fn edit_shortcut(
    event: &KeyboardInput,
    modifiers: &mut ButtonInput<KeyCode>,
) -> Option<EditShortcut> {
    let key = event.key_code;
    if SHORTCUT_MODIFIERS.contains(&key) || SHIFT_KEYS.contains(&key) {
        match event.state {
            ButtonState::Pressed => modifiers.press(key),
            ButtonState::Released => modifiers.release(key),
        }
        return None;
    }
    if event.state != ButtonState::Pressed || event.repeat {
        return None;
    }
    if matches!(key, KeyCode::Delete | KeyCode::Backspace) {
        return Some(EditShortcut::Delete);
    }
    if !modifiers.any_pressed(SHORTCUT_MODIFIERS) {
        return None;
    }
    match key {
        KeyCode::KeyC => Some(EditShortcut::Copy),
        KeyCode::KeyV => Some(EditShortcut::Paste),
        _ => history_shortcut(key, modifiers).map(EditShortcut::History),
    }
}

pub(super) fn history_shortcut(
    key: KeyCode,
    modifiers: &ButtonInput<KeyCode>,
) -> Option<HistoryStep> {
    if !modifiers.any_pressed(SHORTCUT_MODIFIERS) {
        return None;
    }
    Some(match key {
        KeyCode::KeyZ if modifiers.any_pressed(SHIFT_KEYS) => HistoryStep::Redo,
        KeyCode::KeyZ => HistoryStep::Undo,
        KeyCode::KeyY if !cfg!(target_os = "macos") => HistoryStep::Redo,
        _ => return None,
    })
}

fn paste_selection(
    objects: &[ImageSnapshot],
    position: Vec2,
    scale: f32,
    images: &mut BoardImages,
    selection: &mut ImageSelection,
    layers: &mut ImageLayers,
    history: &mut ImageHistory,
) {
    let Some(bounds) = objects
        .iter()
        .map(|object| object.geometry.bounds())
        .reduce(Bounds::union)
    else {
        return;
    };
    let center = bounds.center();
    let mut position = position.as_dvec2();
    let offset = (PASTE_OFFSET * scale).as_dvec2();
    if (position - center).abs().max_element() < offset.abs().max_element() {
        position = center + offset;
    }
    let mut copies = objects.to_vec();
    for copy in &mut copies {
        let translation = copy.geometry.translation;
        let relative = translation.truncate().as_dvec2() - center;
        copy.geometry.translation = (position + relative).as_vec2().extend(translation.z);
    }
    if copies.iter().any(|copy| !copy.geometry.is_valid()) {
        return;
    }

    selection.images.clear();
    for copy in &mut copies {
        copy.id = Uuid::new_v4();
        copy.playback = Default::default();
        copy.geometry.translation.z = layers.next();
        selection.images.push(copy.id);
        images.insert(copy.clone());
    }
    history.record(ImageEdit::Insert(copies));
}

fn delete_selection(
    images: &mut BoardImages,
    history: &mut ImageHistory,
    selection: &mut ImageSelection,
) {
    let deleted: Vec<_> = selection
        .images
        .drain(..)
        .filter_map(|id| images.remove(id))
        .collect();
    if !deleted.is_empty() {
        history.record(ImageEdit::Delete(deleted));
    }
}

fn finish_drag(
    images: &BoardImages,
    history: &mut ImageHistory,
    selection: &mut ImageSelection,
    shader_mouse: &mut MessageWriter<ShaderMouse>,
) {
    let drag = match selection.drag.take() {
        Some(Drag::Transform(drag)) => drag,
        Some(Drag::ShaderPreview(id)) => {
            shader_mouse.write(ShaderMouse::Release(id));
            return;
        }
        _ => return,
    };
    let changes: Vec<_> = drag
        .images
        .into_iter()
        .filter_map(|(id, before)| {
            let after = images.get(id)?.geometry;
            (before != after).then_some(GeometryChange {
                image: id,
                before,
                after,
            })
        })
        .collect();
    if !changes.is_empty() {
        history.record(ImageEdit::Geometry(changes));
    }
}

fn cursor_at(
    images: &BoardImages,
    selection: &ImageSelection,
    point: Vec2,
    scale: f32,
) -> SystemCursorIcon {
    match &selection.drag {
        Some(Drag::Marquee { .. }) => SystemCursorIcon::Crosshair,
        Some(Drag::MediaSlider(_) | Drag::PlaybackButton(_) | Drag::ModelAnimation(..)) => {
            SystemCursorIcon::Pointer
        }
        Some(Drag::ModelOrbit { .. }) => SystemCursorIcon::Grabbing,
        Some(Drag::ShaderPreview(_)) => SystemCursorIcon::Crosshair,
        Some(Drag::Transform(drag)) => match drag.kind {
            DragKind::Resize { corner, .. } => resize_cursor(corner),
            DragKind::Move => SystemCursorIcon::Default,
        },
        None => selection
            .bounds(images)
            .and_then(|bounds| corner_at(bounds, point, scale))
            .map(resize_cursor)
            .or_else(|| {
                panel_at(images, point).map(|(_, panel)| match panel {
                    ShaderPanel::Editor => SystemCursorIcon::Text,
                    ShaderPanel::Preview => SystemCursorIcon::Crosshair,
                    ShaderPanel::Playback | ShaderPanel::CodeToggle => SystemCursorIcon::Pointer,
                })
            })
            .or_else(|| model_viewport_at(images, point).map(|_| SystemCursorIcon::Grab))
            .or_else(|| youtube::button_at(images, point).map(|_| SystemCursorIcon::Pointer))
            .unwrap_or(SystemCursorIcon::Default),
    }
}

/// Starts orbiting a model when the press lands inside its viewport. Its frame, and resize
/// handles over the viewport, still move and resize it.
fn begin_press(
    images: &BoardImages,
    selection: &mut ImageSelection,
    point: Vec2,
    pointer: Vec2,
    scale: f32,
) {
    let on_handle = selection.resize_handle_at(images, point, scale);
    if !on_handle && let Some(id) = model_viewport_at(images, point) {
        if !selection.images.contains(&id) {
            selection.images.clear();
            selection.images.push(id);
        }
        selection.drag = Some(Drag::ModelOrbit { id, pointer });
    } else {
        begin_drag(images, selection, point, scale);
    }
}

fn begin_drag(images: &BoardImages, selection: &mut ImageSelection, point: Vec2, scale: f32) {
    let kind = if let Some(bounds) = selection.bounds(images)
        && let Some(corner) = corner_at(bounds, point, scale)
    {
        let diagonal = bounds.size() * corner;
        DragKind::Resize {
            corner,
            anchor: corner_position(bounds, -corner),
            diagonal,
            offset: corner_position(bounds, corner) - point,
            min_scale: (MIN_SELECTION_LONG_EDGE * scale / bounds.size().max_element()).min(1.0),
        }
    } else if let Some(image) = images.at_within(point, HIT_SLOP * scale) {
        if !selection.images.contains(&image.id) {
            selection.images.clear();
            selection.images.push(image.id);
        }
        DragKind::Move
    } else {
        selection.images.clear();
        selection.drag = Some(Drag::Marquee {
            start: point,
            end: point,
        });
        return;
    };

    let original_geometry: Vec<_> = selection
        .images
        .iter()
        .filter_map(|&id| images.get(id).map(|image| (id, image.geometry)))
        .collect();
    let bounds = original_geometry
        .iter()
        .map(|(_, geometry)| geometry.rect())
        .reduce(|bounds, rect| bounds.union(rect));
    selection.drag = Some(Drag::Transform(ImageDrag {
        kind,
        start: point,
        images: original_geometry,
        bounds,
        guides: Vec::new(),
    }));
}

fn apply_drag(
    images: &mut BoardImages,
    selection: &mut ImageSelection,
    point: Vec2,
    snapping: Option<Snapping>,
) {
    let drag = match &mut selection.drag {
        Some(Drag::Marquee { end, .. }) => {
            *end = point;
            selection.images.clear();
            if let Some(area) = selection.marquee_bounds() {
                selection.images.extend(
                    images
                        .query(Bounds::from_rect(area))
                        .into_iter()
                        .map(|image| image.id),
                );
            }
            return;
        }
        Some(Drag::Transform(drag)) => drag,
        Some(Drag::MediaSlider(slider)) => {
            slider.drag_to(point);
            return;
        }
        None
        | Some(
            Drag::PlaybackButton(_)
            | Drag::ModelAnimation(..)
            | Drag::ModelOrbit { .. }
            | Drag::ShaderPreview(_),
        ) => {
            return;
        }
    };
    // A press that has not moved yet leaves the images where they are.
    let snapping = snapping.filter(|_| point != drag.start);
    let targets = snapping.map_or_else(Vec::new, |snapping| {
        let dragged: HashSet<_> = drag.images.iter().map(|&(id, _)| id).collect();
        images
            .query(Bounds::from_rect(snapping.area))
            .into_iter()
            .filter(|image| !dragged.contains(&image.id))
            .map(|image| image.geometry.rect())
            .collect::<Vec<_>>()
    });
    let tolerance = snapping.map_or(0.0, |snapping| snapping.tolerance);
    drag.guides.clear();
    let (anchor, scale, offset) = match drag.kind {
        DragKind::Move => {
            let mut offset = point - drag.start;
            if let Some(bounds) = drag.bounds
                && !targets.is_empty()
            {
                let moved = Rect {
                    min: bounds.min + offset,
                    max: bounds.max + offset,
                };
                let (correction, guides) = snap_move(moved, &targets, tolerance);
                offset += correction;
                drag.guides = guides;
            }
            (Vec2::ZERO, 1.0, offset)
        }
        DragKind::Resize { anchor, .. } if point == drag.start => (anchor, 1.0, Vec2::ZERO),
        DragKind::Resize {
            anchor,
            diagonal,
            offset,
            min_scale,
            ..
        } => {
            // Use the selection's diagonal to keep all sizes and distances proportional.
            let displacement = point + offset - anchor;
            let mut scale = (displacement.dot(diagonal) / diagonal.length_squared()).max(min_scale);
            if !targets.is_empty() {
                let guides;
                (scale, guides) =
                    snap_resize(anchor, diagonal, scale, min_scale, &targets, tolerance);
                drag.guides = guides;
            }
            (anchor, scale, Vec2::ZERO)
        }
    };
    for &(id, before) in &drag.images {
        let center = before.translation.truncate();
        let center = center + (center - anchor) * (scale - 1.0) + offset;
        images.set_geometry(
            id,
            ImageGeometry {
                translation: center.extend(before.translation.z),
                size: before.size * scale,
            },
        );
    }
}

fn corner_position(bounds: Rect, corner: Vec2) -> Vec2 {
    bounds.center() + bounds.half_size() * corner
}

fn corner_at(bounds: Rect, point: Vec2, scale: f32) -> Option<Vec2> {
    let mut radius = HANDLE_HIT_RADIUS * scale;
    if bounds.contains(point) {
        // Leave room to grab the body of an image that is small at the current zoom.
        radius = radius.min(bounds.half_size().min_element());
    }
    CORNERS
        .into_iter()
        .map(|corner| {
            (
                corner,
                corner_position(bounds, corner).distance_squared(point),
            )
        })
        .filter(|(_, distance)| *distance <= radius * radius)
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .map(|(corner, _)| corner)
}

fn resize_cursor(corner: Vec2) -> SystemCursorIcon {
    if corner.x == corner.y {
        SystemCursorIcon::NeswResize
    } else {
        SystemCursorIcon::NwseResize
    }
}

fn spawn_selection_overlay(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
    mut guide_materials: ResMut<Assets<SnapGuideMaterial>>,
) {
    let rectangle = meshes.add(Rectangle::new(1.0, 1.0));
    let blue = materials.add(SELECTION_BLUE);
    let guides = [Vec2::Y, Vec2::X].map(|axis| guide_materials.add(SnapGuideMaterial::new(axis)));
    RectangleOutline::spawn(&mut commands, rectangle.clone(), blue.clone())
        .insert(ImageSelectionOutline);
    RectangleOutline::spawn(&mut commands, rectangle.clone(), blue.clone())
        .insert(MarqueeOutline)
        .with_child((
            MarqueeFill,
            Mesh2d(rectangle.clone()),
            MeshMaterial2d(materials.add(SELECTION_BLUE.with_alpha(MARQUEE_FILL_OPACITY))),
            Transform::from_xyz(0.0, 0.0, -1.0),
            Visibility::Hidden,
            Pickable::IGNORE,
        ));
    commands.insert_resource(SelectionOutlineAssets {
        rectangle,
        blue,
        guides,
    });

    let circle = meshes.add(Circle::new(1.0));
    let outline = materials.add(Color::BLACK);
    let fill = materials.add(Color::WHITE);
    let fill_scale = (HANDLE_RADIUS - HANDLE_OUTLINE) / HANDLE_RADIUS;

    for corner in CORNERS {
        commands
            .spawn((
                ResizeHandle(corner),
                Mesh2d(circle.clone()),
                MeshMaterial2d(outline.clone()),
                Visibility::Hidden,
                Pickable::IGNORE,
            ))
            .with_child((
                Mesh2d(circle.clone()),
                MeshMaterial2d(fill.clone()),
                Transform::from_xyz(0.0, 0.0, 0.1)
                    .with_scale(Vec3::new(fill_scale, fill_scale, 1.0)),
                Pickable::IGNORE,
            ));
    }
}

fn sync_selection_overlay(
    selection: Res<ImageSelection>,
    camera: Single<&Projection, With<CanvasCamera>>,
    images: Res<BoardImages>,
    mut handles: Query<(&ResizeHandle, &mut Transform, &mut Visibility)>,
    mut outlines: Query<
        (
            Has<MarqueeOutline>,
            &mut RectangleOutline,
            &mut Transform,
            &mut Visibility,
        ),
        (
            Or<(With<ImageSelectionOutline>, With<MarqueeOutline>)>,
            Without<ResizeHandle>,
        ),
    >,
    fill: Single<
        (&mut Transform, &mut Visibility),
        (
            With<MarqueeFill>,
            Without<ResizeHandle>,
            Without<RectangleOutline>,
        ),
    >,
) {
    let Projection::Orthographic(projection) = *camera else {
        return;
    };
    let bounds = selection.bounds(&images);
    let radius = HANDLE_RADIUS * projection.scale;
    let marquee = selection.marquee_bounds();

    for (is_marquee, mut outline, mut transform, mut visibility) in &mut outlines {
        let (area, depth) = if is_marquee {
            (marquee, MARQUEE_OUTLINE_DEPTH)
        } else {
            (bounds, SELECTION_OUTLINE_DEPTH)
        };
        if let Some(area) = area {
            outline.set_if_neq(RectangleOutline {
                size: area.size(),
                thickness: SELECTION_OUTLINE_THICKNESS * projection.scale,
            });
            transform.set_if_neq(Transform::from_translation(area.center().extend(depth)));
            visibility.set_if_neq(Visibility::Visible);
        } else {
            visibility.set_if_neq(Visibility::Hidden);
        }
    }

    let (fill_transform, mut fill_visibility) = fill.into_inner();
    if let Some(area) = marquee
        && area.size().min_element() > 0.0
    {
        fill_transform
            .map_unchanged(|transform| &mut transform.scale)
            .set_if_neq(area.size().extend(1.0));
        fill_visibility.set_if_neq(Visibility::Visible);
    } else {
        fill_visibility.set_if_neq(Visibility::Hidden);
    }

    let handle_bounds = bounds.filter(|_| !matches!(selection.drag, Some(Drag::Marquee { .. })));
    for (handle, mut transform, mut visibility) in &mut handles {
        if let Some(bounds) = handle_bounds {
            transform.set_if_neq(
                Transform::from_translation(corner_position(bounds, handle.0).extend(HANDLE_DEPTH))
                    .with_scale(Vec3::new(radius, radius, 1.0)),
            );
            visibility.set_if_neq(Visibility::Visible);
        } else {
            visibility.set_if_neq(Visibility::Hidden);
        }
    }
}

fn sync_member_outlines(
    mut commands: Commands,
    selection: Res<ImageSelection>,
    assets: Res<SelectionOutlineAssets>,
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    images: Res<BoardImages>,
    mut outlines: Query<
        (Entity, &mut RectangleOutline, &mut Transform),
        (With<SelectionMemberOutline>, Without<CanvasCamera>),
    >,
) {
    let (camera, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let selected = if selection.images.len() > 1 {
        selection.images.as_slice()
    } else {
        &[]
    };
    let thickness = projection.scale / window.scale_factor();
    let viewport = Rect::from_center_size(
        camera.translation.truncate(),
        window.size() * projection.scale,
    );
    let mut outlines = outlines.iter_mut();
    for area in selected.iter().filter_map(|&id| {
        let area = images.get(id)?.geometry.rect();
        (!viewport.intersect(area).is_empty()).then_some(area)
    }) {
        let outline = RectangleOutline {
            size: area.size(),
            thickness,
        };
        let transform = Transform::from_translation(area.center().extend(MEMBER_OUTLINE_DEPTH));
        if let Some((_, mut current_outline, mut current_transform)) = outlines.next() {
            current_outline.set_if_neq(outline);
            current_transform.set_if_neq(transform);
        } else {
            RectangleOutline::spawn(&mut commands, assets.rectangle.clone(), assets.blue.clone())
                .insert((
                    SelectionMemberOutline,
                    outline,
                    transform,
                    Visibility::Visible,
                ));
        }
    }
    for (entity, _, _) in outlines {
        commands.entity(entity).despawn();
    }
}

fn sync_snap_guides(
    mut commands: Commands,
    selection: Res<ImageSelection>,
    assets: Res<SelectionOutlineAssets>,
    camera: Single<&Projection, With<CanvasCamera>>,
    mut materials: ResMut<Assets<SnapGuideMaterial>>,
    mut lines: Query<
        (
            Entity,
            &mut Transform,
            &mut MeshMaterial2d<SnapGuideMaterial>,
        ),
        With<SnapGuideLine>,
    >,
) {
    let Projection::Orthographic(projection) = *camera else {
        return;
    };
    let guides = selection.snap_guides();
    if guides.is_empty() && lines.is_empty() {
        return;
    }
    for handle in &assets.guides {
        if materials
            .get(handle)
            .is_some_and(|guide| guide.style.world_units_per_point != projection.scale)
            && let Some(mut guide) = materials.get_mut(handle)
        {
            guide.style.world_units_per_point = projection.scale;
        }
    }
    let thickness = SNAP_GUIDE_THICKNESS * projection.scale;
    let mut lines = lines.iter_mut();
    for guide in guides {
        // The thickness also extends the line over the corners it joins.
        let size = (guide.end - guide.start).abs() + Vec2::splat(thickness);
        let transform =
            Transform::from_translation(((guide.start + guide.end) * 0.5).extend(SNAP_GUIDE_DEPTH))
                .with_scale(size.extend(1.0));
        let vertical = guide.start.x == guide.end.x;
        let material = &assets.guides[usize::from(!vertical)];
        if let Some((_, mut current, mut current_material)) = lines.next() {
            current.set_if_neq(transform);
            if current_material.0 != *material {
                current_material.0 = material.clone();
            }
        } else {
            commands.spawn((
                SnapGuideLine,
                Mesh2d(assets.rectangle.clone()),
                MeshMaterial2d(material.clone()),
                transform,
                Pickable::IGNORE,
            ));
        }
    }
    for (entity, _, _) in lines {
        commands.entity(entity).despawn();
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use bevy::{
        input::{keyboard::Key, mouse::MouseButtonInput},
        window::CursorMoved,
    };

    use std::sync::Arc;

    use crate::canvas::{
        board_images::ImageAsset,
        images::{PreparedImage, test_gif},
        rectangle_outline::RectangleOutlinePlugin,
    };

    fn test_app(scale: f32) -> (App, Entity) {
        let mut app = App::new();
        app.init_resource::<BoardImages>()
            .init_resource::<ImageLayers>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<WindowEvent>()
            .add_plugins((RectangleOutlinePlugin, ImageEditingPlugin));
        let window = app
            .world_mut()
            .spawn((
                PrimaryWindow,
                Window {
                    focused: true,
                    resolution: (800, 600).into(),
                    ..default()
                },
            ))
            .id();
        app.world_mut().spawn((
            CanvasCamera,
            Transform::IDENTITY,
            Projection::Orthographic(OrthographicProjection {
                scale,
                ..OrthographicProjection::default_2d()
            }),
        ));
        (app, window)
    }

    fn spawn_image(app: &mut App, depth: f32) -> Uuid {
        spawn_media(app, depth, "assets/img/test.png")
    }

    fn spawn_media(app: &mut App, depth: f32, path: &str) -> Uuid {
        let id = Uuid::new_v4();
        app.world_mut().resource_mut::<BoardImages>().insert(
            crate::canvas::board_images::ImageSnapshot {
                id,
                playback: Default::default(),
                orbit: Default::default(),
                code_hidden: false,
                content: crate::canvas::board_images::ImageContent::Media(Arc::new(ImageAsset {
                    path: path.into(),
                    pending: None,
                })),
                geometry: ImageGeometry {
                    translation: Vec3::new(0.0, 0.0, depth),
                    size: Vec2::new(120.0, 80.0),
                },
            },
        );
        id
    }

    #[test]
    fn space_tap_toggles_once_and_space_drag_preserves_the_selected_video() {
        use bevy::input::{
            mouse::{MouseScrollUnit, MouseWheel},
            touch::TouchPhase,
        };
        let (mut app, window) = test_app(1.0);
        let space = |app: &mut App, state| key(app, window, KeyCode::Space, Key::Space, state);
        app.add_systems(Update, navigate_canvas);
        let id = spawn_media(&mut app, 1.0, "assets/video/test.mp4");
        app.world_mut()
            .resource_mut::<ImageSelection>()
            .select_only(id);
        let mut actions = app.world().resource::<Messages<MediaAction>>().get_cursor();
        let mut toggles = |app: &App| {
            actions
                .read(app.world().resource::<Messages<MediaAction>>())
                .filter(|a| matches!(a, MediaAction::Toggle(target) if *target == id))
                .count()
        };
        space(&mut app, ButtonState::Pressed);
        app.update();
        assert_eq!(toggles(&app), usize::from(!navigation::ENABLED));
        space(&mut app, ButtonState::Released);
        app.update();
        assert_eq!(toggles(&app), usize::from(navigation::ENABLED));
        if !navigation::ENABLED {
            return;
        }
        point_at(&mut app, window, 400.0, 300.0);
        space(&mut app, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Pressed);
        app.update();
        assert_eq!(toggles(&app), 0);
        point_at(&mut app, window, 420.0, 310.0);
        space(&mut app, ButtonState::Released);
        click(&mut app, window, ButtonState::Released);
        point_at(&mut app, window, 500.0, 380.0);
        app.update();
        assert_eq!(toggles(&app), 0);
        assert_eq!(geometry(app.world(), id).translation, Vec3::Z);
        assert!(app.world().resource::<ImageSelection>().contains(id));
        let camera = app
            .world_mut()
            .query_filtered::<&Transform, With<CanvasCamera>>()
            .single(app.world())
            .unwrap();
        assert_eq!(camera.translation, Vec3::new(-20.0, 10.0, 0.0));

        space(&mut app, ButtonState::Pressed);
        app.world_mut()
            .write_message(WindowEvent::MouseWheel(MouseWheel {
                window,
                unit: MouseScrollUnit::Line,
                x: 0.0,
                y: 1.0,
                phase: TouchPhase::Moved,
            }));
        space(&mut app, ButtonState::Released);
        app.update();
        assert_eq!(toggles(&app), 0);
        let camera = app
            .world_mut()
            .query_filtered::<&Transform, With<CanvasCamera>>()
            .single(app.world())
            .unwrap();
        assert_eq!(camera.translation, Vec3::new(-20.0, 50.0, 0.0));
    }

    #[test]
    fn search_field_keeps_editing_shortcuts_off_the_board() {
        let (mut app, window) = test_app(1.0);
        let id = spawn_image(&mut app, 1.0);
        app.world_mut()
            .resource_mut::<ImageSelection>()
            .select_only(id);
        let field = app
            .world_mut()
            .spawn(crate::canvas::voice_search::SearchField)
            .id();
        app.insert_resource(InputFocus::from_entity(field));
        app.insert_resource(BoardClipboard::<Vec<ImageSnapshot>>::in_memory());
        queue_clipboard_key(&mut app, window, KeyCode::KeyV, true);
        key(
            &mut app,
            window,
            KeyCode::Delete,
            Key::Delete,
            ButtonState::Pressed,
        );
        app.update();
        assert!(app.world().resource::<BoardImages>().get(id).is_some());
        assert!(app.world().resource::<Messages<PasteImage>>().is_empty());
    }

    #[test]
    fn adds_and_moves_a_shader_and_leaves_delete_to_the_focused_editor() {
        let (mut app, window) = test_app(1.0);
        let g = Key::Character("g".into());
        key(
            &mut app,
            window,
            KeyCode::KeyG,
            g.clone(),
            ButtonState::Pressed,
        );
        key(&mut app, window, KeyCode::KeyG, g, ButtonState::Released);
        app.update();

        let board = app.world().resource::<BoardImages>();
        let shader = board.iter().next().unwrap();
        assert!(shader.shader().is_some());
        let id = shader.id;
        let top = 300.0 - shader.geometry.rect().max.y;
        point_at(&mut app, window, 400.0, top + 5.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 444.0, top + 30.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        assert_eq!(
            app.world()
                .resource::<BoardImages>()
                .get(id)
                .unwrap()
                .geometry
                .translation,
            Vec3::new(44.0, -25.0, 0.0),
        );

        let editor = app.world_mut().spawn(ShaderEditor(id)).id();
        app.insert_resource(InputFocus::from_entity(editor));
        key(
            &mut app,
            window,
            KeyCode::Delete,
            Key::Delete,
            ButtonState::Pressed,
        );
        app.update();
        assert!(app.world().resource::<BoardImages>().get(id).is_some());
    }

    #[test]
    fn undo_redo_edits_the_focused_shader_and_survives_recreating_the_editor() {
        use bevy::{
            asset::AssetPlugin,
            text::{
                EditableText, EditableTextSystems, TextEdit, TextPlugin,
                load_font_assets_into_font_collection,
            },
            ui::widget::update_editable_text_styles,
            window::RequestRedraw,
        };

        let (mut app, window) = test_app(1.0);
        app.add_plugins((AssetPlugin::default(), TextPlugin))
            .add_message::<RequestRedraw>()
            .add_systems(
                PostUpdate,
                (
                    update_editable_text_styles
                        .after(load_font_assets_into_font_collection)
                        .before(EditableTextSystems),
                    crate::canvas::shader::save_source.after(EditableTextSystems),
                ),
            );
        let g = Key::Character("g".into());
        key(
            &mut app,
            window,
            KeyCode::KeyG,
            g.clone(),
            ButtonState::Pressed,
        );
        key(&mut app, window, KeyCode::KeyG, g, ButtonState::Released);
        app.update();

        let shader = app.world().resource::<BoardImages>().iter().next().unwrap();
        let (id, original) = (shader.id, Arc::clone(shader.shader().unwrap()));
        let spawn_editor = |app: &mut App, source: &str| {
            let editor = app
                .world_mut()
                .spawn((ShaderEditor(id), EditableText::new(source), Node::default()))
                .id();
            app.insert_resource(InputFocus::from_entity(editor));
            app.update();
            editor
        };
        let edit = |app: &mut App, editor: Entity, action: TextEdit| {
            app.world_mut()
                .get_mut::<EditableText>(editor)
                .unwrap()
                .queue_edit(action);
            app.update();
        };
        let assert_source = |app: &App, editor, expected: &str| {
            let world = app.world();
            let shader = world.resource::<BoardImages>().get(id).unwrap();
            assert_eq!(shader.shader().unwrap().as_ref(), expected);
            assert!(world.get::<EditableText>(editor).unwrap().value() == expected);
        };

        let editor = spawn_editor(&mut app, &original);
        edit(&mut app, editor, TextEdit::SelectAll);
        let replacement = "void mainImage() { /* test ✓ */ }";
        edit(&mut app, editor, TextEdit::Insert(replacement.into()));
        assert_source(&app, editor, replacement);

        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        assert_source(&app, editor, &original);
        assert_eq!(
            app.world()
                .get::<EditableText>(editor)
                .unwrap()
                .editor()
                .selected_text(),
            Some(original.as_ref()),
        );

        queue_history_key(&mut app, window, HistoryStep::Redo);
        app.update();
        assert_source(&app, editor, replacement);
        app.world_mut().despawn(editor);
        let editor = spawn_editor(&mut app, replacement);

        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        assert_source(&app, editor, &original);
        edit(&mut app, editor, TextEdit::Insert("// new edit".into()));
        queue_history_key(&mut app, window, HistoryStep::Redo);
        app.update();
        assert_source(&app, editor, "// new edit");

        app.world_mut().resource_mut::<InputFocus>().clear();
        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        assert!(app.world().resource::<BoardImages>().get(id).is_none());
    }

    fn geometry(world: &World, id: Uuid) -> ImageGeometry {
        world.resource::<BoardImages>().get(id).unwrap().geometry
    }

    fn set_image_position(app: &mut App, image: Uuid, position: Vec2) {
        let mut geometry = geometry(app.world(), image);
        geometry.translation = position.extend(geometry.translation.z);
        app.world_mut()
            .resource_mut::<BoardImages>()
            .set_geometry(image, geometry);
    }

    fn point_at(app: &mut App, window: Entity, x: f32, y: f32) {
        app.world_mut()
            .write_message(WindowEvent::CursorMoved(CursorMoved {
                window,
                position: Vec2::new(x, y),
                delta: None,
            }));
    }

    fn click(app: &mut App, window: Entity, state: ButtonState) {
        app.world_mut()
            .write_message(WindowEvent::MouseButtonInput(MouseButtonInput {
                window,
                button: MouseButton::Left,
                state,
            }));
    }

    fn key(app: &mut App, window: Entity, key_code: KeyCode, logical_key: Key, state: ButtonState) {
        app.world_mut()
            .write_message(WindowEvent::KeyboardInput(KeyboardInput {
                key_code,
                logical_key,
                state,
                text: None,
                repeat: false,
                window,
            }));
    }

    pub(in crate::canvas) fn queue_clipboard_key(
        app: &mut App,
        window: Entity,
        key_code: KeyCode,
        with_modifier: bool,
    ) {
        let modifier = if cfg!(target_os = "macos") {
            Key::Super
        } else {
            Key::Control
        };
        if with_modifier {
            key(
                app,
                window,
                SHORTCUT_MODIFIERS[0],
                modifier.clone(),
                ButtonState::Pressed,
            );
        }
        let logical_key = Key::Character(if key_code == KeyCode::KeyC { "c" } else { "v" }.into());
        key(
            app,
            window,
            key_code,
            logical_key.clone(),
            ButtonState::Pressed,
        );
        key(app, window, key_code, logical_key, ButtonState::Released);
        if with_modifier {
            key(
                app,
                window,
                SHORTCUT_MODIFIERS[0],
                modifier,
                ButtonState::Released,
            );
        }
    }

    pub(in crate::canvas) fn queue_history_key(app: &mut App, window: Entity, step: HistoryStep) {
        let modifier = if cfg!(target_os = "macos") {
            Key::Super
        } else {
            Key::Control
        };
        key(
            app,
            window,
            SHORTCUT_MODIFIERS[0],
            modifier.clone(),
            ButtonState::Pressed,
        );
        if matches!(step, HistoryStep::Redo) {
            key(
                app,
                window,
                KeyCode::ShiftLeft,
                Key::Shift,
                ButtonState::Pressed,
            );
        }
        key(
            app,
            window,
            KeyCode::KeyZ,
            Key::Character("z".into()),
            ButtonState::Pressed,
        );
        key(
            app,
            window,
            KeyCode::KeyZ,
            Key::Character("z".into()),
            ButtonState::Released,
        );
        if matches!(step, HistoryStep::Redo) {
            key(
                app,
                window,
                KeyCode::ShiftLeft,
                Key::Shift,
                ButtonState::Released,
            );
        }
        key(
            app,
            window,
            SHORTCUT_MODIFIERS[0],
            modifier,
            ButtonState::Released,
        );
    }

    fn cursor(app: &App, window: Entity) -> SystemCursorIcon {
        *app.world()
            .get::<CursorIcon>(window)
            .unwrap()
            .as_system()
            .unwrap()
    }

    fn shown_handles(app: &mut App) -> Vec<Transform> {
        let world = app.world_mut();
        world
            .query_filtered::<(&Visibility, &Transform), With<ResizeHandle>>()
            .iter(world)
            .filter_map(|(visibility, transform)| {
                (*visibility == Visibility::Visible).then_some(*transform)
            })
            .collect()
    }

    fn member_outline_geometry(app: &mut App) -> Vec<(Vec2, Vec2, f32)> {
        let world = app.world_mut();
        let mut outlines: Vec<_> = world
            .query_filtered::<(&RectangleOutline, &Transform, &Visibility), With<SelectionMemberOutline>>()
            .iter(world)
            .filter(|(_, _, visibility)| **visibility == Visibility::Visible)
            .map(|(outline, transform, _)| {
                (transform.translation.truncate(), outline.size, outline.thickness)
            })
            .collect();
        outlines.sort_by(|left, right| left.0.x.total_cmp(&right.0.x));
        outlines
    }

    #[test]
    fn copies_a_mixed_selection_as_one_undoable_group_of_independent_objects() {
        let (mut app, window) = test_app(1.0);
        app.insert_resource(BoardClipboard::<Vec<ImageSnapshot>>::in_memory());
        let back = spawn_image(&mut app, 0.0);
        set_image_position(&mut app, back, Vec2::new(-48.0, 20.0));
        let front = Uuid::new_v4();
        let world = app.world_mut();
        let mut layers = world.resource_mut::<ImageLayers>();
        layers.next();
        let gif_depth = layers.next();
        world.resource_mut::<BoardImages>().insert(ImageSnapshot {
            id: front,
            playback: Default::default(),
            orbit: Default::default(),
            code_hidden: false,
            content: crate::canvas::board_images::ImageContent::Media(
                PreparedImage::gif(test_gif(), 256).unwrap().into_asset(),
            ),
            geometry: ImageGeometry {
                translation: Vec3::new(40.0, -12.0, gif_depth),
                size: Vec2::new(96.0, 48.0),
            },
        });

        point_at(&mut app, window, 275.0, 230.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 500.0, 350.0);
        click(&mut app, window, ButtonState::Released);
        queue_clipboard_key(&mut app, window, KeyCode::KeyC, true);
        app.update();

        set_image_position(&mut app, back, Vec2::new(-120.0, 20.0));
        point_at(&mut app, window, 640.0, 180.0);
        queue_clipboard_key(&mut app, window, KeyCode::KeyV, true);
        app.update();

        let world = app.world();
        let ids = world.resource::<ImageSelection>().images.clone();
        let [back_copy, front_copy] = ids.as_slice() else {
            panic!("expected two selected copies");
        };
        let board = world.resource::<BoardImages>();
        assert_eq!(board.iter().count(), 4);
        for (&id, source, position) in [
            (back_copy, back, Vec2::new(202.0, 128.0)),
            (front_copy, front, Vec2::new(290.0, 96.0)),
        ] {
            assert_ne!(id, source);
            let copy = board.get(id).unwrap();
            let source = board.get(source).unwrap();
            assert!(Arc::ptr_eq(copy.media().unwrap(), source.media().unwrap()));
            assert_eq!(copy.geometry.size, source.geometry.size);
            assert_eq!(copy.geometry.translation.truncate(), position);
        }
        assert!(geometry(world, front).translation.z < geometry(world, *back_copy).translation.z);
        assert!(
            geometry(world, *back_copy).translation.z < geometry(world, *front_copy).translation.z
        );

        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.iter().count(), 2);
        assert!(ids.iter().all(|&id| board.get(id).is_none()));
        queue_history_key(&mut app, window, HistoryStep::Redo);
        app.update();
        let board = app.world().resource::<BoardImages>();
        assert_eq!(board.iter().count(), 4);
        assert!(ids.iter().all(|&id| board.get(id).is_some()));
    }

    #[test]
    fn requests_external_image_paste_when_the_system_clipboard_has_changed() {
        let (mut app, window) = test_app(1.0);
        app.insert_resource(BoardClipboard::<Vec<ImageSnapshot>>::in_memory());
        let id = spawn_image(&mut app, 0.0);
        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        queue_clipboard_key(&mut app, window, KeyCode::KeyC, true);
        queue_clipboard_key(&mut app, window, KeyCode::KeyV, true);
        app.update();

        let world = app.world_mut();
        let duplicate = world.resource::<ImageSelection>().images[0];
        assert_ne!(duplicate, id);
        assert_eq!(
            geometry(world, duplicate).translation.truncate(),
            PASTE_OFFSET
        );
        let mut paste_requests = world.resource::<Messages<PasteImage>>().get_cursor();
        assert_eq!(
            paste_requests
                .read(world.resource::<Messages<PasteImage>>())
                .count(),
            0
        );
        world
            .resource_mut::<BoardClipboard<Vec<ImageSnapshot>>>()
            .replace_with_external_copy();

        queue_clipboard_key(&mut app, window, KeyCode::KeyV, true);
        app.update();
        let world = app.world();
        assert_eq!(world.resource::<BoardImages>().iter().count(), 2);
        assert_eq!(
            paste_requests
                .read(world.resource::<Messages<PasteImage>>())
                .count(),
            1
        );
    }

    #[test]
    fn selects_and_moves_the_top_image_and_clicking_empty_space_clears_selection() {
        let (mut app, window) = test_app(1.0);
        let back = spawn_image(&mut app, 0.0);
        let front = spawn_image(&mut app, 1.0);
        point_at(&mut app, window, 410.0, 290.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        app.update();

        assert_eq!(app.world().resource::<ImageSelection>().images, [front]);
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);
        assert_eq!(shown_handles(&mut app).len(), 4);

        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 435.0, 300.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);

        point_at(&mut app, window, 460.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        point_at(&mut app, window, 470.0, 310.0);
        app.update();

        assert_eq!(
            geometry(app.world(), front).translation,
            Vec3::new(50.0, -20.0, 1.0)
        );
        assert_eq!(geometry(app.world(), back).translation, Vec3::ZERO);
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);

        point_at(&mut app, window, 620.0, 420.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        app.update();

        assert!(app.world().resource::<ImageSelection>().images.is_empty());
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);
        assert!(shown_handles(&mut app).is_empty());
    }

    fn guide_lines(app: &mut App) -> usize {
        app.world_mut()
            .query_filtered::<(), With<SnapGuideLine>>()
            .iter(app.world())
            .count()
    }

    #[test]
    fn dragged_image_snaps_to_a_neighbour_and_shows_guides_unless_the_modifier_is_held() {
        let (mut app, window) = test_app(1.0);
        spawn_image(&mut app, 0.0);
        let moving = spawn_image(&mut app, 1.0);
        set_image_position(&mut app, moving, Vec2::new(300.0, 0.0));
        point_at(&mut app, window, 700.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        app.update();
        assert_eq!(guide_lines(&mut app), 0);

        // Left edge 2 past the neighbour's right edge and 3 above its top, centre and bottom.
        point_at(&mut app, window, 522.0, 297.0);
        app.update();
        assert_eq!(
            geometry(app.world(), moving).translation,
            Vec3::new(120.0, 0.0, 1.0)
        );
        assert_eq!(guide_lines(&mut app), 4);

        let modifier = if cfg!(target_os = "macos") {
            Key::Super
        } else {
            Key::Control
        };
        key(
            &mut app,
            window,
            SHORTCUT_MODIFIERS[0],
            modifier.clone(),
            ButtonState::Pressed,
        );
        app.update();
        assert_eq!(
            geometry(app.world(), moving).translation,
            Vec3::new(122.0, 3.0, 1.0)
        );
        assert_eq!(guide_lines(&mut app), 0);

        key(
            &mut app,
            window,
            SHORTCUT_MODIFIERS[0],
            modifier,
            ButtonState::Released,
        );
        click(&mut app, window, ButtonState::Released);
        app.update();
        assert_eq!(
            geometry(app.world(), moving).translation,
            Vec3::new(120.0, 0.0, 1.0)
        );
        assert_eq!(guide_lines(&mut app), 0);
    }

    #[test]
    fn marquee_updates_partial_intersections_and_group_bounds_during_drag() {
        let (mut app, window) = test_app(1.0);
        app.world_mut()
            .get_mut::<Window>(window)
            .unwrap()
            .resolution =
            bevy::window::WindowResolution::new(1600, 1200).with_scale_factor_override(2.0);
        let left = spawn_image(&mut app, 0.0);
        let right = spawn_image(&mut app, 1.0);
        let outside = spawn_image(&mut app, 2.0);
        set_image_position(&mut app, left, Vec2::new(-80.0, 0.0));
        set_image_position(&mut app, right, Vec2::new(70.0, 40.0));
        set_image_position(&mut app, outside, Vec2::new(195.0, 0.0));

        // Drag from the bottom right toward the top left, just touching the right image.
        point_at(&mut app, window, 410.0, 330.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 360.0, 282.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::Crosshair);
        assert!(shown_handles(&mut app).is_empty());
        let member_geometry = [
            (Vec2::new(-80.0, 0.0), Vec2::new(120.0, 80.0), 0.5),
            (Vec2::new(70.0, 40.0), Vec2::new(120.0, 80.0), 0.5),
        ];
        assert_eq!(member_outline_geometry(&mut app), member_geometry);

        let world = app.world_mut();
        let outline = world
            .query_filtered::<Entity, With<ImageSelectionOutline>>()
            .single(world)
            .unwrap();
        let marquee = world
            .query_filtered::<Entity, With<MarqueeOutline>>()
            .single(world)
            .unwrap();
        let selection = &world.resource::<ImageSelection>().images;
        assert_eq!(selection.len(), 2);
        assert!(selection.contains(&left) && selection.contains(&right));
        assert_eq!(world.get::<Visibility>(outline), Some(&Visibility::Visible));
        assert_eq!(
            world.get::<RectangleOutline>(outline).unwrap().size,
            Vec2::new(270.0, 120.0)
        );
        assert_eq!(world.get::<Visibility>(marquee), Some(&Visibility::Visible));
        assert_eq!(
            world.get::<RectangleOutline>(marquee).unwrap().size,
            Vec2::new(50.0, 48.0)
        );
        let fill = world
            .query_filtered::<Entity, With<MarqueeFill>>()
            .single(world)
            .unwrap();
        assert_eq!(world.get::<Visibility>(fill), Some(&Visibility::Visible));
        assert_eq!(
            world.get::<Transform>(fill).unwrap().scale,
            Vec3::new(50.0, 48.0, 1.0)
        );
        let material = &world.get::<MeshMaterial2d<ColorMaterial>>(fill).unwrap().0;
        let material = world
            .resource::<Assets<ColorMaterial>>()
            .get(material)
            .unwrap();
        assert_eq!(
            material.color,
            SELECTION_BLUE.with_alpha(MARQUEE_FILL_OPACITY)
        );

        point_at(&mut app, window, 360.0, 310.0);
        app.update();
        assert!(member_outline_geometry(&mut app).is_empty());
        let world = app.world();
        assert_eq!(world.resource::<ImageSelection>().images, [left]);
        assert_eq!(
            world.get::<RectangleOutline>(outline).unwrap().size,
            Vec2::new(120.0, 80.0)
        );

        point_at(&mut app, window, 410.0, 330.0);
        app.update();
        let world = app.world();
        assert!(world.resource::<ImageSelection>().images.is_empty());
        assert_eq!(world.get::<Visibility>(outline), Some(&Visibility::Hidden));
        assert_eq!(world.get::<Visibility>(marquee), Some(&Visibility::Hidden));

        point_at(&mut app, window, 360.0, 282.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        assert_eq!(member_outline_geometry(&mut app), member_geometry);
        let world = app.world();
        assert_eq!(world.get::<Visibility>(marquee), Some(&Visibility::Hidden));
        assert_eq!(world.get::<Visibility>(fill), Some(&Visibility::Hidden));
        let selection = &world.resource::<ImageSelection>().images;
        assert_eq!(selection.len(), 2);
        assert!(selection.contains(&left) && selection.contains(&right));
        assert_eq!(
            world.get::<RectangleOutline>(outline).unwrap().size,
            Vec2::new(270.0, 120.0)
        );
        let center = world
            .get::<Transform>(outline)
            .unwrap()
            .translation
            .truncate();
        assert_eq!(center, Vec2::new(-5.0, 20.0));
        let handles = shown_handles(&mut app);
        assert_eq!(handles.len(), 4);
        for corner in CORNERS {
            let expected = center + Vec2::new(135.0, 60.0) * corner;
            assert!(
                handles
                    .iter()
                    .any(|handle| handle.translation.truncate() == expected)
            );
        }
    }

    #[test]
    fn edits_selected_images_together_and_records_each_gesture_once() {
        let (mut app, window) = test_app(1.0);
        let left = spawn_image(&mut app, 0.0);
        let right = spawn_image(&mut app, 1.0);
        set_image_position(&mut app, left, Vec2::new(-80.0, 0.0));
        set_image_position(&mut app, right, Vec2::new(70.0, 40.0));
        let mut right_geometry = geometry(app.world(), right);
        right_geometry.size = Vec2::new(60.0, 40.0);
        app.world_mut()
            .resource_mut::<BoardImages>()
            .set_geometry(right, right_geometry);
        let read_geometry = |app: &App| [left, right].map(|id| geometry(app.world(), id));
        let initial = read_geometry(&app);

        point_at(&mut app, window, 230.0, 360.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 510.0, 220.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        point_at(&mut app, window, 320.0, 300.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);

        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 340.0, 310.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::Default);

        click(&mut app, window, ButtonState::Released);
        app.update();
        let moved = read_geometry(&app);
        for (before, after) in initial.into_iter().zip(moved) {
            assert_eq!(
                after.translation,
                before.translation + Vec3::new(20.0, -10.0, 0.0)
            );
            assert_eq!(after.size, before.size);
        }

        point_at(&mut app, window, 520.0, 250.0);
        app.update();
        assert_eq!(cursor(&app, window), SystemCursorIcon::NeswResize);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 580.0, 225.0);
        app.update();
        assert_eq!(read_geometry(&app)[0].size, Vec2::new(150.0, 100.0));
        point_at(&mut app, window, 640.0, 200.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        let world = app.world_mut();
        let mut camera = world.query_filtered::<&mut Projection, With<CanvasCamera>>();
        let Projection::Orthographic(projection) = &mut *camera.single_mut(world).unwrap() else {
            panic!("expected an orthographic camera");
        };
        projection.scale = 2.0;
        app.update();

        let resized = read_geometry(&app);
        assert_eq!(resized[0].translation, Vec3::new(-30.0, 10.0, 0.0));
        assert_eq!(resized[0].size, Vec2::new(180.0, 120.0));
        assert_eq!(resized[1].translation, Vec3::new(195.0, 70.0, 1.0));
        assert_eq!(resized[1].size, Vec2::new(90.0, 60.0));
        assert_eq!(
            member_outline_geometry(&mut app),
            resized.map(|geometry| (geometry.translation.truncate(), geometry.size, 2.0))
        );

        for (step, expected) in [
            (HistoryStep::Undo, moved),
            (HistoryStep::Undo, initial),
            (HistoryStep::Redo, moved),
            (HistoryStep::Redo, resized),
        ] {
            queue_history_key(&mut app, window, step);
            app.update();
            assert_eq!(read_geometry(&app), expected);
        }

        key(
            &mut app,
            window,
            KeyCode::Delete,
            Key::Delete,
            ButtonState::Pressed,
        );
        app.update();
        assert!(app.world().resource::<BoardImages>().get(left).is_none());
        assert!(app.world().resource::<BoardImages>().get(right).is_none());
        assert!(member_outline_geometry(&mut app).is_empty());
        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        assert_eq!(read_geometry(&app), resized);
    }

    #[test]
    fn selection_outline_tracks_the_image_and_keeps_its_screen_thickness() {
        let (mut app, window) = test_app(2.0);
        let image = spawn_image(&mut app, 1.0);
        app.update();

        let world = app.world_mut();
        let outline = world
            .query_filtered::<Entity, With<ImageSelectionOutline>>()
            .single(world)
            .unwrap();
        assert_eq!(world.get::<Visibility>(outline), Some(&Visibility::Hidden));
        assert!(world.get::<ChildOf>(outline).is_none());

        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 420.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        let world = app.world_mut();
        assert_eq!(world.get::<Visibility>(outline), Some(&Visibility::Visible));
        let translation = world.get::<Transform>(outline).unwrap().translation;
        let image_transform = geometry(world, image);
        assert_eq!(
            translation.truncate(),
            image_transform.translation.truncate()
        );
        assert!(translation.z > image_transform.translation.z && translation.z < HANDLE_DEPTH);
        let rect = world.get::<RectangleOutline>(outline).unwrap();
        assert_eq!(rect.size, Vec2::new(120.0, 80.0));
        assert_eq!(rect.thickness, SELECTION_OUTLINE_THICKNESS * 2.0);
        let edges: Vec<_> = world
            .get::<Children>(outline)
            .unwrap()
            .into_iter()
            .copied()
            .collect();
        assert_eq!(edges.len(), 4);
        for entity in edges {
            let scale = world.get::<Transform>(entity).unwrap().scale.truncate();
            assert_eq!(scale.min_element(), rect.thickness);
        }

        let mut camera = world.query_filtered::<&mut Projection, With<CanvasCamera>>();
        let Projection::Orthographic(projection) = &mut *camera.single_mut(world).unwrap() else {
            panic!("expected an orthographic camera");
        };
        projection.scale = 1.0;
        app.update();
        let rect = app.world().get::<RectangleOutline>(outline).unwrap();
        assert_eq!(rect.size, Vec2::new(120.0, 80.0));
        assert_eq!(rect.thickness, SELECTION_OUTLINE_THICKNESS);

        point_at(&mut app, window, 700.0, 500.0);
        click(&mut app, window, ButtonState::Pressed);
        app.update();
        assert_eq!(
            app.world().get::<Visibility>(outline),
            Some(&Visibility::Hidden)
        );
    }

    #[test]
    fn corner_drag_keeps_the_opposite_corner_and_aspect_ratio_at_non_default_zoom() {
        let (mut app, window) = test_app(2.0);
        let image = spawn_image(&mut app, 1.0);
        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        point_at(&mut app, window, 370.0, 280.0);
        app.update();

        assert_eq!(cursor(&app, window), SystemCursorIcon::NwseResize);
        let handles = shown_handles(&mut app);
        assert_eq!(handles.len(), 4);
        for handle in handles {
            assert_eq!(handle.translation.truncate().abs(), Vec2::new(60.0, 40.0));
            assert_eq!(handle.scale.truncate(), Vec2::splat(12.0));
        }

        point_at(&mut app, window, 432.0, 278.0);
        click(&mut app, window, ButtonState::Pressed);
        app.update();

        assert_eq!(cursor(&app, window), SystemCursorIcon::NeswResize);
        assert_eq!(geometry(app.world(), image).size, Vec2::new(120.0, 80.0));

        point_at(&mut app, window, 462.0, 258.0);
        app.update();

        assert_eq!(geometry(app.world(), image).size, Vec2::new(180.0, 120.0));
        assert_eq!(
            geometry(app.world(), image).translation,
            Vec3::new(30.0, 20.0, 1.0)
        );
        let world = app.world_mut();
        let outline = world
            .query_filtered::<&RectangleOutline, With<ImageSelectionOutline>>()
            .single(world)
            .unwrap();
        assert_eq!(outline.size, Vec2::new(180.0, 120.0));

        point_at(&mut app, window, 350.0, 345.0);
        click(&mut app, window, ButtonState::Released);
        app.update();

        let image = geometry(app.world(), image);
        let size = image.size;
        let center = image.translation.truncate();
        assert!(size.abs_diff_eq(Vec2::new(32.0, 64.0 / 3.0), 0.001));
        assert!((center - size * 0.5).abs_diff_eq(Vec2::new(-60.0, -40.0), 0.001));
    }

    #[test]
    fn undoes_and_redoes_each_drag_and_the_deletion_in_order() {
        let (mut app, window) = test_app(1.0);
        let image = spawn_image(&mut app, 1.0);
        let geometry = |app: &mut App| {
            app.world()
                .resource::<BoardImages>()
                .get(image)
                .map(|image| image.geometry)
        };
        let initial = geometry(&mut app);

        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 430.0, 305.0);
        app.update();
        point_at(&mut app, window, 460.0, 310.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        let moved = geometry(&mut app);
        assert_eq!(moved.unwrap().translation, Vec3::new(60.0, -10.0, 1.0));

        point_at(&mut app, window, 520.0, 270.0);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 535.0, 260.0);
        app.update();
        point_at(&mut app, window, 550.0, 250.0);
        click(&mut app, window, ButtonState::Released);
        app.update();
        let resized = geometry(&mut app);
        assert_eq!(resized.unwrap().size, Vec2::new(150.0, 100.0));
        key(
            &mut app,
            window,
            KeyCode::Delete,
            Key::Delete,
            ButtonState::Pressed,
        );
        app.update();
        assert!(geometry(&mut app).is_none());

        for expected in [resized, moved, initial] {
            queue_history_key(&mut app, window, HistoryStep::Undo);
            app.update();
            assert_eq!(geometry(&mut app), expected);
        }
        for expected in [moved, resized, None] {
            queue_history_key(&mut app, window, HistoryStep::Redo);
            app.update();
            assert_eq!(geometry(&mut app), expected);
        }
    }

    #[test]
    fn dragging_an_image_restored_in_the_same_frame_clears_redo() {
        let (mut app, window) = test_app(1.0);
        let image = spawn_image(&mut app, 1.0);
        point_at(&mut app, window, 400.0, 300.0);
        click(&mut app, window, ButtonState::Pressed);
        click(&mut app, window, ButtonState::Released);
        key(
            &mut app,
            window,
            KeyCode::Backspace,
            Key::Backspace,
            ButtonState::Pressed,
        );
        app.update();

        queue_history_key(&mut app, window, HistoryStep::Undo);
        click(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 440.0, 300.0);
        click(&mut app, window, ButtonState::Released);
        queue_history_key(&mut app, window, HistoryStep::Redo);
        app.update();

        assert_eq!(
            geometry(app.world(), image).translation,
            Vec3::new(40.0, 0.0, 1.0)
        );
    }
}
