//! Text blocks. T adds one at the pointer and starts typing into it; a double click or Enter on a
//! selected block types into it again, and Escape or a click elsewhere stops typing. A block keeps
//! its own line breaks and is never wrapped, so resizing it scales its text. The colour panel at
//! the bottom of the window colours the block being typed into, or the selected blocks, whole.
//!
//! The board draws blocks as world-space text. While a block is typed into, an editable text
//! field placed over it takes its place and the block follows the field's size.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use bevy::{
    input::ButtonState,
    input_focus::{FocusCause, InputFocus, tab_navigation::TabIndex},
    prelude::*,
    sprite::Anchor,
    text::{
        EditableText, FontHinting, FontSize, LineHeight, TextCursorStyle, TextEdit, TextLayoutInfo,
    },
    ui_widgets::TextInput,
    window::{PrimaryWindow, RequestRedraw, SystemCursorIcon, WindowEvent},
};
use uuid::Uuid;

use super::{
    CanvasCamera, SCREEN_TO_WORLD, SHORTCUT_MODIFIERS,
    board_images::{
        BoardImages, ImageContent, ImageGeometry, ImageLayers, ImageSnapshot, SyncVisibleImages,
    },
    drawing::{Brush, PALETTE, panel_rect, swatch_at},
    history::{ImageEdit, ImageHistory},
    image_editing::{EditImages, ImageSelection},
    navigate_canvas, screen_offset,
    shader::ShaderEditor,
};

/// New blocks have letters this large on screen, whatever the zoom.
const DEFAULT_FONT_POINTS: f32 = 32.0 * super::NEW_ITEM_SCALE;
const DEFAULT_COLOR: [u8; 4] = PALETTE[0];
/// Line height as a multiple of the font size.
const LINE_HEIGHT: f32 = 1.2;
/// An empty block is this many font sizes wide, so that it keeps an area to click.
const MIN_WIDTH_EMS: f32 = 0.3;
/// Glyphs are rasterized at most this large; larger text is scaled up.
const MAX_RASTER_POINTS: f32 = 256.0;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// How far, in screen points, the second press of a double click may land from the first.
const DOUBLE_CLICK_SLOP: f32 = 6.0;
const SELECTION_COLOR: Color = Color::srgba(0.28, 0.58, 1.0, 0.35);
const MODIFIER_KEYS: [KeyCode; 6] = [
    KeyCode::AltLeft,
    KeyCode::AltRight,
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::ShiftLeft,
    KeyCode::ShiftRight,
];

pub(super) struct TextPlugin;

/// Decides what the colour panel colours and places the field of the block being typed into.
#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct UpdateTextTool;

impl Plugin for TextPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<TextTool>().add_systems(
            Update,
            (
                read_text_input.after(navigate_canvas).before(EditImages),
                sync_editor
                    .in_set(UpdateTextTool)
                    .after(EditImages)
                    .before(SyncVisibleImages),
                sync_texts.after(SyncVisibleImages),
            ),
        );
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(in crate::canvas) struct TextBlock {
    pub text: Arc<str>,
    pub color: [u8; 4],
    /// The font size, in board units, at which the text measures `size`.
    pub font_size: f32,
    pub size: Vec2,
}

impl TextBlock {
    /// The font size, in board units, of the block drawn at `geometry`.
    pub(in crate::canvas) fn font_size_at(&self, geometry: ImageGeometry) -> f32 {
        self.font_size * geometry.size.y / self.size.y
    }
}

/// A text block on screen; [`SyncVisibleImages`] spawns and despawns it with its item.
#[derive(Component)]
#[require(Transform, Visibility)]
pub(super) struct TextItem {
    pub id: Uuid,
}

/// The field of the block being typed into.
#[derive(Component)]
pub(super) struct TextEditor;

#[derive(Resource)]
pub(super) struct TextTool {
    session: Option<Session>,
    /// The colour of new blocks: the last one picked for text.
    color: [u8; 4],
    /// Set while the colour panel colours text, with the colour the blocks share, if any.
    palette: Option<Option<[u8; 4]>>,
    pointer: Option<Vec2>,
    modifiers: ButtonInput<KeyCode>,
    last_press: Option<(Instant, Vec2)>,
}

