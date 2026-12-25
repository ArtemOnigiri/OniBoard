#[cfg(feature = "benchmark")]
pub(crate) mod benchmark;
mod board_images;
mod clipboard;
mod drawing;
mod fonts;
mod history;
mod image_debug;
mod image_editing;
mod images;
mod model;
mod navigation;
mod persistence;
mod quad_tree;
mod rectangle_outline;
mod settings_menu;
mod shader;
mod text;
mod text_history;
mod video;
mod voice_search;
mod youtube;

use std::time::{Duration, Instant};

use bevy::{
    asset::embedded_asset,
    input::{gestures::PinchGesture, mouse::MouseScrollUnit},
    input_focus::InputFocus,
    prelude::*,
    render::render_resource::{AsBindGroup, ShaderType},
    shader::ShaderRef,
    sprite_render::{Material2d, Material2dPlugin},
    text::{EditableText, TextEdit},
    window::{PrimaryWindow, WindowEvent},
    winit::{EventLoopProxyWrapper, WinitUserEvent},
};
use uuid::Uuid;

use board_images::BoardImages;
use drawing::Brush;
use image_editing::{ImageSelection, SnapGuideMaterial};
pub(crate) use model::ModelSourcePlugin;
use model::{ModelAction, model_viewport_at};
use shader::{ShaderEditor, ShaderPanel, panel_at};

const BACKGROUND: Color = Color::srgb_u8(34, 34, 34);
const GRID_DEPTH: f32 = -900.0;
const MIN_SCALE: f32 = 1.0 / 64.0;
const MAX_SCALE: f32 = 256.0;
/// Applied to new items after fitting them to the window, before converting to board units.
const NEW_ITEM_SCALE: f32 = 1.0 / 3.0;
const SCREEN_TO_WORLD: Vec2 = Vec2::new(1.0, -1.0);
/// A gesture keeps its target while its events, including momentum, keep arriving.
const GESTURE_LATCH: Duration = Duration::from_millis(250);
const SHORTCUT_MODIFIERS: [KeyCode; 2] = if cfg!(target_os = "macos") {
    [KeyCode::SuperLeft, KeyCode::SuperRight]
} else {
    [KeyCode::ControlLeft, KeyCode::ControlRight]
};

pub(crate) struct CanvasPlugin;

impl Plugin for CanvasPlugin {
    fn build(&self, app: &mut App) {
        fonts::install(app);
        embedded_asset!(app, "grid.wesl");
        embedded_asset!(app, "snap_guide.wesl");
        embedded_asset!(app, "youtube_card.wesl");
        app.add_plugins((
            Material2dPlugin::<GridMaterial>::default(),
            Material2dPlugin::<SnapGuideMaterial>::default(),
        ))
        .add_plugins((
            rectangle_outline::RectangleOutlinePlugin,
            board_images::BoardImagesPlugin,
            images::ImageImportPlugin,
            image_editing::ImageEditingPlugin,
            image_debug::ImageDebugPlugin,
            persistence::BoardPersistencePlugin,
            video::VideoPlugin,
            model::ModelPlugin,
            shader::ShaderItemPlugin,
            drawing::DrawingPlugin,
            text::TextPlugin,
            settings_menu::SettingsMenuPlugin,
            voice_search::VoiceSearchPlugin,
            youtube::YouTubePlugin,
        ))
        .insert_resource(ClearColor(BACKGROUND))
        .add_systems(Startup, setup_canvas)
        .add_systems(Update, (navigate_canvas, fit_grid_to_window).chain());
    }
}

#[derive(Component)]
struct CanvasCamera;

#[derive(Asset, TypePath, AsBindGroup, Clone)]
struct GridMaterial {
    #[uniform(0)]
    style: GridStyle,
}

#[derive(Clone, ShaderType)]
struct GridStyle {
    background: LinearRgba,
    line_color: LinearRgba,
    world_units_per_point: f32,
}

impl Material2d for GridMaterial {
    fn fragment_shader() -> ShaderRef {
        "embedded://board/grid.wesl".into()
    }
}

