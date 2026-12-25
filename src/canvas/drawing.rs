//! The brush: B switches to the brush and V (or T, which adds a text block) back to the pointer,
//! the brush draws strokes onto the board, Alt (Option) with the scroll wheel changes its size and
//! a panel at the bottom of the window picks its colour.
//!
//! The same colour panel colours text blocks while one is edited or selected.

mod palette;
mod stroke;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use bevy::{
    input::{ButtonState, mouse::MouseScrollUnit},
    input_focus::InputFocus,
    picking::hover::Hovered,
    prelude::*,
    window::{CursorIcon, CursorOptions, PrimaryWindow, SystemCursorIcon, WindowEvent},
};
use uuid::Uuid;

use palette::DEFAULT_COLOR;
pub(super) use palette::{PALETTE, panel_rect, swatch_at};
pub(super) use stroke::Stroke;

use super::{
    CanvasCamera, SHORTCUT_MODIFIERS,
    board_images::{
        BoardImages, ImageContent, ImageGeometry, ImageLayers, ImageSnapshot, SyncVisibleImages,
    },
    history::{ImageEdit, ImageHistory},
    images::IMAGE_CACHE_KEEP_ALIVE,
    navigate_canvas, screen_offset, setup_canvas,
    text::UpdateTextTool,
};

/// Brush sizes are line thicknesses in screen points: a stroke is as thick on screen as the
/// brush circle was while drawing it, whatever the zoom.
const DEFAULT_SIZE: f32 = 6.0;
const MIN_SIZE: f32 = 1.0;
const MAX_SIZE: f32 = 400.0;
/// Each scroll line changes the size by this factor; pixel scrolling changes it smoothly.
const SIZE_STEP_PER_LINE: f32 = 1.15;
const SIZE_STEP_PER_POINT: f32 = 0.01;
/// The pointer has to move this far, in screen points, to add a point to the stroke.
const MIN_POINT_SPACING: f32 = 0.5;
/// How close, in screen points, a click has to come to a stroke's ink to select it.
pub(super) const HIT_SLOP: f32 = 4.0;
/// The stroke being drawn shows above every item and below the selection overlays.
const LIVE_STROKE_DEPTH: f32 = 160.0;
const CURSOR_BORDER: f32 = 1.5;
const CURSOR_OUTLINE: f32 = 1.0;
const CURSOR_OUTLINE_COLOR: Color = Color::srgba(0.0, 0.0, 0.0, 0.6);
const ALT_KEYS: [KeyCode; 2] = [KeyCode::AltLeft, KeyCode::AltRight];
const SHIFT_KEYS: [KeyCode; 2] = [KeyCode::ShiftLeft, KeyCode::ShiftRight];
const CONTROL_KEYS: [KeyCode; 2] = [KeyCode::ControlLeft, KeyCode::ControlRight];

pub(super) struct DrawingPlugin;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct UseBrush;

impl Plugin for DrawingPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<Brush>()
            .init_resource::<StrokeAssets>()
            .add_systems(Startup, spawn_brush_views.after(setup_canvas))
            .add_systems(
                Update,
                (
                    use_brush.in_set(UseBrush).before(navigate_canvas),
                    (show_brush, palette::show_palette.after(UpdateTextTool))
                        .after(navigate_canvas),
                    sync_strokes.after(SyncVisibleImages),
                ),
            );
    }
}

#[derive(Resource)]
pub(super) struct Brush {
    active: bool,
    /// Line thickness in screen points.
    size: f32,
    color: [u8; 4],
    stroke: Option<LiveStroke>,
    pointer: Option<Vec2>,
    modifiers: ButtonInput<KeyCode>,
    /// Bumped whenever the stroke being drawn changes.
    revision: u64,
}

impl Default for Brush {
    fn default() -> Self {
        Self {
            active: false,
            size: DEFAULT_SIZE,
            color: DEFAULT_COLOR,
            stroke: None,
            pointer: None,
            modifiers: default(),
            revision: 0,
        }
    }
}

impl Brush {
    pub(super) fn is_active(&self) -> bool {
        self.active
    }

    /// Alt (Option) with the scroll wheel sizes the brush instead of moving the board.
    pub(super) fn takes_wheel(&self) -> bool {
        self.active && self.modifiers.any_pressed(ALT_KEYS)
    }

