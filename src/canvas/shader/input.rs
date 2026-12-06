use bevy::{
    camera::RenderTarget,
    picking::pointer::{
        Location, PointerAction, PointerButton, PointerId, PointerInput, PointerLocation,
    },
    prelude::*,
    window::{PrimaryWindow, WindowEvent, WindowRef},
};
use uuid::Uuid;

use super::{ShaderItem, ShaderPanel, ShaderView, panel_at};
use crate::canvas::{
    CanvasCamera, board_images::BoardImages, image_editing::ImageSelection, screen_offset,
};

#[derive(Default)]
pub(super) struct EditorPointer {
    capture: Option<Uuid>,
    last: Option<Location>,
}

// Put the real mouse on the editor's image target while it is over the left pane.
// Bevy's text widget then handles caret placement, selection and drag-to-scroll.
pub(super) fn drive_editor_pointer(
    mut inputs: MessageMutator<PointerInput>,
    mut window_events: MessageReader<WindowEvent>,
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    camera: Single<(&Transform, &Projection), With<CanvasCamera>>,
    board: Res<BoardImages>,
    selection: Res<ImageSelection>,
    views: Query<(&ShaderItem, &ShaderView)>,
    mut mouse: Query<(&PointerId, &mut PointerLocation)>,
    mut state: Local<EditorPointer>,
    menu: Option<Res<crate::canvas::settings_menu::SettingsMenu>>,
    search: Option<Res<crate::canvas::voice_search::VoiceSearch>>,
) {
    let (window_entity, window) = *window;
    let (camera, Projection::Orthographic(projection)) = *camera else {
        return;
    };
    let Some(window_target) =
        RenderTarget::Window(WindowRef::Entity(window_entity)).normalize(Some(window_entity))
    else {
        return;
    };
    let viewport = window.size();
    let menu_open = menu.is_some_and(|menu| menu.blocks_board_input());
    if menu_open {
        state.capture = None;
    }
    let map = |position: Vec2, capture: Option<Uuid>| {
        let point =
            camera.translation.truncate() + screen_offset(position, viewport) * projection.scale;
        let id = capture.or_else(|| {
            if menu_open
                || search
                    .as_ref()
                    .is_some_and(|panel| panel.covers(position, viewport.x))
                || selection.resize_handle_at(&board, point, projection.scale)
            {
                return None;
            }
            let (id, panel) = panel_at(&board, point)?;
            (panel == ShaderPanel::Editor).then_some(id)
        });
        if let Some(id) = id
            && let Some((_, view)) = views.iter().find(|(item, _)| item.id == id)
            && let Some(location) = view
                .editor
                .pointer_location(position * window.scale_factor())
        {
            return (location, Some(id));
        }
        (
            Location {
                target: window_target.clone(),
                position,
            },
            None,
        )
    };
    for event in window_events.read() {
        if matches!(event, WindowEvent::WindowFocused(event) if event.window == window_entity && !event.focused)
        {
            state.capture = None;
        }
    }
    for event in inputs.read() {
        if event.pointer_id != PointerId::Mouse || event.location.target != window_target {
            continue;
        }
        let (location, editor) = map(event.location.position, state.capture);
        match &mut event.action {
            PointerAction::Move { delta } => {
                *delta = state
                    .last
                    .as_ref()
                    .filter(|last| last.target == location.target)
                    .map_or(Vec2::ZERO, |last| location.position - last.position);
            }
            PointerAction::Press(PointerButton::Primary) => state.capture = editor,
            PointerAction::Release(PointerButton::Primary) => state.capture = None,
            _ => {}
        }
        state.last = Some(location.clone());
        event.location = location;
    }
    // A stationary mouse can switch targets after a board pan or a resize.
    let location = window
        .cursor_position()
        .map(|position| map(position, state.capture).0);
    state.last.clone_from(&location);
    for (id, pointer) in &mut mouse {
        if *id == PointerId::Mouse {
            pointer
                .map_unchanged(|pointer| &mut pointer.location)
                .set_if_neq(location);
            break;
        }
    }
}
