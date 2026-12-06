use bevy::{
    input::mouse::MouseScrollUnit,
    picking::{events::PointerScroll, hover::Hovered},
    prelude::*,
    ui::{Pressed, ScrollPosition},
    ui_widgets::{Activate, Button},
    window::PrimaryWindow,
};

use super::{CameraFlight, Status, VoiceSearch, matches_asset};
use crate::canvas::{
    CanvasCamera, board_images::BoardImages, persistence::RESULT_COUNT, settings_menu::SettingsMenu,
};

const MAX_WIDTH: f32 = 224.0;
const ACTIVITY_WIDTH: f32 = 76.0;
const HEADER_HEIGHT: f32 = 32.0;
const PADDING: f32 = 10.0;
const GAP: f32 = 8.0;
const TRANSCRIPT_MAX_HEIGHT: f32 = 68.0;
const NORMAL: Color = Color::srgb_u8(48, 52, 61);
const HOVERED: Color = Color::srgb_u8(67, 74, 88);
const PRESSED: Color = Color::srgb_u8(85, 96, 117);
const FOREGROUND: Color = Color::srgb_u8(237, 239, 244);
const MUTED: Color = Color::srgb_u8(175, 181, 193);
const RECORDING: Color = Color::srgb_u8(244, 94, 94);

pub(super) fn width(window_width: f32, status: &Status) -> f32 {
    let width = if status.is_busy() {
        ACTIVITY_WIDTH
    } else {
        MAX_WIDTH
    };
    width.min(window_width * 0.5)
}

pub(super) fn height(status: &Status) -> Option<f32> {
    match status {
        Status::Results { hits, .. } if hits.is_empty() => Some(160.0),
        Status::Results { .. } => None,
        Status::Notice(_) => Some(110.0),
        _ => Some(HEADER_HEIGHT + 2.0 * PADDING),
    }
}

#[derive(Component)]
pub(super) struct Panel;

#[derive(Component)]
pub(super) struct NoticeText;

#[derive(Component)]
pub(super) struct TranscriptViewport;

#[derive(Component)]
pub(super) struct TranscriptText;

#[derive(Component)]
pub(super) struct Activity;

#[derive(Component)]
pub(super) enum PanelButton {
    Close,
    Hit(usize),
}

#[derive(Component)]
pub(super) struct Thumbnail(usize);

pub(super) fn spawn(mut commands: Commands, camera: Single<Entity, With<CanvasCamera>>) {
    commands
        .spawn((
            Panel,
            UiTargetCamera(*camera),
            GlobalZIndex(i32::MAX - 1),
            Node {
                display: Display::None,
                position_type: PositionType::Absolute,
                left: px(0),
                top: px(0),
                width: px(MAX_WIDTH),
                height: percent(100),
                flex_direction: FlexDirection::Column,
                padding: UiRect::all(px(PADDING)),
                row_gap: px(GAP),
                overflow: Overflow::clip(),
                ..default()
            },
            BackgroundColor(Color::srgb_u8(32, 35, 42)),
        ))
        .with_children(|panel| {
            panel
                .spawn(Node {
                    height: px(HEADER_HEIGHT),
                    flex_shrink: 0.0,
                    justify_content: JustifyContent::SpaceBetween,
                    align_items: AlignItems::Center,
                    column_gap: px(GAP),
                    ..default()
                })
                .with_children(|header| {
                    header.spawn((
                        Activity,
                        Node {
                            display: Display::None,
                            width: px(8),
                            height: px(8),
                            border: UiRect::all(px(2)),
                            border_radius: BorderRadius::MAX,
                            flex_shrink: 0.0,
                            ..default()
                        },
                        BackgroundColor(Color::NONE),
                        BorderColor::all(MUTED),
                        Pickable::IGNORE,
                    ));
                    header
                        .spawn((
                            PanelButton::Close,
                            Button,
                            Hovered::default(),
                            Node {
                                width: px(32),
                                height: px(HEADER_HEIGHT),
                                margin: UiRect::left(Val::Auto),
                                flex_shrink: 0.0,
                                align_items: AlignItems::Center,
                                justify_content: JustifyContent::Center,
                                border_radius: BorderRadius::all(px(6)),
                                ..default()
                            },
                            BackgroundColor(Color::NONE),
                        ))
                        .with_child(label("×", 22.0, FOREGROUND))
                        .observe(activate);
                });
            panel
                .spawn((
                    TranscriptViewport,
                    ScrollPosition::default(),
                    Node {
                        display: Display::None,
                        flex_shrink: 0.0,
                        flex_direction: FlexDirection::Column,
                        width: percent(100),
                        overflow: Overflow::scroll_y(),
                        ..default()
                    },
                ))
                .with_child((
                    TranscriptText,
                    label("", 16.0, FOREGROUND),
                    TextLayout::linebreak(LineBreak::WordOrCharacter),
                    Node {
                        flex_shrink: 0.0,
                        ..default()
                    },
                ))
                .observe(scroll_transcript);
            panel.spawn((
                NoticeText,
                label("", 14.0, MUTED),
                Node {
                    display: Display::None,
                    width: percent(100),
                    ..default()
                },
            ));
            for index in 0..RESULT_COUNT {
                panel
                    .spawn((
                        PanelButton::Hit(index),
                        Button,
                        Hovered::default(),
                        Node {
                            display: Display::None,
                            height: px(112),
                            flex_shrink: 0.0,
                            align_items: AlignItems::Center,
                            justify_content: JustifyContent::Center,
                            border_radius: BorderRadius::all(px(6)),
                            overflow: Overflow::clip(),
                            ..default()
                        },
                        BackgroundColor(NORMAL),
                    ))
                    .with_child((
                        Thumbnail(index),
                        ImageNode::default(),
                        Node {
                            display: Display::None,
                            ..default()
                        },
                        Pickable::IGNORE,
                    ))
                    .observe(activate);
            }
        });
}