fn setup_canvas(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<GridMaterial>>,
) {
    commands.spawn((Camera2d, CanvasCamera));
    commands.spawn((
        Mesh2d(meshes.add(Rectangle::new(1.0, 1.0))),
        MeshMaterial2d(materials.add(GridMaterial {
            style: GridStyle {
                background: BACKGROUND.to_linear(),
                line_color: Color::srgb_u8(51, 51, 51).to_linear(),
                world_units_per_point: 1.0,
            },
        })),
        Pickable::IGNORE,
    ));
}

#[derive(Default)]
struct GestureTarget {
    model: Option<Uuid>,
    editor: Option<Entity>,
    until: Option<Instant>,
}

#[derive(Default)]
struct MousePan {
    pointer: Option<Vec2>,
    buttons: ButtonInput<MouseButton>,
    model: Option<Uuid>,
}

impl MousePan {
    fn active(&self) -> bool {
        self.buttons.get_pressed().next().is_some()
    }
}

enum CanvasMotion {
    Pan(Vec2),
    Zoom(f32),
}

fn navigate_canvas(
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    camera: Single<(&mut Transform, &mut Projection), With<CanvasCamera>>,
    mut events: MessageReader<WindowEvent>,
    board: Res<BoardImages>,
    selection: Res<ImageSelection>,
    mut model_action: MessageWriter<ModelAction>,
    focus: Option<Res<InputFocus>>,
    mut editors: Query<(&ShaderEditor, &mut EditableText)>,
    brush: Option<Res<Brush>>,
    mut gesture: Local<GestureTarget>,
    mut pan: Local<MousePan>,
    menu: Option<Res<settings_menu::SettingsMenu>>,
    search: Option<Res<voice_search::VoiceSearch>>,
    mut flight: Option<ResMut<voice_search::CameraFlight>>,
    mut keys: Local<navigation::Keys>,
    text_inputs: Query<(), navigation::Editors>,
) {
    if menu.is_some_and(|menu| menu.blocks_board_input()) {
        events.clear();
        *gesture = GestureTarget::default();
        *pan = MousePan::default();
        *keys = navigation::Keys::default();
        if let Some(flight) = &mut flight {
            flight.cancel();
        }
        return;
    }
    let (window_entity, window) = *window;
    let (transform, projection) = camera.into_inner();
    let Some(mut projection) = projection.filter_map_unchanged(|projection| match projection {
        Projection::Orthographic(projection) => Some(projection),
        _ => None,
    }) else {
        return;
    };
    let mut scale = projection.scale;
    let mut center = transform.translation.truncate();

    let selected_model =
        |point| model_viewport_at(&board, point).filter(|&id| selection.contains(id));
    let over_search = |position| {
        search
            .as_ref()
            .is_some_and(|panel| panel.covers(position, window.width()))
    };
    let mut cursor = window.cursor_position();
    let brush_takes_wheel = brush.is_some_and(|brush| brush.takes_wheel());
    let typing = navigation::ENABLED
        && focus
            .as_deref()
            .and_then(InputFocus::get)
            .is_some_and(|entity| text_inputs.contains(entity));

    for event in events.read() {
        let motion = match event {
            WindowEvent::CursorMoved(event) if event.window == window_entity => {
                cursor = Some(event.position);
                let previous = pan.pointer.replace(event.position);
                if !pan.active() {
                    continue;
                }
                // Cursor positions are already in logical points, even on HiDPI displays.
                let Some(delta) = event.delta.or_else(|| previous.map(|p| event.position - p))
                else {
                    continue;
                };
                CanvasMotion::Pan(delta)
            }
            WindowEvent::CursorLeft(event) if event.window == window_entity => {
                cursor = None;
                *pan = MousePan::default();
                continue;
            }
            WindowEvent::WindowFocused(event)
                if event.window == window_entity && !event.focused =>
            {
                *pan = MousePan::default();
                *keys = navigation::Keys::default();
                continue;
            }
            WindowEvent::KeyboardInput(input)
                if navigation::ENABLED && input.window == window_entity && window.focused =>
            {
                keys.update(input, typing);
                if !typing && let Some(new_scale) = keys.zoom(input, scale) {
                    // Keyboard zoom keeps the center fixed regardless of cursor location.
                    scale = new_scale;
                    *gesture = GestureTarget::default();
                    if let Some(flight) = &mut flight {
                        flight.cancel();
                    }
                }
                continue;
            }
            WindowEvent::MouseButtonInput(input) if input.window == window_entity => {
                if !input.state.is_pressed() {
                    pan.buttons.reset(input.button);
                    continue;
                }
                let pointer = pan.pointer.or(cursor);
                if !window.focused || pointer.is_some_and(over_search) {
                    continue;
                }
                if matches!(input.button, MouseButton::Middle | MouseButton::Right) {
                    // Capture the target on press so crossing another item never steals the drag.
                    if !pan.active() {
                        pan.pointer = pointer;
                        pan.model = pointer.filter(|_| !keys.space()).and_then(|position| {
                            selected_model(center + screen_offset(position, window.size()) * scale)
                        });
                        *gesture = GestureTarget::default();
                    }
                    pan.buttons.press(input.button);
                } else if input.button != MouseButton::Left {
                    continue;
                }
                if let Some(flight) = &mut flight {
                    flight.cancel();
                }
                continue;
            }
            WindowEvent::MouseWheel(scroll)
                if scroll.window == window_entity && !brush_takes_wheel =>
            {
                if navigation::ENABLED {
                    keys.wheel(scroll, window.scale_factor())
                } else {
                    match scroll.unit {
                        MouseScrollUnit::Pixel => {
                            CanvasMotion::Pan(Vec2::new(scroll.x, scroll.y) / window.scale_factor())
                        }
                        MouseScrollUnit::Line => CanvasMotion::Zoom((scroll.y * 0.12).exp()),
                    }
                }
            }
            WindowEvent::PinchGesture(PinchGesture(delta)) if window.focused => {
                CanvasMotion::Zoom(1.0 + delta)
            }
            _ => continue,
        };

        let cursor_offset = cursor.map_or(Vec2::ZERO, |position| {
            screen_offset(position, window.size())
        });
        if !pan.active() {
            if cursor.is_some_and(over_search) {
                *gesture = GestureTarget::default();
                continue;
            }
            if let Some(flight) = &mut flight {
                flight.cancel();
            }
        }
        let model = if pan.active() {
            pan.model
        } else if keys.space() {
            // Space explicitly targets the board, even over a selected model.
            *gesture = GestureTarget::default();
            None
        } else {
            // Gestures over the viewport of a selected model move its camera instead of the
            // board, so that navigating the board does not catch models passing under the cursor.
            let now = Instant::now();
            if gesture.until.is_none_or(|until| until < now) {
                let point = center + cursor_offset * scale;
                gesture.model = cursor.and_then(|_| selected_model(point));
                gesture.editor = focus
                    .as_deref()
                    .and_then(InputFocus::get)
                    .filter(|&entity| {
                        matches!(event, WindowEvent::MouseWheel(_))
                            && cursor.is_some()
                            && editors.get(entity).is_ok_and(|(editor, _)| {
                                panel_at(&board, point) == Some((editor.0, ShaderPanel::Editor))
                            })
                    });
            }
            gesture.until = Some(now + GESTURE_LATCH);
            if let Some(entity) = gesture.editor
                && focus.as_deref().and_then(InputFocus::get) == Some(entity)
                && let WindowEvent::MouseWheel(scroll) = event
                && let Ok((editor, mut text)) = editors.get_mut(entity)
                && let Some(item) = board.get(editor.0)
            {
                text.queue_edit(TextEdit::ScrollBy(shader::editor_scroll(
                    item.geometry,
                    scroll,
                    scale,
                    window.scale_factor(),
                )));
                continue;
            }
            gesture.model
        };

        match (model, motion) {
            (Some(id), CanvasMotion::Pan(delta)) => {
                model_action.write(ModelAction::Pan(id, delta));
            }
            (Some(id), CanvasMotion::Zoom(factor)) => {
                model_action.write(ModelAction::Zoom(id, factor));
            }
            (None, CanvasMotion::Pan(delta)) => {
                center -= delta * SCREEN_TO_WORLD * scale;
            }
            (None, CanvasMotion::Zoom(factor)) => {
                let new_scale = (scale / factor.max(0.01)).clamp(MIN_SCALE, MAX_SCALE);
                // Keep the world point under the cursor fixed while changing the scale.
                center += cursor_offset * (scale - new_scale);
                scale = new_scale;
            }
        }
    }

    if scale != projection.scale {
        projection.scale = scale;
    }
    let translation = center.extend(transform.translation.z);
    transform
        .map_unchanged(|transform| &mut transform.translation)
        .set_if_neq(translation);
}

