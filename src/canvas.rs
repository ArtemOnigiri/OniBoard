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
mod persistence;
mod quad_tree;
mod rectangle_outline;
mod settings_menu;
mod shader;
mod text;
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
    menu: Option<Res<settings_menu::SettingsMenu>>,
    search: Option<Res<voice_search::VoiceSearch>>,
    mut flight: Option<ResMut<voice_search::CameraFlight>>,
) {
    if menu.is_some_and(|menu| menu.blocks_board_input()) {
        events.clear();
        *gesture = GestureTarget::default();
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

    // AppKit scroll deltas move the content in screen coordinates. The camera moves against
    // that displacement, and the window's Y axis points down while the world's points up.
    let cursor_offset = cursor_offset(window);
    let brush_takes_wheel = brush.is_some_and(|brush| brush.takes_wheel());
    let over_search = search.is_some_and(|search| search.covers_cursor(window));

    for event in events.read() {
        if !over_search
            && let WindowEvent::MouseButtonInput(input) = event
            && input.window == window_entity
            && input.button == MouseButton::Left
            && input.state.is_pressed()
            && let Some(flight) = &mut flight
        {
            flight.cancel();
        }
        if brush_takes_wheel && matches!(event, WindowEvent::MouseWheel(_)) {
            continue;
        }
        let is_gesture = match event {
            WindowEvent::MouseWheel(scroll) => scroll.window == window_entity,
            WindowEvent::PinchGesture(_) => window.focused,
            _ => false,
        };
        if is_gesture {
            if over_search {
                *gesture = GestureTarget::default();
                continue;
            }
            if let Some(flight) = &mut flight {
                flight.cancel();
            }
            // Gestures over the viewport of a selected model move its camera instead of the
            // board, so that navigating the board does not catch models passing under the cursor.
            let now = Instant::now();
            if gesture.until.is_none_or(|until| until < now) {
                let point = center + cursor_offset * scale;
                gesture.model = window
                    .cursor_position()
                    .and_then(|_| model_viewport_at(&board, point))
                    .filter(|&id| selection.contains(id));
                gesture.editor = focus
                    .as_deref()
                    .and_then(InputFocus::get)
                    .filter(|&entity| {
                        matches!(event, WindowEvent::MouseWheel(_))
                            && window.cursor_position().is_some()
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
            if let Some(id) = gesture.model {
                model_action.write(match event {
                    WindowEvent::MouseWheel(scroll) => match scroll.unit {
                        MouseScrollUnit::Pixel => ModelAction::Pan(
                            id,
                            Vec2::new(scroll.x, scroll.y) / window.scale_factor(),
                        ),
                        MouseScrollUnit::Line => ModelAction::Zoom(id, (scroll.y * 0.12).exp()),
                    },
                    WindowEvent::PinchGesture(PinchGesture(delta)) => {
                        ModelAction::Zoom(id, 1.0 + delta)
                    }
                    _ => unreachable!(),
                });
                continue;
            }
        }

        let magnification = match event {
            WindowEvent::MouseWheel(scroll) if scroll.window == window_entity => {
                match scroll.unit {
                    MouseScrollUnit::Pixel => {
                        let displacement = Vec2::new(scroll.x, scroll.y) / window.scale_factor();
                        center -= displacement * SCREEN_TO_WORLD * scale;
                        continue;
                    }
                    MouseScrollUnit::Line => (scroll.y * 0.12).exp(),
                }
            }
            WindowEvent::PinchGesture(PinchGesture(delta)) if window.focused => 1.0 + delta,
            _ => continue,
        };

        let new_scale = (scale / magnification.max(0.01)).clamp(MIN_SCALE, MAX_SCALE);
        // Keep the world point under the cursor fixed while changing the scale.
        center += cursor_offset * (scale - new_scale);
        scale = new_scale;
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
        input::{mouse::MouseWheel, touch::TouchPhase},
        window::WindowResolution,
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