    fn resize(&mut self, factor: f32) {
        if factor.is_finite() && factor > 0.0 {
            self.size = (self.size * factor).clamp(MIN_SIZE, MAX_SIZE);
        }
    }

    fn finish_stroke(
        &mut self,
        board: &mut BoardImages,
        layers: &mut ImageLayers,
        history: &mut ImageHistory,
    ) {
        let Some(live) = self.stroke.take() else {
            return;
        };
        self.revision += 1;
        let Some((stroke, center)) =
            Stroke::from_path(&live.path, live.width, live.color, live.scale)
        else {
            return;
        };
        let item = ImageSnapshot {
            id: Uuid::new_v4(),
            geometry: ImageGeometry {
                translation: center.extend(layers.next()),
                size: stroke.size(),
            },
            content: ImageContent::Drawing(Arc::new(stroke)),
            playback: default(),
            orbit: default(),
            code_hidden: false,
        };
        board.insert(item.clone());
        history.record(ImageEdit::Insert(vec![item]));
    }
}

struct LiveStroke {
    /// Pointer positions on the board.
    path: Vec<Vec2>,
    /// Line thickness in board units.
    width: f32,
    /// Board units per screen point when the stroke began.
    scale: f32,
    color: [u8; 4],
}

impl LiveStroke {
    fn extend(&mut self, point: Vec2) -> bool {
        let far_enough = self.path.last().is_none_or(|last| {
            last.distance_squared(point) >= (MIN_POINT_SPACING * self.scale).powi(2)
        });
        if far_enough {
            self.path.push(point);
        }
        far_enough
    }
}

/// Shared meshes and materials of the strokes on screen.
#[derive(Resource, Default)]
struct StrokeAssets {
    materials: HashMap<[u8; 4], Handle<ColorMaterial>>,
    /// Tessellated strokes by the address of their shared data, which the entry keeps alive.
    meshes: HashMap<usize, CachedMesh>,
}

struct CachedMesh {
    _stroke: Arc<Stroke>,
    handle: Handle<Mesh>,
    expires_at: Option<Instant>,
}

impl StrokeAssets {
    fn material(
        &mut self,
        color: [u8; 4],
        materials: &mut Assets<ColorMaterial>,
    ) -> Handle<ColorMaterial> {
        self.materials
            .entry(color)
            .or_insert_with(|| materials.add(srgba(color)))
            .clone()
    }

    fn mesh(&mut self, stroke: &Arc<Stroke>, meshes: &mut Assets<Mesh>) -> Handle<Mesh> {
        self.meshes
            .entry(Arc::as_ptr(stroke) as usize)
            .or_insert_with(|| CachedMesh {
                _stroke: Arc::clone(stroke),
                handle: meshes.add(stroke.mesh()),
                expires_at: None,
            })
            .handle
            .clone()
    }
}

/// A stroke on screen; [`SyncVisibleImages`] spawns and despawns it with its item.
#[derive(Component)]
#[require(Transform, Visibility)]
pub(super) struct StrokeItem {
    pub id: Uuid,
}

#[derive(Component)]
struct LiveStrokeView;

#[derive(Component)]
struct BrushCursor;

fn spawn_brush_views(
    mut commands: Commands,
    camera: Single<Entity, With<CanvasCamera>>,
    mut assets: ResMut<StrokeAssets>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
) {
    commands.spawn((
        LiveStrokeView,
        Mesh2d(meshes.add(Mesh::from(Circle::new(1.0)))),
        MeshMaterial2d(assets.material(DEFAULT_COLOR, &mut materials)),
        Transform::default(),
        Visibility::Hidden,
        Pickable::IGNORE,
    ));
    commands.spawn((
        BrushCursor,
        Node {
            position_type: PositionType::Absolute,
            border: UiRect::all(Val::Px(CURSOR_BORDER)),
            border_radius: BorderRadius::MAX,
            ..default()
        },
        BorderColor::all(Color::NONE),
        Outline::new(Val::Px(CURSOR_OUTLINE), Val::ZERO, CURSOR_OUTLINE_COLOR),
        GlobalZIndex(i32::MAX),
        UiTargetCamera(*camera),
        Visibility::Hidden,
        Pickable::IGNORE,
    ));
    palette::spawn_palette(&mut commands, *camera);
}