fn cursor_offset(window: &Window) -> Vec2 {
    window.cursor_position().map_or(Vec2::ZERO, |position| {
        screen_offset(position, window.size())
    })
}

fn window_waker(proxy: Option<&EventLoopProxyWrapper>) -> impl Fn() + Send + Sync + use<> {
    let proxy = proxy.map(|proxy| (**proxy).clone());
    move || {
        if let Some(proxy) = &proxy {
            let _ = proxy.send_event(WinitUserEvent::WakeUp);
        }
    }
}

fn screen_offset(position: Vec2, viewport: Vec2) -> Vec2 {
    (position - viewport * 0.5) * SCREEN_TO_WORLD
}

fn fit_grid_to_window(
    window: Single<&Window, With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    grid: Single<(&mut Transform, &MeshMaterial2d<GridMaterial>), Without<CanvasCamera>>,
    mut materials: ResMut<Assets<GridMaterial>>,
) {
    let (camera_transform, projection) = *camera;
    let Projection::Orthographic(projection) = projection else {
        return;
    };
    let (mut transform, material) = grid.into_inner();

    // One quad covers the viewport; the shader draws the grid at fixed world coordinates.
    transform.set_if_neq(Transform {
        translation: camera_transform.translation.truncate().extend(GRID_DEPTH),
        scale: (window.size() * projection.scale).extend(1.0),
        ..default()
    });

    if materials
        .get(&material.0)
        .is_some_and(|grid| grid.style.world_units_per_point != projection.scale)
        && let Some(mut grid) = materials.get_mut(&material.0)
    {
        grid.style.world_units_per_point = projection.scale;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::{
        input::{
            ButtonState,
            keyboard::{Key, KeyboardInput, NativeKey},
            mouse::{MouseButtonInput, MouseWheel},
            touch::TouchPhase,
        },
        window::{CursorMoved, WindowFocused, WindowResolution},
    };

    fn navigation_app(window: Window) -> (App, Entity, Entity) {
        let mut app = App::new();
        app.add_message::<WindowEvent>()
            .add_message::<ModelAction>()
            .init_resource::<BoardImages>()
            .init_resource::<ImageSelection>()
            .add_systems(Update, navigate_canvas);
        let window = app.world_mut().spawn((window, PrimaryWindow)).id();
        let camera = app
            .world_mut()
            .spawn((
                CanvasCamera,
                Transform::default(),
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        (app, window, camera)
    }

    fn pointer(window: Entity, x: f32, y: f32) -> WindowEvent {
        WindowEvent::CursorMoved(CursorMoved {
            window,
            position: Vec2::new(x, y),
            delta: None,
        })
    }

    fn button(window: Entity, button: MouseButton, state: ButtonState) -> WindowEvent {
        WindowEvent::MouseButtonInput(MouseButtonInput {
            window,
            button,
            state,
        })
    }

    fn key(window: Entity, key_code: KeyCode, state: ButtonState) -> WindowEvent {
        WindowEvent::KeyboardInput(KeyboardInput {
            key_code,
            logical_key: Key::Unidentified(NativeKey::Unidentified),
            state,
            text: None,
            repeat: false,
            window,
        })
    }

    fn camera_view(app: &App, camera: Entity) -> (Vec2, f32) {
        let world = app.world();
        let center = world
            .get::<Transform>(camera)
            .unwrap()
            .translation
            .truncate();
        let Projection::Orthographic(projection) = world.get::<Projection>(camera).unwrap() else {
            panic!("expected an orthographic camera");
        };
        (center, projection.scale)
    }

    #[test]
    fn wheel_modifiers_follow_event_order_and_respect_platform_and_dpi() {
        use ButtonState::{Pressed, Released};
        let (mut app, window, camera) = navigation_app(Window {
            focused: true,
            resolution: WindowResolution::new(1600, 1200).with_scale_factor_override(2.0),
            ..default()
        });
        let wheel = |unit, x, y| {
            WindowEvent::MouseWheel(MouseWheel {
                window,
                unit,
                x,
                y,
                phase: TouchPhase::Moved,
            })
        };
        let world = app.world_mut();
        world.write_message(wheel(MouseScrollUnit::Line, 1.0, 0.0));
        world.write_message(key(window, KeyCode::ShiftRight, Pressed));
        world.write_message(wheel(MouseScrollUnit::Line, 0.0, 2.0));
        world.write_message(key(window, KeyCode::ShiftRight, Released));
        app.update();
        let (center, scale) = camera_view(&app, camera);
        if navigation::ENABLED {
            assert_eq!((center, scale), (Vec2::new(-120.0, 0.0), 1.0));
        } else {
            assert_eq!(center, Vec2::ZERO);
            assert!((scale - (-0.24_f32).exp()).abs() < 1e-6);
        }
        let world = app.world_mut();
        world.write_message(key(window, KeyCode::ControlLeft, Pressed));
        world.write_message(wheel(MouseScrollUnit::Pixel, 0.0, 80.0));
        world.write_message(key(window, KeyCode::ControlLeft, Released));
        app.update();
        let (after, zoom) = camera_view(&app, camera);
        if navigation::ENABLED {
            assert_eq!(after, center);
            assert!((zoom - (-0.12_f32).exp()).abs() < 1e-6);
        } else {
            assert_eq!((after, zoom), (Vec2::Y * 40.0 * scale, scale));
        }
    }

    #[test]
    fn keyboard_zoom_skips_focused_editors_and_resets_on_focus_loss() {
        use ButtonState::Pressed;
        let (mut app, window, camera) = navigation_app(Window {
            focused: true,
            ..default()
        });
        let editor = app.world_mut().spawn(text::TextEditor).id();
        app.insert_resource(InputFocus::from_entity(editor));
        app.world_mut()
            .write_message(key(window, KeyCode::ControlRight, Pressed));
        app.world_mut()
            .write_message(key(window, KeyCode::Equal, Pressed));
        app.update();
        assert_eq!(camera_view(&app, camera).1, 1.0);
        app.world_mut().resource_mut::<InputFocus>().clear();
        app.world_mut()
            .write_message(key(window, KeyCode::NumpadAdd, Pressed));
        app.update();
        let zoom = camera_view(&app, camera).1;
        assert_eq!(zoom < 1.0, navigation::ENABLED);
        app.world_mut()
            .write_message(key(window, KeyCode::Digit0, Pressed));
        app.update();
        assert_eq!(camera_view(&app, camera).1, 1.0);
        app.world_mut()
            .write_message(WindowEvent::WindowFocused(WindowFocused {
                window,
                focused: false,
            }));
        app.world_mut()
            .write_message(key(window, KeyCode::Minus, Pressed));
        app.update();
        assert_eq!(camera_view(&app, camera).1, 1.0);
    }

    #[test]
    fn middle_and_right_drag_pan_in_logical_points_at_the_current_zoom() {
        for key in [MouseButton::Middle, MouseButton::Right] {
            let (mut app, window, camera) = navigation_app(Window {
                focused: true,
                resolution: WindowResolution::new(1600, 1200).with_scale_factor_override(2.0),
                ..default()
            });
            let world = app.world_mut();
            world.write_message(pointer(window, 400.0, 300.0));
            world.write_message(WindowEvent::PinchGesture(PinchGesture(1.0)));
            world.write_message(button(window, key, ButtonState::Pressed));
            world.write_message(pointer(window, 420.0, 290.0));
            app.update();
            let world = app.world_mut();
            world.write_message(pointer(window, 440.0, 270.0));
            world.write_message(button(window, key, ButtonState::Released));
            world.write_message(pointer(window, 600.0, 500.0));
            app.update();
            let transform = app.world().get::<Transform>(camera).unwrap();
            assert_eq!(transform.translation, Vec3::new(-20.0, -15.0, 0.0));
        }
    }

    #[test]
    fn losing_focus_stops_panning_even_without_a_release() {
        let (mut app, window, camera) = navigation_app(Window {
            focused: true,
            ..default()
        });
        let world = app.world_mut();
        world.write_message(pointer(window, 100.0, 100.0));
        world.write_message(button(window, MouseButton::Right, ButtonState::Pressed));
        world.write_message(pointer(window, 90.0, 110.0));
        world.write_message(WindowEvent::WindowFocused(WindowFocused {
            window,
            focused: false,
        }));
        world.write_message(pointer(window, 300.0, 350.0));
        app.update();
        let transform = app.world().get::<Transform>(camera).unwrap();
        assert_eq!(transform.translation, Vec3::new(10.0, 10.0, 0.0));
    }

    #[test]
    fn wheel_zooms_in_and_out_around_the_cursor() {
        let (mut app, window, camera) = navigation_app(Window {
            resolution: WindowResolution::new(800, 600),
            ..default()
        });
        for y in [1.0, -1.0] {
            app.world_mut().write_message(pointer(window, 600.0, 200.0));
            app.world_mut()
                .write_message(WindowEvent::MouseWheel(MouseWheel {
                    window,
                    unit: MouseScrollUnit::Line,
                    x: 0.0,
                    y,
                    phase: TouchPhase::Moved,
                }));
            app.update();
            let Some(Projection::Orthographic(projection)) = app.world().get::<Projection>(camera)
            else {
                panic!("expected an orthographic camera");
            };
            let expected = if y > 0.0 { (-0.12_f32).exp() } else { 1.0 };
            assert!((projection.scale - expected).abs() < 1e-6);
            let center = app
                .world()
                .get::<Transform>(camera)
                .unwrap()
                .translation
                .truncate();
            let offset = Vec2::new(200.0, 100.0);
            assert!((center + offset * projection.scale).distance(offset) < 1e-4);
        }
    }

    #[test]
    fn trackpad_scroll_pans_both_axes_in_logical_points() {
        let (mut app, window, camera) = navigation_app(Window {
            resolution: WindowResolution::new(1600, 1200).with_scale_factor_override(2.0),
            ..default()
        });
        app.world_mut()
            .write_message(WindowEvent::MouseWheel(MouseWheel {
                unit: MouseScrollUnit::Pixel,
                x: 40.0,
                y: -60.0,
                window,
                phase: TouchPhase::Moved,
            }));

        app.update();

        let transform = app.world().get::<Transform>(camera).unwrap();
        assert_eq!(transform.translation, Vec3::new(-20.0, -30.0, 0.0));
    }

    #[test]
    fn pinch_keeps_the_world_point_under_the_cursor() {
        let mut window = Window {
            resolution: WindowResolution::new(800, 600),
            focused: true,
            ..default()
        };
        window.set_cursor_position(Some(Vec2::new(600.0, 200.0)));
        let (mut app, _, camera) = navigation_app(window);
        let cursor_offset = Vec2::new(200.0, 100.0);

        for (delta, expected_scale) in [
            (1.0, 0.5),
            (-0.5, 1.0),
            (-0.9375, 16.0),
            (-0.9375, 256.0),
            (-0.5, 256.0),
        ] {
            app.world_mut()
                .write_message(WindowEvent::PinchGesture(PinchGesture(delta)));
            app.update();

            let transform = app.world().get::<Transform>(camera).unwrap();
            let Some(Projection::Orthographic(projection)) = app.world().get::<Projection>(camera)
            else {
                panic!("expected an orthographic camera");
            };
            assert_eq!(projection.scale, expected_scale);
            assert_eq!(
                transform.translation.truncate() + cursor_offset * projection.scale,
                cursor_offset,
            );
        }
    }
}
