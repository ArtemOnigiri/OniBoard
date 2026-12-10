//! A video without sound can go on the board as an ordinary video or as a GIF: a video that
//! plays in a loop without controls. Imported silent videos wait here for that choice.

use std::collections::VecDeque;

use bevy::{
    picking::hover::Hovered,
    prelude::*,
    ui::Pressed,
    ui_widgets::{Activate, Button},
    window::{PrimaryWindow, WindowEvent},
};

use super::PreparedPlacement;
use crate::canvas::{
    CanvasCamera,
    board_images::{BoardImages, ImageLayers},
    history::ImageHistory,
    settings_menu::{BUTTON, FOREGROUND, MUTED, SettingsInput, SettingsMenu, label},
    setup_canvas,
};

/// Silent videos in the order they were imported, the first one shown in the dialog.
#[derive(Resource, Default)]
pub(super) struct VideoChoices(VecDeque<PreparedPlacement>);

impl VideoChoices {
    pub(super) fn push(&mut self, video: PreparedPlacement) {
        self.0.push_back(video);
    }

    /// The videos still waiting, for inserting them as they are when the app closes.
    pub(super) fn take_all(&mut self) -> VecDeque<PreparedPlacement> {
        std::mem::take(&mut self.0)
    }

    fn choose(
        &mut self,
        choice: Choice,
        images: &mut BoardImages,
        layers: &mut ImageLayers,
        history: &mut ImageHistory,
    ) {
        if let Some(video) = self.0.pop_front() {
            video.insert(matches!(choice, Choice::Gif), images, layers, history);
        }
    }
}

#[derive(Component, Clone, Copy)]
enum Choice {
    Video,
    Gif,
}

#[derive(Component)]
struct DialogRoot;

#[derive(Component)]
struct WaitingText;

pub(super) fn build(app: &mut App) {
    app.init_resource::<VideoChoices>()
        .add_systems(Startup, spawn_dialog.after(setup_canvas))
        // Before the settings menu, so that Escape answers the dialog instead of opening the menu.
        .add_systems(First, choose_with_escape.before(SettingsInput))
        .add_systems(
            Update,
            (
                sync_dialog.run_if(resource_changed::<VideoChoices>),
                style_buttons,
            ),
        );
}

fn spawn_dialog(mut commands: Commands, camera: Single<Entity, With<CanvasCamera>>) {
    commands
        .spawn((
            DialogRoot,
            UiTargetCamera(*camera),
            // Under the settings menu, which can open over it.
            GlobalZIndex(i32::MAX - 1),
            Node {
                display: Display::None,
                position_type: PositionType::Absolute,
                left: px(0),
                top: px(0),
                width: percent(100),
                height: percent(100),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                padding: UiRect::all(px(16)),
                ..default()
            },
            BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.64)),
        ))
        .with_children(|root| {
            root.spawn((
                Node {
                    width: percent(100),
                    max_width: px(420),
                    padding: UiRect::all(px(24)),
                    border: UiRect::all(px(1)),
                    border_radius: BorderRadius::all(px(12)),
                    flex_direction: FlexDirection::Column,
                    row_gap: px(14),
                    ..default()
                },
                BackgroundColor(Color::srgb_u8(39, 42, 49)),
                BorderColor::all(Color::srgb_u8(67, 72, 84)),
            ))
            .with_children(|panel| {
                panel.spawn(label("This video has no sound", 22.0, FOREGROUND));
                panel.spawn(label(
                    "Insert it as a video with playback controls, or as a GIF that plays in a loop.",
                    15.0,
                    MUTED,
                ));
                panel.spawn((WaitingText, label("", 15.0, MUTED)));
                panel
                    .spawn(Node {
                        justify_content: JustifyContent::FlexEnd,
                        column_gap: px(8),
                        ..default()
                    })
                    .with_children(|buttons| {
                        spawn_button(buttons, "Video", Choice::Video);
                        spawn_button(buttons, "GIF", Choice::Gif);
                    });
            });
        });
}

fn spawn_button(parent: &mut ChildSpawnerCommands, text: &str, choice: Choice) {
    parent
        .spawn((
            choice,
            Button,
            Hovered::default(),
            Node {
                padding: UiRect::axes(px(15), px(8)),
                border_radius: BorderRadius::all(px(6)),
                ..default()
            },
            BackgroundColor(BUTTON),
        ))
        .with_child(label(text, 15.0, FOREGROUND))
        .observe(on_choice);
}

fn on_choice(
    activate: On<Activate>,
    buttons: Query<&Choice>,
    mut choices: ResMut<VideoChoices>,
    mut images: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut history: ResMut<ImageHistory>,
) {
    if let Ok(&choice) = buttons.get(activate.entity) {
        choices.choose(choice, &mut images, &mut layers, &mut history);
    }
}

/// Escape inserts the video as it is.
fn choose_with_escape(
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    mut events: MessageReader<WindowEvent>,
    menu: Option<Res<SettingsMenu>>,
    mut choices: ResMut<VideoChoices>,
    mut images: ResMut<BoardImages>,
    mut layers: ResMut<ImageLayers>,
    mut history: ResMut<ImageHistory>,
) {
    let (window_entity, window) = *window;
    let menu_open = menu.is_some_and(|menu| menu.is_open());
    for event in events.read() {
        if let WindowEvent::KeyboardInput(key) = event
            && key.window == window_entity
            && window.focused
            && key.state.is_pressed()
            && !key.repeat
            && key.key_code == KeyCode::Escape
            && !menu_open
            && !choices.0.is_empty()
        {
            choices.choose(Choice::Video, &mut images, &mut layers, &mut history);
        }
    }
}

fn sync_dialog(
    choices: Res<VideoChoices>,
    menu: Option<ResMut<SettingsMenu>>,
    mut root: Single<&mut Node, With<DialogRoot>>,
    mut waiting: Single<&mut Text, With<WaitingText>>,
) {
    let open = !choices.0.is_empty();
    if let Some(mut menu) = menu {
        menu.set_dialog(open);
    }
    root.display = if open { Display::Flex } else { Display::None };
    let others = choices.0.len().saturating_sub(1);
    waiting.set_if_neq(Text::new(match others {
        0 => String::new(),
        1 => "One more silent video is waiting.".into(),
        count => format!("{count} more silent videos are waiting."),
    }));
}

fn style_buttons(mut buttons: Query<(&Hovered, Has<Pressed>, &mut BackgroundColor), With<Choice>>) {
    for (hovered, pressed, mut background) in &mut buttons {
        background.set_if_neq(BackgroundColor(if pressed {
            Color::srgb_u8(59, 71, 94)
        } else if hovered.get() {
            Color::srgb_u8(72, 78, 94)
        } else {
            BUTTON
        }));
    }
}