impl Default for TextTool {
    fn default() -> Self {
        Self {
            session: None,
            color: DEFAULT_COLOR,
            palette: None,
            pointer: None,
            modifiers: default(),
            last_press: None,
        }
    }
}

struct Session {
    id: Uuid,
    editor: Entity,
    /// The block before typing began; `None` for a block that typing created.
    before: Option<ImageSnapshot>,
    /// Where on the board to put the caret once the field has its layout.
    caret: Option<Vec2>,
}

impl TextTool {
    /// `Some` while the colour panel colours text, holding the colour the blocks share.
    pub(super) fn palette(&self) -> Option<Option<[u8; 4]>> {
        self.palette
    }

    fn on_palette(&self, window: Vec2, position: Vec2) -> bool {
        self.palette.is_some() && panel_rect(window).contains(position)
    }

    fn in_editor(&self, board: &BoardImages, point: Vec2) -> bool {
        self.session
            .as_ref()
            .and_then(|session| board.get(session.id))
            .is_some_and(|item| item.geometry.rect().contains(point))
    }

    /// Whether a press at window position `position`, board point `point`, is text's: on the
    /// colour panel while it colours text, or in the block being typed into, away from its
    /// resize handles.
    pub(super) fn takes_press(
        &self,
        board: &BoardImages,
        window: Vec2,
        position: Vec2,
        point: Vec2,
        on_handle: bool,
    ) -> bool {
        self.on_palette(window, position) || !on_handle && self.in_editor(board, point)
    }

    pub(super) fn cursor(
        &self,
        board: &BoardImages,
        window: Vec2,
        position: Vec2,
        point: Vec2,
        on_handle: bool,
    ) -> Option<SystemCursorIcon> {
        if self.on_palette(window, position) {
            return Some(if swatch_at(window, position).is_some() {
                SystemCursorIcon::Pointer
            } else {
                SystemCursorIcon::Default
            });
        }
        (!on_handle && self.in_editor(board, point)).then_some(SystemCursorIcon::Text)
    }
}

