//! Mouse and keyboard alternatives to native pinch and pixel scrolling.
use bevy::{
    input::{
        keyboard::{Key, KeyboardInput},
        mouse::{MouseScrollUnit, MouseWheel},
    },
    input_focus::InputFocus,
    prelude::*,
    window::{PrimaryWindow, WindowEvent},
};

use super::{
    CanvasMotion, MAX_SCALE, MIN_SCALE, settings_menu::SettingsMenu, shader::ShaderEditor,
    text::TextEditor, voice_search::VoiceSearch,
};

pub(super) const ENABLED: bool = cfg!(any(target_os = "windows", target_os = "linux"));
const POINTS_PER_LINE: f32 = 40.0;
const ZOOM_STEP: f32 = 1.2;
const CTRL: [KeyCode; 2] = [KeyCode::ControlLeft, KeyCode::ControlRight];
const SHIFT: [KeyCode; 2] = [KeyCode::ShiftLeft, KeyCode::ShiftRight];
const ALT: [KeyCode; 2] = [KeyCode::AltLeft, KeyCode::AltRight];

#[derive(Default)]
pub(super) struct SpaceDrag {
    held: bool,
    captured: bool,
    pointer: Option<Vec2>,
}

pub(super) type TextFields = Or<(With<TextEditor>, With<super::voice_search::SearchField>)>;
pub(super) type Editors = Or<(With<ShaderEditor>, TextFields)>;

/// Route both halves of a Space + left drag through the existing middle-button
/// path before picking, drawing, text and selection see the press.
pub(super) fn route_space_drag(
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    mut events: MessageMutator<WindowEvent>,
    mut drag: Local<SpaceDrag>,
    focus: Option<Res<InputFocus>>,
    editors: Query<(), Editors>,
    menu: Option<Res<SettingsMenu>>,
    search: Option<Res<VoiceSearch>>,
) {
    let (id, window) = *window;
    let blocked = !window.focused
        || menu.is_some_and(|menu| menu.blocks_board_input())
        || focus
            .and_then(|focus| focus.get())
            .is_some_and(|e| editors.contains(e));
    if blocked {
        drag.held = false;
    }
    for event in events.read() {
        match event {
            WindowEvent::WindowFocused(e) if e.window == id && !e.focused => {
                *drag = SpaceDrag::default();
            }
            WindowEvent::CursorMoved(e) if e.window == id => drag.pointer = Some(e.position),
            WindowEvent::CursorLeft(e) if e.window == id => drag.pointer = None,
            WindowEvent::KeyboardInput(e)
                if e.window == id && e.key_code == KeyCode::Space && !e.repeat =>
            {
                drag.held = !blocked && e.state.is_pressed();
            }
            WindowEvent::MouseButtonInput(e) if e.window == id && e.button == MouseButton::Left => {
                if e.state.is_pressed() {
                    drag.captured = drag.held
                        && !drag.pointer.or(window.cursor_position()).is_some_and(|p| {
                            search.as_ref().is_some_and(|s| s.covers(p, window.width()))
                        });
                }
                if drag.captured {
                    e.button = MouseButton::Middle;
                    // Space can be released before the mouse button.
                    drag.captured = e.state.is_pressed();
                }
            }
            _ => {}
        }
    }
}

/// Track modifiers in event order, including press, scroll and release in one frame.
#[derive(Default)]
pub(super) struct Keys(ButtonInput<KeyCode>);

impl Keys {
    pub(super) fn update(&mut self, input: &KeyboardInput, typing: bool) {
        let key = input.key_code;
        if CTRL.contains(&key)
            || SHIFT.contains(&key)
            || ALT.contains(&key)
            || key == KeyCode::Space
        {
            if input.state.is_pressed() && !(typing && key == KeyCode::Space) {
                self.0.press(key);
            } else {
                self.0.reset(key);
            }
        }
    }

    pub(super) fn space(&self) -> bool {
        self.0.pressed(KeyCode::Space)
    }

    pub(super) fn zoom(&self, input: &KeyboardInput, scale: f32) -> Option<f32> {
        if !input.state.is_pressed() || !self.0.any_pressed(CTRL) || self.0.any_pressed(ALT) {
            return None;
        }
        let symbol = match &input.logical_key {
            Key::Character(text) => text.as_str(),
            _ => "",
        };
        let new_scale = match (symbol, input.key_code) {
            ("+", _) | (_, KeyCode::Equal | KeyCode::NumpadAdd) => scale / ZOOM_STEP,
            ("-", _) | (_, KeyCode::Minus | KeyCode::NumpadSubtract) => scale * ZOOM_STEP,
            ("0", _) | (_, KeyCode::Digit0 | KeyCode::Numpad0) => 1.0,
            _ => return None,
        };
        Some(new_scale.clamp(MIN_SCALE, MAX_SCALE))
    }

    pub(super) fn wheel(&self, scroll: &MouseWheel, scale_factor: f32) -> CanvasMotion {
        let delta = Vec2::new(scroll.x, scroll.y);
        let points = match scroll.unit {
            MouseScrollUnit::Line => delta * POINTS_PER_LINE,
            MouseScrollUnit::Pixel => delta / scale_factor,
        };
        if self.0.any_pressed(CTRL) {
            let distance = if points.y != 0.0 { points.y } else { points.x };
            return CanvasMotion::Zoom((distance * (0.12 / POINTS_PER_LINE)).exp());
        }
        if self.0.any_pressed(SHIFT) {
            // Some drivers already redirect Shift + wheel onto the horizontal axis.
            let x = if points.x != 0.0 { points.x } else { points.y };
            return CanvasMotion::Pan(Vec2::X * x);
        }
        // Windows and X11 can report a touchpad as a line-based wheel.
        // Space allows two-axis scrolling even on these devices.
        if self.space() || scroll.unit == MouseScrollUnit::Pixel || scroll.x != 0.0 {
            CanvasMotion::Pan(points)
        } else {
            CanvasMotion::Zoom((scroll.y * 0.12).exp())
        }
    }
}