fn label(text: &str, size: f32, color: Color) -> impl Bundle {
    (
        Text::new(text),
        TextFont::from_font_size(size),
        TextColor(color),
        Pickable::IGNORE,
    )
}

fn scroll_transcript(
    event: On<PointerScroll>,
    window: Single<&Window, With<PrimaryWindow>>,
    mut transcripts: Query<(&ComputedNode, &mut ScrollPosition), With<TranscriptViewport>>,
) {
    let Ok((node, mut position)) = transcripts.get_mut(event.entity) else {
        return;
    };
    let delta = match event.unit {
        MouseScrollUnit::Line => event.y * 24.0,
        MouseScrollUnit::Pixel => event.y / window.scale_factor(),
    };
    let max = (node.content_size().y - node.size().y).max(0.0) * node.inverse_scale_factor();
    position.0.y = (position.0.y - delta).clamp(0.0, max);
}

fn activate(
    event: On<Activate>,
    buttons: Query<&PanelButton>,
    settings: Res<SettingsMenu>,
    board: Res<BoardImages>,
    mut search: ResMut<VoiceSearch>,
    mut flight: ResMut<CameraFlight>,
) {
    if settings.blocks_board_input() || search.status.is_none() {
        return;
    }
    match buttons.get(event.entity) {
        Ok(PanelButton::Close) => search.status = None,
        Ok(&PanelButton::Hit(index)) => {
            if let Some(Status::Results { hits, .. }) = &search.status
                && let Some(hit) = hits.get(index)
                && matches_asset(&board, hit.id, &hit.asset)
            {
                flight.start(hit.id);
            }
        }
        Err(_) => {}
    }
}