fn read_text_input(
    mut commands: Commands,
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    camera: Single<(Entity, &Transform, &Projection), With<CanvasCamera>>,
    mut events: MessageReader<WindowEvent>,
    mut tool: ResMut<TextTool>,
    mut board: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut history: ResMut<ImageHistory>,
    mut selection: ResMut<ImageSelection>,
    mut focus: ResMut<InputFocus>,
    (shader_editors, text_editors): (
        Query<(), With<ShaderEditor>>,
        Query<&EditableText, With<TextEditor>>,
    ),
    brush: Option<Res<Brush>>,
    menu: Option<Res<super::settings_menu::SettingsMenu>>,
    search: Option<Res<super::voice_search::VoiceSearch>>,
) {
    let (window_entity, window) = *window;
    let (camera_entity, camera_transform, projection) = *camera;
    let tool = &mut *tool;
    // Typing stops when the field loses the keyboard or the block goes away.
    if let Some(session) = &tool.session
        && (focus.get() != Some(session.editor) || board.get(session.id).is_none())
        && let Some(session) = tool.session.take()
    {
        finish(
            session,
            &text_editors,
            &mut commands,
            &mut board,
            &mut history,
            &mut selection,
            &mut focus,
        );
    }
    if menu.is_some_and(|menu| menu.blocks_board_input()) {
        events.clear();
        tool.pointer = window.cursor_position();
        tool.modifiers.reset_all();
        tool.last_press = None;
        return;
    }
    let Projection::Orthographic(projection) = projection else {
        return;
    };
    let scale = projection.scale;
    let viewport = Rect::from_corners(Vec2::ZERO, window.size());
    let center = camera_transform.translation.truncate();
    let to_world = |position| center + screen_offset(position, viewport.size()) * scale;
    let over_search = |position| {
        search
            .as_ref()
            .is_some_and(|panel| panel.covers(position, window.width()))
    };
    let drawing = brush.is_some_and(|brush| brush.is_active());

    for event in events.read() {
        match event {
            WindowEvent::CursorMoved(event) if event.window == window_entity => {
                tool.pointer = Some(event.position);
            }
            WindowEvent::CursorLeft(event) if event.window == window_entity => {
                tool.pointer = None;
            }
            WindowEvent::WindowFocused(event)
                if event.window == window_entity && !event.focused =>
            {
                tool.modifiers.reset_all();
            }
            WindowEvent::KeyboardInput(event) if event.window == window_entity => {
                let key = event.key_code;
                if MODIFIER_KEYS.contains(&key) || SHORTCUT_MODIFIERS.contains(&key) {
                    match event.state {
                        ButtonState::Pressed => tool.modifiers.press(key),
                        ButtonState::Released => tool.modifiers.release(key),
                    }
                    continue;
                }
                let typing = tool.session.is_some()
                    || focus
                        .get()
                        .is_some_and(|entity| shader_editors.contains(entity));
                if event.state != ButtonState::Pressed
                    || event.repeat
                    || typing
                    || !window.focused
                    || tool.modifiers.get_pressed().next().is_some()
                {
                    continue;
                }
                match key {
                    KeyCode::KeyT => {
                        let font_size = DEFAULT_FONT_POINTS * scale;
                        let top_left = tool
                            .pointer
                            .or(window.cursor_position())
                            .filter(|&position| {
                                viewport.contains(position)
                                    && !over_search(position)
                                    && !panel_rect(viewport.size()).contains(position)
                            })
                            .map_or(center + Vec2::new(-1.0, 1.0) * font_size * 0.5, to_world);
                        let item =
                            add_block(top_left, font_size, tool.color, &mut board, &mut layers);
                        selection.select_only(item.id);
                        tool.session = Some(start(
                            &mut commands,
                            &mut focus,
                            camera_entity,
                            &item,
                            None,
                            None,
                        ));
                    }
                    KeyCode::Enter | KeyCode::NumpadEnter => {
                        if let &[id] = selection.images()
                            && let Some(item) = board.get(id).filter(|item| item.text().is_some())
                        {
                            let item = item.clone();
                            tool.session = Some(start(
                                &mut commands,
                                &mut focus,
                                camera_entity,
                                &item,
                                Some(item.clone()),
                                None,
                            ));
                        }
                    }
                    _ => {}
                }
            }
            WindowEvent::MouseButtonInput(event)
                if event.window == window_entity
                    && event.button == MouseButton::Left
                    && event.state == ButtonState::Pressed =>
            {
                let Some(position) =
                    tool.pointer
                        .or(window.cursor_position())
                        .filter(|&position| {
                            window.focused && viewport.contains(position) && !over_search(position)
                        })
                else {
                    continue;
                };
                if drawing {
                    tool.last_press = None;
                    continue;
                }
                if tool.on_palette(viewport.size(), position) {
                    if let Some(index) = swatch_at(viewport.size(), position) {
                        recolor(PALETTE[index], tool, &mut board, &mut history, &selection);
                    }
                    tool.last_press = None;
                    continue;
                }
                let now = Instant::now();
                let double = tool.last_press.take().is_some_and(|(time, at)| {
                    now.duration_since(time) <= DOUBLE_CLICK
                        && at.distance(position) <= DOUBLE_CLICK_SLOP
                });
                if !double {
                    tool.last_press = Some((now, position));
                    continue;
                }
                let point = to_world(position);
                let Some(item) = board
                    .at(point)
                    .filter(|item| item.text().is_some())
                    .cloned()
                else {
                    continue;
                };
                if tool
                    .session
                    .as_ref()
                    .is_some_and(|session| session.id == item.id)
                {
                    continue;
                }
                if let Some(session) = tool.session.take() {
                    finish(
                        session,
                        &text_editors,
                        &mut commands,
                        &mut board,
                        &mut history,
                        &mut selection,
                        &mut focus,
                    );
                }
                selection.select_only(item.id);
                tool.session = Some(start(
                    &mut commands,
                    &mut focus,
                    camera_entity,
                    &item,
                    Some(item.clone()),
                    Some(point),
                ));
            }
            _ => {}
        }
    }

    if !window.focused {
        tool.modifiers.reset_all();
    }
}