fn use_brush(
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    mut events: MessageReader<WindowEvent>,
    mut brush: ResMut<Brush>,
    mut board: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut history: ResMut<ImageHistory>,
    focus: Option<Res<InputFocus>>,
    editors: Query<(), super::navigation::Editors>,
    menu: Option<Res<super::settings_menu::SettingsMenu>>,
    search: Option<Res<super::voice_search::VoiceSearch>>,
) {
    let (window_entity, window) = *window;
    if menu.is_some_and(|menu| menu.blocks_board_input()) {
        events.clear();
        brush.pointer = window.cursor_position();
        brush.modifiers.reset_all();
        brush.finish_stroke(&mut board, &mut layers, &mut history);
        return;
    }
    let (camera_transform, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let scale = projection.scale;
    let viewport = Rect::from_corners(Vec2::ZERO, window.size());
    let over_search = |position| {
        search
            .as_ref()
            .is_some_and(|panel| panel.covers(position, window.width()))
    };
    let center = camera_transform.translation.truncate();
    let to_world = |position| center + screen_offset(position, viewport.size()) * scale;
    let typing = focus
        .and_then(|focus| focus.get())
        .is_some_and(|entity| editors.contains(entity));
    let brush = &mut *brush;

    for event in events.read() {
        match event {
            WindowEvent::CursorMoved(event) if event.window == window_entity => {
                brush.pointer = Some(event.position);
                if let Some(stroke) = &mut brush.stroke
                    && stroke.extend(to_world(event.position))
                {
                    brush.revision += 1;
                }
            }
            WindowEvent::CursorLeft(event) if event.window == window_entity => {
                brush.pointer = None;
            }
            WindowEvent::WindowFocused(event)
                if event.window == window_entity && !event.focused =>
            {
                brush.modifiers.reset_all();
                brush.finish_stroke(&mut board, &mut layers, &mut history);
            }
            WindowEvent::MouseWheel(scroll)
                if scroll.window == window_entity
                    && brush.takes_wheel()
                    && !brush
                        .pointer
                        .or(window.cursor_position())
                        .is_some_and(over_search) =>
            {
                // Some systems turn a vertical wheel into a horizontal one while a modifier is held.
                let delta = if scroll.y != 0.0 { scroll.y } else { scroll.x };
                brush.resize(match scroll.unit {
                    MouseScrollUnit::Line => SIZE_STEP_PER_LINE.powf(delta),
                    MouseScrollUnit::Pixel => {
                        (delta / window.scale_factor() * SIZE_STEP_PER_POINT).exp()
                    }
                });
            }
            WindowEvent::MouseButtonInput(event)
                if event.window == window_entity && event.button == MouseButton::Left =>
            {
                match event.state {
                    ButtonState::Pressed => {
                        if brush.active
                            && window.focused
                            && let Some(position) = brush
                                .pointer
                                .or(window.cursor_position())
                                .filter(|p| viewport.contains(*p) && !over_search(*p))
                        {
                            brush.finish_stroke(&mut board, &mut layers, &mut history);
                            // Presses on the colour panel pick a colour instead of drawing.
                            if panel_rect(viewport.size()).contains(position) {
                                if let Some(index) = swatch_at(viewport.size(), position) {
                                    brush.color = PALETTE[index];
                                }
                                continue;
                            }
                            brush.stroke = Some(LiveStroke {
                                path: vec![to_world(position)],
                                width: brush.size * scale,
                                scale,
                                color: brush.color,
                            });
                            brush.revision += 1;
                        }
                    }
                    ButtonState::Released => {
                        if let Some(position) = brush.pointer
                            && let Some(stroke) = &mut brush.stroke
                        {
                            stroke.extend(to_world(position));
                        }
                        brush.finish_stroke(&mut board, &mut layers, &mut history);
                    }
                }
            }
            WindowEvent::KeyboardInput(event) if event.window == window_entity => {
                let key = event.key_code;
                if ALT_KEYS.contains(&key)
                    || SHIFT_KEYS.contains(&key)
                    || CONTROL_KEYS.contains(&key)
                    || SHORTCUT_MODIFIERS.contains(&key)
                {
                    match event.state {
                        ButtonState::Pressed => brush.modifiers.press(key),
                        ButtonState::Released => brush.modifiers.release(key),
                    }
                    continue;
                }
                if event.state != ButtonState::Pressed
                    || event.repeat
                    || typing
                    || !window.focused
                    || brush.modifiers.get_pressed().next().is_some()
                {
                    continue;
                }
                let active = match key {
                    KeyCode::KeyB => true,
                    KeyCode::KeyV | KeyCode::KeyT => false,
                    _ => continue,
                };
                if active != brush.active {
                    brush.finish_stroke(&mut board, &mut layers, &mut history);
                    brush.active = active;
                }
            }
            _ => {}
        }
    }

    if !window.focused {
        brush.modifiers.reset_all();
    }
}

fn show_brush(
    mut commands: Commands,
    mut window: Single<
        (Entity, &Window, &mut CursorOptions, Option<&CursorIcon>),
        With<PrimaryWindow>,
    >,
    camera: Single<&Projection, With<CanvasCamera>>,
    brush: Res<Brush>,
    mut cursor: Single<
        (&mut Node, &mut BorderColor, &mut Visibility),
        (With<BrushCursor>, Without<LiveStrokeView>),
    >,
    mut live: Single<
        (
            &mut Transform,
            &mut Visibility,
            &Mesh2d,
            &mut MeshMaterial2d<ColorMaterial>,
        ),
        With<LiveStrokeView>,
    >,
    mut assets: ResMut<StrokeAssets>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
    mut drawn: Local<Option<u64>>,
    search_field: Query<&Hovered, With<super::voice_search::SearchField>>,
    menu: Option<Res<super::settings_menu::SettingsMenu>>,
    search: Option<Res<super::voice_search::VoiceSearch>>,
) {
    let (window_entity, window, cursor_options, cursor_icon) = &mut *window;
    let Projection::Orthographic(projection) = *camera else {
        return;
    };
    let menu_open = menu.is_some_and(|menu| menu.blocks_board_input());
    let over_search = brush.stroke.is_none()
        && brush.pointer.is_some_and(|position| {
            search.is_some_and(|panel| panel.covers(position, window.width()))
        });
    let pointer = brush.pointer.filter(|&position| {
        !menu_open
            && !over_search
            && brush.active
            && window.focused
            && Rect::from_corners(Vec2::ZERO, window.size()).contains(position)
    });
    // Over the colour panel the pointer clicks swatches, unless a stroke passes over it.
    let on_panel = pointer
        .filter(|&position| brush.stroke.is_none() && panel_rect(window.size()).contains(position));
    // The circle replaces the pointer while the brush is on.
    let show_pointer = menu_open || over_search || !brush.active || on_panel.is_some();
    if cursor_options.visible != show_pointer {
        cursor_options.visible = show_pointer;
    }
    if over_search && !menu_open {
        let icon = if search_field.iter().any(|hovered| hovered.get()) {
            SystemCursorIcon::Text
        } else {
            SystemCursorIcon::Default
        };
        if cursor_icon.and_then(|icon| icon.as_system()) != Some(&icon) {
            commands
                .entity(*window_entity)
                .insert(CursorIcon::from(icon));
        }
    }
    if let Some(position) = on_panel {
        let icon = if swatch_at(window.size(), position).is_some() {
            SystemCursorIcon::Pointer
        } else {
            SystemCursorIcon::Default
        };
        if cursor_icon.and_then(|icon| icon.as_system()) != Some(&icon) {
            commands
                .entity(*window_entity)
                .insert(CursorIcon::from(icon));
        }
    }

    let (node, border, visibility) = &mut *cursor;
    let position = pointer.filter(|_| on_panel.is_none());
    if let Some(position) = position {
        // A stroke being drawn keeps the thickness it began with while the board zooms.
        let size = brush
            .stroke
            .as_ref()
            .map_or(brush.size, |stroke| stroke.width / projection.scale);
        let corner = position - size * 0.5;
        let layout = [
            Val::Px(corner.x),
            Val::Px(corner.y),
            Val::Px(size),
            Val::Px(CURSOR_BORDER.min(size * 0.5)),
        ];
        if [node.left, node.top, node.width, node.border.left] != layout {
            let [left, top, size, border] = layout;
            node.left = left;
            node.top = top;
            node.width = size;
            node.height = size;
            node.border = UiRect::all(border);
        }
        let color = srgba(brush.color);
        if border.top != color {
            **border = BorderColor::all(color);
        }
        visibility.set_if_neq(Visibility::Inherited);
    } else {
        visibility.set_if_neq(Visibility::Hidden);
    }

    if *drawn == Some(brush.revision) {
        return;
    }
    *drawn = Some(brush.revision);
    let (transform, visibility, mesh, material) = &mut *live;
    let Some(stroke) = &brush.stroke else {
        visibility.set_if_neq(Visibility::Hidden);
        return;
    };
    // Mesh data leaves the main world once it is on the GPU, so each update replaces it.
    let _ = meshes.insert(
        mesh.id(),
        stroke::live_mesh(&stroke.path, stroke.width, stroke.scale),
    );
    let handle = assets.material(stroke.color, &mut materials);
    if material.0 != handle {
        material.0 = handle;
    }
    transform.set_if_neq(Transform::from_translation(
        stroke.path[0].extend(LIVE_STROKE_DEPTH),
    ));
    visibility.set_if_neq(Visibility::Inherited);
}

fn srgba([red, green, blue, alpha]: [u8; 4]) -> Color {
    Color::srgba_u8(red, green, blue, alpha)
}

/// Gives strokes that came into view their mesh and keeps every stroke on screen placed at its
/// item's geometry. A mesh outlives its stroke's view for a moment, so panning back and forth
/// does not tessellate it again.
fn sync_strokes(
    mut commands: Commands,
    board: Res<BoardImages>,
    mut assets: ResMut<StrokeAssets>,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<ColorMaterial>>,
    mut items: Query<(Entity, &StrokeItem, &mut Transform, Has<Mesh2d>)>,
    mut removed: RemovedComponents<StrokeItem>,
    mut revision: Local<Option<u64>>,
) {
    let board_changed = *revision != Some(board.revision());
    let any_removed = removed.read().count() > 0;
    let any_new = items.iter().any(|(.., has_mesh)| !has_mesh);
    if !board_changed && !any_removed && !any_new {
        return;
    }
    *revision = Some(board.revision());

    let now = Instant::now();
    let mut used = HashSet::new();
    for (entity, item, mut transform, has_mesh) in &mut items {
        let Some(snapshot) = board.get(item.id) else {
            continue;
        };
        let ImageContent::Drawing(stroke) = &snapshot.content else {
            continue;
        };
        let geometry = snapshot.geometry;
        let placed = Transform::from_translation(geometry.translation)
            .with_scale((geometry.size / stroke.size()).extend(1.0));
        transform.set_if_neq(placed);
        let mesh = assets.mesh(stroke, &mut meshes);
        if !has_mesh {
            let material = assets.material(stroke.color(), &mut materials);
            commands.entity(entity).insert((
                Mesh2d(mesh),
                MeshMaterial2d(material),
                Pickable::IGNORE,
            ));
        }
        used.insert(Arc::as_ptr(stroke) as usize);
    }
    for (key, entry) in &mut assets.meshes {
        entry.expires_at = if used.contains(key) {
            None
        } else {
            Some(entry.expires_at.unwrap_or(now + IMAGE_CACHE_KEEP_ALIVE))
        };
    }
    assets
        .meshes
        .retain(|_, entry| entry.expires_at.is_none_or(|deadline| deadline > now));
}

#[cfg(test)]
mod tests {
    use bevy::{
        input::{
            keyboard::{Key, KeyboardInput},
            mouse::{MouseButtonInput, MouseWheel},
            touch::TouchPhase,
        },
        window::CursorMoved,
    };

    use super::*;
    use crate::canvas::{
        history::HistoryStep,
        image_editing::{ImageEditingPlugin, ImageSelection, tests::queue_history_key},
        rectangle_outline::RectangleOutlinePlugin,
    };

    fn test_app() -> (App, Entity, Entity) {
        let mut app = App::new();
        app.init_resource::<BoardImages>()
            .init_resource::<ImageLayers>()
            .init_resource::<Assets<Mesh>>()
            .init_resource::<Assets<ColorMaterial>>()
            .add_message::<WindowEvent>()
            .add_plugins((RectangleOutlinePlugin, ImageEditingPlugin, DrawingPlugin))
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
        let camera = app
            .world_mut()
            .spawn((
                CanvasCamera,
                Transform::IDENTITY,
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        app.update();
        (app, window, camera)
    }

    fn send(app: &mut App, event: WindowEvent) {
        app.world_mut().write_message(event);
    }

    fn key(app: &mut App, window: Entity, key_code: KeyCode, state: ButtonState) {
        send(
            app,
            WindowEvent::KeyboardInput(KeyboardInput {
                key_code,
                logical_key: Key::Unidentified(bevy::input::keyboard::NativeKey::Unidentified),
                state,
                text: None,
                repeat: false,
                window,
            }),
        );
    }

    fn point_at(app: &mut App, window: Entity, x: f32, y: f32) {
        send(
            app,
            WindowEvent::CursorMoved(CursorMoved {
                window,
                position: Vec2::new(x, y),
                delta: None,
            }),
        );
    }

    fn button(app: &mut App, window: Entity, state: ButtonState) {
        send(
            app,
            WindowEvent::MouseButtonInput(MouseButtonInput {
                window,
                button: MouseButton::Left,
                state,
            }),
        );
    }

    fn pointer_visible(app: &App, window: Entity) -> bool {
        app.world().get::<CursorOptions>(window).unwrap().visible
    }

    #[test]
    fn space_drag_with_brush_follows_the_platform_binding() {
        let (mut app, window, camera) = test_app();
        key(&mut app, window, KeyCode::KeyB, ButtonState::Pressed);
        point_at(&mut app, window, 400.0, 300.0);
        key(&mut app, window, KeyCode::Space, ButtonState::Pressed);
        button(&mut app, window, ButtonState::Pressed);
        app.update();
        point_at(&mut app, window, 430.0, 320.0);
        button(&mut app, window, ButtonState::Released);
        key(&mut app, window, KeyCode::Space, ButtonState::Released);
        app.update();
        let transform = app.world().get::<Transform>(camera).unwrap();
        let strokes = app.world().resource::<BoardImages>().iter().count();
        if crate::canvas::navigation::ENABLED {
            assert_eq!(transform.translation, Vec3::new(-30.0, 20.0, 0.0));
            assert_eq!(strokes, 0);
        } else {
            assert_eq!(transform.translation, Vec3::ZERO);
            assert_eq!(strokes, 1);
        }
    }

    #[test]
    fn b_picks_the_brush_which_draws_an_undoable_stroke_and_v_the_pointer() {
        let (mut app, window, _) = test_app();
        key(&mut app, window, KeyCode::KeyB, ButtonState::Pressed);
        key(&mut app, window, KeyCode::KeyB, ButtonState::Released);
        point_at(&mut app, window, 400.0, 300.0);
        app.update();
        assert!(app.world().resource::<Brush>().is_active());
        assert!(!pointer_visible(&app, window));

        button(&mut app, window, ButtonState::Pressed);
        app.update();
        point_at(&mut app, window, 500.0, 300.0);
        app.update();
        let live = app
            .world_mut()
            .query_filtered::<&Visibility, With<LiveStrokeView>>()
            .single(app.world())
            .copied()
            .unwrap();
        assert_eq!(live, Visibility::Inherited);
        point_at(&mut app, window, 500.0, 400.0);
        button(&mut app, window, ButtonState::Released);
        app.update();

        let board = app.world().resource::<BoardImages>();
        let strokes: Vec<_> = board.iter().collect();
        assert_eq!(strokes.len(), 1);
        let ImageContent::Drawing(stroke) = &strokes[0].content else {
            panic!("expected a stroke");
        };
        assert_eq!(stroke.color(), DEFAULT_COLOR);
        assert_eq!(stroke.width(), DEFAULT_SIZE);
        // Pointer (400, 300) is the board origin; the screen's Y axis points down.
        let geometry = strokes[0].geometry;
        assert!(
            geometry
                .translation
                .truncate()
                .abs_diff_eq(Vec2::new(50.0, -50.0), 1e-3)
        );
        assert!(
            geometry
                .size
                .abs_diff_eq(Vec2::splat(100.0 + DEFAULT_SIZE), 1e-3)
        );
        // The brush drew instead of starting a selection.
        assert!(!app.world().resource::<ImageSelection>().is_dragging());

        queue_history_key(&mut app, window, HistoryStep::Undo);
        app.update();
        assert_eq!(app.world().resource::<BoardImages>().iter().count(), 0);

        // Escape and a repeated B keep the brush; V returns to the pointer.
        key(&mut app, window, KeyCode::Escape, ButtonState::Pressed);
        key(&mut app, window, KeyCode::KeyB, ButtonState::Pressed);
        app.update();
        assert!(app.world().resource::<Brush>().is_active());
        key(&mut app, window, KeyCode::KeyV, ButtonState::Pressed);
        app.update();
        assert!(!app.world().resource::<Brush>().is_active());
        assert!(pointer_visible(&app, window));
    }

    #[test]
    fn the_colour_panel_shows_with_the_brush_and_picks_colours_without_drawing() {
        let (mut app, window, _) = test_app();
        let panel_visibility = |app: &mut App| {
            app.world_mut()
                .query_filtered::<&Visibility, With<palette::PalettePanel>>()
                .single(app.world())
                .copied()
                .unwrap()
        };
        app.update();
        assert_eq!(panel_visibility(&mut app), Visibility::Hidden);

        key(&mut app, window, KeyCode::KeyB, ButtonState::Pressed);
        let coral = Vec2::new(352.0, 530.0);
        assert_eq!(swatch_at(Vec2::new(800.0, 600.0), coral), Some(1));
        point_at(&mut app, window, coral.x, coral.y);
        app.update();
        assert_eq!(panel_visibility(&mut app), Visibility::Inherited);
        // The pointer comes back over the panel.
        assert!(pointer_visible(&app, window));

        button(&mut app, window, ButtonState::Pressed);
        app.update();
        point_at(&mut app, window, 200.0, 200.0);
        button(&mut app, window, ButtonState::Released);
        app.update();
        assert_eq!(app.world().resource::<Brush>().color, PALETTE[1]);
        assert_eq!(app.world().resource::<BoardImages>().iter().count(), 0);
        assert!(!pointer_visible(&app, window));

        // Strokes now take the new colour.
        button(&mut app, window, ButtonState::Pressed);
        point_at(&mut app, window, 250.0, 200.0);
        button(&mut app, window, ButtonState::Released);
        app.update();
        let board = app.world().resource::<BoardImages>();
        let item = board.iter().next().unwrap();
        let ImageContent::Drawing(stroke) = &item.content else {
            panic!("expected a stroke");
        };
        assert_eq!(stroke.color(), PALETTE[1]);

        key(&mut app, window, KeyCode::KeyV, ButtonState::Pressed);
        app.update();
        assert_eq!(panel_visibility(&mut app), Visibility::Hidden);
    }

    #[test]
    fn alt_scroll_sizes_the_brush_instead_of_moving_the_board() {
        let (mut app, window, camera) = test_app();
        key(&mut app, window, KeyCode::KeyB, ButtonState::Pressed);
        key(&mut app, window, KeyCode::AltLeft, ButtonState::Pressed);
        send(
            &mut app,
            WindowEvent::MouseWheel(MouseWheel {
                unit: MouseScrollUnit::Line,
                x: 0.0,
                y: 2.0,
                window,
                phase: TouchPhase::Moved,
            }),
        );
        app.update();
        let size = app.world().resource::<Brush>().size;
        assert!((size - DEFAULT_SIZE * SIZE_STEP_PER_LINE.powi(2)).abs() < 1e-4);
        let Some(Projection::Orthographic(projection)) = app.world().get::<Projection>(camera)
        else {
            panic!("expected an orthographic camera");
        };
        assert_eq!(projection.scale, 1.0);

        // Without Alt the wheel zooms the board again.
        key(&mut app, window, KeyCode::AltLeft, ButtonState::Released);
        send(
            &mut app,
            WindowEvent::MouseWheel(MouseWheel {
                unit: MouseScrollUnit::Line,
                x: 0.0,
                y: 2.0,
                window,
                phase: TouchPhase::Moved,
            }),
        );
        app.update();
        assert_eq!(app.world().resource::<Brush>().size, size);
        let Some(Projection::Orthographic(projection)) = app.world().get::<Projection>(camera)
        else {
            panic!("expected an orthographic camera");
        };
        assert!(projection.scale < 1.0);
    }
}