pub(super) fn sync(
    search: Res<VoiceSearch>,
    window: Single<&Window, With<PrimaryWindow>>,
    board: Res<BoardImages>,
    mut ui: ParamSet<(
        Single<&mut Node, With<Panel>>,
        Single<(&mut Text, &mut Node), With<NoticeText>>,
        Single<(&mut Node, &mut BorderColor, &mut BackgroundColor), With<Activity>>,
        Query<(&PanelButton, &mut Node)>,
        Query<(&Thumbnail, &mut Node, &mut ImageNode)>,
        Single<&mut Text, With<TranscriptText>>,
        Single<(&mut Node, &mut ScrollPosition), With<TranscriptViewport>>,
    )>,
    mut last: Local<(Vec2, u64)>,
) {
    let view = (window.size(), board.revision());
    if !search.is_changed() && *last == view {
        return;
    }
    *last = view;
    let mut panel = ui.p0();
    let status = search.status.as_ref();
    show(&mut panel, status.is_some());
    let panel_width = status.map_or(MAX_WIDTH, |status| width(window.width(), status));
    let panel_height = status.and_then(height).map_or(percent(100), px);
    panel
        .reborrow()
        .map_unchanged(|node| &mut node.width)
        .set_if_neq(px(panel_width));
    panel
        .reborrow()
        .map_unchanged(|node| &mut node.height)
        .set_if_neq(panel_height);

    let (message, transcript, hits) = match status {
        Some(Status::Notice(text)) => (*text, "", &[][..]),
        Some(Status::Results { transcript, hits }) => {
            let mut current = hits
                .iter()
                .filter(|hit| matches_asset(&board, hit.id, &hit.asset));
            let message = if current.clone().next().is_none() {
                "No matches."
            } else if current.any(|hit| hit.thumbnail.is_some()) {
                ""
            } else {
                "No previews."
            };
            (message, transcript.as_str(), hits.as_slice())
        }
        _ => ("", "", &[][..]),
    };
    let (mut text, mut node) = ui.p1().into_inner();
    show(&mut node, !message.is_empty());
    if text.0 != message {
        text.0 = message.to_owned();
    }
    let (mut indicator, mut border, mut fill) = ui.p2().into_inner();
    show(&mut indicator, status.is_some_and(Status::is_busy));
    let recording = matches!(status, Some(Status::Listening));
    border.set_if_neq(BorderColor::all(if recording { RECORDING } else { MUTED }));
    fill.set_if_neq(BackgroundColor(if recording {
        RECORDING
    } else {
        Color::NONE
    }));

    let transcript_height = ((window.height() - HEADER_HEIGHT - 2.0 * PADDING - GAP).max(0.0)
        * 0.35)
        .min(TRANSCRIPT_MAX_HEIGHT);
    let mut query = ui.p5();
    let changed = query.0 != transcript;
    if changed {
        query.0 = transcript.to_owned();
    }
    let (mut viewport, mut scroll) = ui.p6().into_inner();
    show(&mut viewport, !transcript.is_empty());
    viewport
        .map_unchanged(|node| &mut node.max_height)
        .set_if_neq(px(transcript_height));
    if changed {
        scroll.0 = Vec2::ZERO;
    }

    let tile_width = (panel_width - 2.0 * PADDING).max(0.0);
    let reserved_for_transcript = if transcript.is_empty() {
        0.0
    } else {
        transcript_height + GAP
    };
    let height_for_tiles = (window.height()
        - HEADER_HEIGHT
        - 2.0 * PADDING
        - RESULT_COUNT as f32 * GAP
        - reserved_for_transcript)
        .max(0.0);
    let tile_height = (height_for_tiles / RESULT_COUNT as f32).min(112.0);
    let current_hit = |index: usize| {
        hits.get(index)
            .filter(|hit| hit.thumbnail.is_some() && matches_asset(&board, hit.id, &hit.asset))
    };
    for (button, mut node) in &mut ui.p3() {
        if let PanelButton::Hit(index) = *button {
            show(&mut node, current_hit(index).is_some());
            node.map_unchanged(|node| &mut node.height)
                .set_if_neq(px(tile_height));
        }
    }
    for (&Thumbnail(index), mut node, image) in &mut ui.p4() {
        let thumbnail = current_hit(index).and_then(|hit| hit.thumbnail.as_ref());
        show(&mut node, thumbnail.is_some());
        if let Some((handle, size)) = thumbnail {
            let scale = (tile_width / size.x).min(tile_height / size.y).min(1.0);
            node.reborrow()
                .map_unchanged(|node| &mut node.width)
                .set_if_neq(px(size.x * scale));
            node.map_unchanged(|node| &mut node.height)
                .set_if_neq(px(size.y * scale));
            image
                .map_unchanged(|image| &mut image.image)
                .set_if_neq(handle.clone());
        } else {
            image
                .map_unchanged(|image| &mut image.image)
                .set_if_neq(ImageNode::default().image);
        }
    }
}

fn show(node: &mut Mut<Node>, visible: bool) {
    node.reborrow()
        .map_unchanged(|node| &mut node.display)
        .set_if_neq(if visible {
            Display::Flex
        } else {
            Display::None
        });
}

pub(super) fn style(
    mut buttons: Query<(&PanelButton, &Hovered, Has<Pressed>, &mut BackgroundColor)>,
) {
    for (button, hovered, pressed, mut background) in &mut buttons {
        background.set_if_neq(BackgroundColor(if pressed {
            PRESSED
        } else if hovered.get() {
            HOVERED
        } else if matches!(button, PanelButton::Close) {
            Color::NONE
        } else {
            NORMAL
        }));
    }
}