/// Adds an empty block with its top left corner at `top_left`. Typing records it in the
/// history once it has text, see [`finish`].
fn add_block(
    top_left: Vec2,
    font_size: f32,
    color: [u8; 4],
    board: &mut BoardImages,
    layers: &mut ImageLayers,
) -> ImageSnapshot {
    let size = Vec2::new(font_size * MIN_WIDTH_EMS, font_size * LINE_HEIGHT);
    let item = ImageSnapshot {
        id: Uuid::new_v4(),
        content: ImageContent::Text(Arc::new(TextBlock {
            text: Arc::from(""),
            color,
            font_size,
            size,
        })),
        geometry: ImageGeometry {
            translation: (top_left + size * Vec2::new(0.5, -0.5)).extend(layers.next()),
            size,
        },
        playback: default(),
        orbit: default(),
        code_hidden: false,
    };
    board.insert(item.clone());
    item
}

/// Spawns the field over `item` and gives it the keyboard.
fn start(
    commands: &mut Commands,
    focus: &mut InputFocus,
    camera: Entity,
    item: &ImageSnapshot,
    before: Option<ImageSnapshot>,
    caret: Option<Vec2>,
) -> Session {
    let block = item.text().expect("only text blocks are typed into");
    let mut editable = EditableText::new(&*block.text);
    editable.allow_newlines = true;
    // The block scales its layout with the font, so glyphs keep fractional positions.
    editable.editor_mut().set_quantize(false);
    let color = srgba(block.color);
    let editor = commands
        .spawn((
            TextEditor,
            TextInput,
            editable,
            Node {
                position_type: PositionType::Absolute,
                ..default()
            },
            UiTransform::IDENTITY,
            TextFont::from_font_size(DEFAULT_FONT_POINTS),
            TextColor(color),
            LineHeight::RelativeToFont(LINE_HEIGHT),
            TextLayout::new(Justify::Left, LineBreak::NoWrap),
            // Board text is not pixel aligned either, so the field measures like the block.
            FontHinting::Disabled,
            TextCursorStyle {
                color,
                selection_color: SELECTION_COLOR,
                unfocused_selection_color: Color::NONE,
                ..default()
            },
            TextLayoutInfo::default(),
            TabIndex(0),
            UiTargetCamera(camera),
            // Shown once placed over the block.
            Visibility::Hidden,
        ))
        .id();
    focus.set(editor, FocusCause::Navigated);
    Session {
        id: item.id,
        editor,
        before,
        caret,
    }
}

/// Removes the field and records what typing did. A block left without text goes away.
fn finish(
    session: Session,
    fields: &Query<&EditableText, With<TextEditor>>,
    commands: &mut Commands,
    board: &mut BoardImages,
    history: &mut ImageHistory,
    selection: &mut ImageSelection,
    focus: &mut InputFocus,
) {
    // Keys typed since the block last followed the field still count.
    if let Ok(field) = fields.get(session.editor) {
        update_block(board, session.id, Some(&field.value().to_string()), None);
    }
    commands.entity(session.editor).try_despawn();
    if focus.get() == Some(session.editor) {
        focus.clear();
    }
    let Some(after) = board.get(session.id).cloned() else {
        return;
    };
    let empty = after
        .text()
        .is_none_or(|block| block.text.trim().is_empty());
    if empty {
        board.remove(after.id);
        selection.deselect(after.id);
        if let Some(before) = session.before {
            history.record(ImageEdit::Delete(vec![before]));
        }
        return;
    }
    match session.before {
        None => history.record(ImageEdit::Insert(vec![after])),
        Some(before) if before.geometry != after.geometry || before.text() != after.text() => {
            history.record(ImageEdit::Replace(vec![(before, after)]));
        }
        Some(_) => {}
    }
}

/// Gives the block `id` new text and, with `size`, the size it measures at its font size, keeping
/// its top left corner in place.
fn update_block(board: &mut BoardImages, id: Uuid, text: Option<&str>, size: Option<Vec2>) {
    let Some(item) = board.get(id) else {
        return;
    };
    let Some(block) = item.text() else {
        return;
    };
    let font_size = block.font_size_at(item.geometry);
    let text = text.filter(|&text| text != &*block.text);
    let size =
        size.filter(|size| (*size - item.geometry.size).abs().max_element() > font_size * 1e-3);
    if text.is_none() && size.is_none() {
        return;
    }
    let mut updated = item.clone();
    if let Some(size) = size {
        let rect = item.geometry.rect();
        let top_left = Vec2::new(rect.min.x, rect.max.y);
        updated.geometry = ImageGeometry {
            translation: (top_left + size * Vec2::new(0.5, -0.5))
                .extend(item.geometry.translation.z),
            size,
        };
    }
    updated.content = ImageContent::Text(Arc::new(TextBlock {
        text: text.map_or_else(|| Arc::clone(&block.text), Arc::from),
        color: block.color,
        font_size,
        size: updated.geometry.size,
    }));
    board.insert(updated);
}

/// Colours the block being typed into, which typing records, or else the selected blocks.
fn recolor(
    color: [u8; 4],
    tool: &mut TextTool,
    board: &mut BoardImages,
    history: &mut ImageHistory,
    selection: &ImageSelection,
) {
    tool.color = color;
    let ids = match &tool.session {
        Some(session) => vec![session.id],
        None => selection.images().to_vec(),
    };
    let changes: Vec<_> = ids
        .into_iter()
        .filter_map(|id| {
            let before = board.get(id)?.clone();
            let block = before.text()?;
            if block.color == color {
                return None;
            }
            let mut after = before.clone();
            after.content = ImageContent::Text(Arc::new(TextBlock {
                color,
                ..(**block).clone()
            }));
            Some((before, after))
        })
        .collect();
    for (_, after) in &changes {
        board.insert(after.clone());
    }
    if tool.session.is_none() && !changes.is_empty() {
        history.record(ImageEdit::Replace(changes));
    }
}

/// The colour the blocks of `ids` share, `Some(None)` if they differ, or `None` unless every one
/// of them, and at least one, is a text block.
fn shared_color(board: &BoardImages, ids: &[Uuid]) -> Option<Option<[u8; 4]>> {
    let mut shared: Option<Option<[u8; 4]>> = None;
    for &id in ids {
        let color = board.get(id)?.text()?.color;
        shared = Some(match shared {
            None => Some(color),
            Some(previous) => previous.filter(|&previous| previous == color),
        });
    }
    shared
}

/// The size text is rasterized at for `points` screen points, rounded up to steps that grow with
/// the size, so that zooming reuses glyphs.
pub(super) fn raster_points(points: f32) -> f32 {
    let points = points.clamp(1.0, MAX_RASTER_POINTS);
    let step = (points / 16.0).log2().floor().exp2().max(1.0);
    ((points / step).ceil() * step).min(MAX_RASTER_POINTS)
}

fn srgba([red, green, blue, alpha]: [u8; 4]) -> Color {
    Color::srgba_u8(red, green, blue, alpha)
}

/// Decides what the colour panel colours, places the field over the block being typed into and
/// makes the block follow the size of the typed text.
fn sync_editor(
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    mut tool: ResMut<TextTool>,
    mut board: ResMut<BoardImages>,
    selection: Res<ImageSelection>,
    brush: Option<Res<Brush>>,
    mut editors: Query<
        (
            &mut Node,
            &mut UiTransform,
            &mut TextFont,
            &mut TextColor,
            &mut TextCursorStyle,
            &mut Visibility,
            &mut EditableText,
            &TextLayoutInfo,
            &ComputedNode,
        ),
        With<TextEditor>,
    >,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    let tool = &mut *tool;
    let palette = if brush.is_some_and(|brush| brush.is_active()) {
        None
    } else if let Some(session) = &tool.session {
        shared_color(&board, &[session.id])
    } else {
        shared_color(&board, selection.images())
    };
    if tool.palette != palette {
        tool.palette = palette;
    }

    let Some(session) = &mut tool.session else {
        return;
    };
    let (camera_transform, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let Ok((
        mut node,
        mut transform,
        mut font,
        mut text_color,
        mut cursor,
        mut visibility,
        mut editable,
        layout,
        computed,
    )) = editors.get_mut(session.editor)
    else {
        return;
    };
    let Some(item) = board.get(session.id) else {
        return;
    };
    let Some(block) = item.text() else {
        return;
    };
    // Keep the caret blinking and the block following the text, which is laid out after Update.
    redraw.write(RequestRedraw);

    let scale = projection.scale;
    let font_size = block.font_size_at(item.geometry);
    // The layout is in physical pixels at the field's current font size. A resize in progress
    // sets the size itself.
    let size = match font.font_size {
        FontSize::Px(field_points)
            if layout.size.y > 0.0 && layout.scale_factor > 0.0 && !selection.is_dragging() =>
        {
            let measured = layout.size / layout.scale_factor / field_points * font_size;
            Some(Vec2::new(
                measured.x.max(font_size * MIN_WIDTH_EMS),
                measured.y.max(font_size * LINE_HEIGHT),
            ))
        }
        _ => None,
    };
    update_block(
        &mut board,
        session.id,
        Some(&editable.value().to_string()),
        size,
    );
    let Some(item) = board.get(session.id) else {
        return;
    };
    let Some(block) = item.text() else {
        return;
    };
    let geometry = item.geometry;
    let top_left = Vec2::new(geometry.rect().min.x, geometry.rect().max.y);

    // The field lays out text at a rounded size and is scaled to the block's, around its centre.
    let raster = raster_points(font_size / scale);
    let magnification = font_size / scale / raster;
    // Room past the text so that the field does not scroll while its size catches up.
    let field = geometry.size / font_size * raster + Vec2::new(raster * 2.0, raster * 0.5);
    let corner = (top_left - camera_transform.translation.truncate()) / scale * SCREEN_TO_WORLD
        + window.size() * 0.5;
    let offset = corner + field * (magnification - 1.0) * 0.5;
    let placed = [
        Val::Px(offset.x),
        Val::Px(offset.y),
        Val::Px(field.x),
        Val::Px(field.y),
    ];
    if [node.left, node.top, node.width, node.height] != placed {
        [node.left, node.top, node.width, node.height] = placed;
    }
    let ui_scale = Vec2::splat(magnification);
    if transform.scale != ui_scale {
        transform.scale = ui_scale;
    }
    if font.font_size != FontSize::Px(raster) {
        font.font_size = FontSize::Px(raster);
    }
    let color = srgba(block.color);
    if text_color.0 != color {
        text_color.0 = color;
    }
    if cursor.color != color {
        cursor.color = color;
    }
    visibility.set_if_neq(Visibility::Inherited);

    // A double click puts the caret under the pointer once the field has a layout.
    if computed.size() != Vec2::ZERO
        && let Some(point) = session.caret.take()
    {
        let local =
            (point - top_left) * SCREEN_TO_WORLD / font_size * raster * window.scale_factor();
        editable.queue_edit(TextEdit::MoveToPoint(local));
    }
}

/// Gives blocks that came into view their text and keeps every block on screen placed at its
/// item's geometry, with glyphs rasterized near their size on screen.
fn sync_texts(
    mut commands: Commands,
    board: Res<BoardImages>,
    tool: Res<TextTool>,
    camera: Single<&Projection, With<CanvasCamera>>,
    mut items: Query<(
        Entity,
        &TextItem,
        &mut Transform,
        &mut Visibility,
        Option<(&mut Text2d, &mut TextFont, &mut TextColor)>,
    )>,
) {
    let Projection::Orthographic(projection) = *camera else {
        return;
    };
    let editing = tool.session.as_ref().map(|session| session.id);
    for (entity, item, mut transform, mut visibility, text) in &mut items {
        let Some(snapshot) = board.get(item.id) else {
            continue;
        };
        let Some(block) = snapshot.text() else {
            continue;
        };
        let geometry = snapshot.geometry;
        let font_size = block.font_size_at(geometry);
        let raster = raster_points(font_size / projection.scale);
        let rect = geometry.rect();
        transform.set_if_neq(
            Transform::from_xyz(rect.min.x, rect.max.y, geometry.translation.z)
                .with_scale(Vec3::new(font_size / raster, font_size / raster, 1.0)),
        );
        // The field draws the block being typed into.
        visibility.set_if_neq(if editing == Some(item.id) {
            Visibility::Hidden
        } else {
            Visibility::Inherited
        });
        let color = srgba(block.color);
        match text {
            Some((mut text, mut font, mut text_color)) => {
                if *text.0 != *block.text {
                    text.0 = block.text.to_string();
                }
                if font.font_size != FontSize::Px(raster) {
                    font.font_size = FontSize::Px(raster);
                }
                if text_color.0 != color {
                    text_color.0 = color;
                }
            }
            None => {
                commands.entity(entity).insert((
                    Text2d::new(block.text.to_string()),
                    TextFont::from_font_size(raster),
                    TextColor(color),
                    LineHeight::RelativeToFont(LINE_HEIGHT),
                    TextLayout::new(Justify::Left, LineBreak::NoWrap),
                    Anchor::TOP_LEFT,
                    Pickable::IGNORE,
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bevy::{
        input::{
            keyboard::{Key, KeyboardInput, NativeKey},
            mouse::MouseButtonInput,
        },
        window::CursorMoved,
    };

    use super::*;
    use crate::canvas::{
        drawing::DrawingPlugin, history::HistoryStep, image_editing::ImageEditingPlugin,
        rectangle_outline::RectangleOutlinePlugin,
    };

    fn test_app() -> (App, Entity) {
        let mut app = App::new();
        app.init_resource::<BoardImages>()
            .init_resource::<ImageLayers>()
            .init_resource::<InputFocus>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<WindowEvent>()
            .add_message::<RequestRedraw>()
            .add_plugins((
                RectangleOutlinePlugin,
                ImageEditingPlugin,
                DrawingPlugin,
                TextPlugin,
            ))
            .add_systems(Update, navigate_canvas);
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
            Projection::Orthographic(OrthographicProjection::default_2d()),
        ));
        app.update();
        (app, window)
    }

    fn send(app: &mut App, event: WindowEvent) {
        app.world_mut().write_message(event);
    }

    fn press_key(app: &mut App, window: Entity, key_code: KeyCode) {
        send(
            app,
            WindowEvent::KeyboardInput(KeyboardInput {
                key_code,
                logical_key: Key::Unidentified(NativeKey::Unidentified),
                state: ButtonState::Pressed,
                text: None,
                repeat: false,
                window,
            }),
        );
    }

    fn click_at(app: &mut App, window: Entity, position: Vec2) {
        send(
            app,
            WindowEvent::CursorMoved(CursorMoved {
                window,
                position,
                delta: None,
            }),
        );
        for state in [ButtonState::Pressed, ButtonState::Released] {
            send(
                app,
                WindowEvent::MouseButtonInput(MouseButtonInput {
                    window,
                    button: MouseButton::Left,
                    state,
                }),
            );
            app.update();
        }
    }

    fn editor(app: &App) -> Option<Entity> {
        app.world()
            .resource::<InputFocus>()
            .get()
            .filter(|&entity| app.world().get::<TextEditor>(entity).is_some())
    }

    /// Stands in for typing and the layout that follows it.
    fn type_text(app: &mut App, text: &str, layout_size: Vec2) {
        let editor = editor(app).expect("a block is being typed into");
        let mut world = app.world_mut().entity_mut(editor);
        world
            .get_mut::<EditableText>()
            .unwrap()
            .editor_mut()
            .set_text(text);
        let mut layout = world.get_mut::<TextLayoutInfo>().unwrap();
        layout.scale_factor = 2.0;
        layout.size = layout_size * 2.0;
        app.update();
    }

    fn texts(app: &App) -> Vec<(String, ImageGeometry)> {
        app.world()
            .resource::<BoardImages>()
            .iter()
            .filter_map(|item| Some((item.text()?.text.to_string(), item.geometry)))
            .collect()
    }

    fn history_step(app: &mut App, step: HistoryStep) {
        app.world_mut()
            .resource_scope(|world, mut history: Mut<ImageHistory>| {
                history.step(&mut world.resource_mut::<BoardImages>(), step);
            });
    }

    fn top_left(geometry: ImageGeometry) -> Vec2 {
        let rect = geometry.rect();
        Vec2::new(rect.min.x, rect.max.y)
    }

    #[test]
    fn t_adds_a_block_that_follows_the_typed_text_and_is_undone_whole() {
        let (mut app, window) = test_app();
        send(
            &mut app,
            WindowEvent::CursorMoved(CursorMoved {
                window,
                position: Vec2::new(200.0, 150.0),
                delta: None,
            }),
        );
        press_key(&mut app, window, KeyCode::KeyT);
        app.update();
        let Ok([(text, geometry)]) = <[_; 1]>::try_from(texts(&app)) else {
            panic!("expected one block");
        };
        assert_eq!(text, "");
        // Pointer (200, 150) is (-200, 150) on the board; the screen's Y axis points down.
        assert_eq!(top_left(geometry), Vec2::new(-200.0, 150.0));
        assert!(editor(&app).is_some());

        let raster = raster_points(DEFAULT_FONT_POINTS);
        let two_lines = Vec2::new(6.0, 2.0 * LINE_HEIGHT) * raster;
        type_text(&mut app, "Привет\nмир", two_lines);
        let Ok([(text, geometry)]) = <[_; 1]>::try_from(texts(&app)) else {
            panic!("expected one block");
        };
        assert_eq!(text, "Привет\nмир");
        assert!(geometry.size.abs_diff_eq(Vec2::new(64.0, 25.6), 1e-3));
        assert!(top_left(geometry).abs_diff_eq(Vec2::new(-200.0, 150.0), 1e-3));

        // Keys go to the block, not to the board.
        press_key(&mut app, window, KeyCode::KeyT);
        app.update();
        assert_eq!(texts(&app).len(), 1);

        app.world_mut().resource_mut::<InputFocus>().clear();
        app.update();
        assert!(editor(&app).is_none());
        let typed = texts(&app);
        history_step(&mut app, HistoryStep::Undo);
        assert!(texts(&app).is_empty());
        history_step(&mut app, HistoryStep::Redo);
        assert_eq!(texts(&app), typed);

        // A block left empty goes away without a trace in the history.
        press_key(&mut app, window, KeyCode::KeyT);
        app.update();
        assert_eq!(texts(&app).len(), 2);
        app.world_mut().resource_mut::<InputFocus>().clear();
        app.update();
        assert_eq!(texts(&app), typed);

        // A double click types into a block again; emptying it deletes it, undoably.
        let inside = Vec2::new(250.0, 170.0);
        click_at(&mut app, window, inside);
        click_at(&mut app, window, inside);
        assert!(editor(&app).is_some());
        type_text(&mut app, "", Vec2::new(0.0, LINE_HEIGHT * raster));
        app.world_mut().resource_mut::<InputFocus>().clear();
        app.update();
        assert!(texts(&app).is_empty());
        history_step(&mut app, HistoryStep::Undo);
        assert_eq!(texts(&app), typed);
    }

    #[test]
    fn rasterizes_in_steps_that_grow_with_the_size() {
        assert_eq!(raster_points(0.2), 1.0);
        assert_eq!(raster_points(12.3), 13.0);
        assert_eq!(raster_points(33.0), 34.0);
        assert_eq!(raster_points(70.0), 72.0);
        assert_eq!(raster_points(10_000.0), MAX_RASTER_POINTS);
    }

    #[test]
    fn font_size_follows_the_block_size() {
        let block = TextBlock {
            text: Arc::from("Привет"),
            color: DEFAULT_COLOR,
            font_size: 20.0,
            size: Vec2::new(100.0, 24.0),
        };
        let geometry = ImageGeometry {
            translation: Vec3::ZERO,
            size: Vec2::new(200.0, 48.0),
        };
        assert_eq!(block.font_size_at(geometry), 40.0);
    }

    #[test]
    fn the_panel_colours_only_selections_of_text() {
        let mut board = BoardImages::default();
        let mut layers = ImageLayers::default();
        let coral = PALETTE[1];
        let first = add_block(Vec2::ZERO, 10.0, coral, &mut board, &mut layers).id;
        let second = add_block(Vec2::X * 50.0, 10.0, coral, &mut board, &mut layers).id;
        assert_eq!(shared_color(&board, &[]), None);
        assert_eq!(shared_color(&board, &[first, second]), Some(Some(coral)));
        assert_eq!(shared_color(&board, &[first, Uuid::new_v4()]), None);

        let mut tool = TextTool::default();
        let mut history = ImageHistory::default();
        let mut selection = ImageSelection::default();
        selection.select_only(first);
        recolor(PALETTE[4], &mut tool, &mut board, &mut history, &selection);
        assert_eq!(
            shared_color(&board, &[first, second]),
            Some(None),
            "only the selected block changes"
        );
        history.step(&mut board, super::super::history::HistoryStep::Undo);
        assert_eq!(shared_color(&board, &[first, second]), Some(Some(coral)));
        assert_eq!(tool.color, PALETTE[4]);
    }
}
