//! The colour panel at the bottom of the window while the brush is on or text is being coloured.
//! Its layout is fixed, so presses on it are told from strokes and board presses by geometry alone.

use bevy::{input_focus::AcquireFocus, prelude::*, window::PrimaryWindow};

use super::Brush;
use crate::canvas::text::TextTool;

/// Six hue families, a light tint above a deeper tone of each: neutrals, reds, warm yellows and
/// oranges, greens, blues and violets.
pub(in crate::canvas) const PALETTE: [[u8; 4]; SWATCHES] = [
    [245, 243, 238, 255], // chalk
    [255, 138, 128, 255], // coral
    [255, 209, 102, 255], // honey
    [140, 233, 154, 255], // mint
    [116, 192, 252, 255], // sky
    [208, 162, 247, 255], // lilac
    [52, 52, 60, 255],    // graphite
    [230, 57, 70, 255],   // crimson
    [244, 132, 95, 255],  // tangerine
    [46, 204, 113, 255],  // emerald
    [58, 134, 255, 255],  // azure
    [142, 92, 247, 255],  // violet
];
pub(super) const DEFAULT_COLOR: [u8; 4] = PALETTE[9];

const SWATCHES: usize = 12;
const COLUMNS: usize = 6;
const ROWS: usize = SWATCHES / COLUMNS;
/// Sizes in logical pixels.
const SWATCH: f32 = 24.0;
const GAP: f32 = 8.0;
const PADDING: f32 = 10.0;
const MARGIN: f32 = 16.0;
const PANEL_BORDER: f32 = 1.0;
const PANEL_RADIUS: f32 = 14.0;
const PANEL_SIZE: Vec2 = Vec2::new(
    COLUMNS as f32 * SWATCH + (COLUMNS - 1) as f32 * GAP + 2.0 * PADDING,
    ROWS as f32 * SWATCH + (ROWS - 1) as f32 * GAP + 2.0 * PADDING,
);
const PANEL_COLOR: Color = Color::srgba(0.13, 0.13, 0.15, 0.96);
const PANEL_BORDER_COLOR: Color = Color::srgba(1.0, 1.0, 1.0, 0.08);
const SWATCH_BORDER_COLOR: Color = Color::srgba(1.0, 1.0, 1.0, 0.14);
const RING_WIDTH: f32 = 2.0;
const RING_OFFSET: f32 = 2.0;
const SELECTED_RING: Color = Color::srgb(0.96, 0.96, 0.94);
const HOVER_RING: Color = Color::srgba(1.0, 1.0, 1.0, 0.35);

/// The panel's area in window coordinates.
pub(in crate::canvas) fn panel_rect(window: Vec2) -> Rect {
    Rect::from_center_size(
        Vec2::new(window.x * 0.5, window.y - MARGIN - PANEL_SIZE.y * 0.5),
        PANEL_SIZE,
    )
}

/// The swatch under `point`, counting half of each gap towards its neighbours.
pub(in crate::canvas) fn swatch_at(window: Vec2, point: Vec2) -> Option<usize> {
    let local = point - panel_rect(window).min - PADDING;
    let cell = ((local + GAP * 0.5) / (SWATCH + GAP)).floor();
    let inside = cell.cmpge(Vec2::ZERO).all() && cell.x < COLUMNS as f32 && cell.y < ROWS as f32;
    inside.then(|| cell.y as usize * COLUMNS + cell.x as usize)
}

#[derive(Component)]
pub(super) struct PalettePanel;

#[derive(Component)]
pub(super) struct Swatch(usize);

pub(super) fn spawn_palette(commands: &mut Commands, camera: Entity) {
    commands
        .spawn((
            PalettePanel,
            Node {
                position_type: PositionType::Absolute,
                left: Val::ZERO,
                right: Val::ZERO,
                bottom: Val::Px(MARGIN),
                justify_content: JustifyContent::Center,
                ..default()
            },
            GlobalZIndex(i32::MAX - 2),
            UiTargetCamera(camera),
            Visibility::Hidden,
            Pickable::IGNORE,
        ))
        .with_children(|container| {
            container
                .spawn((
                    Node {
                        width: Val::Px(PANEL_SIZE.x),
                        height: Val::Px(PANEL_SIZE.y),
                        // Sizes include the border, so it comes out of the padding.
                        padding: UiRect::all(Val::Px(PADDING - PANEL_BORDER)),
                        border: UiRect::all(Val::Px(PANEL_BORDER)),
                        border_radius: BorderRadius::all(Val::Px(PANEL_RADIUS)),
                        flex_direction: FlexDirection::Column,
                        row_gap: Val::Px(GAP),
                        ..default()
                    },
                    BackgroundColor(PANEL_COLOR),
                    BorderColor::all(PANEL_BORDER_COLOR),
                ))
                // Presses on the panel keep the keyboard on the text block being coloured.
                .observe(|mut press: On<AcquireFocus>| press.propagate(false))
                .with_children(|panel| {
                    for row in 0..ROWS {
                        panel
                            .spawn((
                                Node {
                                    flex_direction: FlexDirection::Row,
                                    column_gap: Val::Px(GAP),
                                    ..default()
                                },
                                Pickable::IGNORE,
                            ))
                            .with_children(|row_node| {
                                for column in 0..COLUMNS {
                                    let index = row * COLUMNS + column;
                                    let [red, green, blue, alpha] = PALETTE[index];
                                    row_node.spawn((
                                        Swatch(index),
                                        Node {
                                            width: Val::Px(SWATCH),
                                            height: Val::Px(SWATCH),
                                            flex_shrink: 0.0,
                                            border: UiRect::all(Val::Px(1.0)),
                                            border_radius: BorderRadius::MAX,
                                            ..default()
                                        },
                                        BackgroundColor(Color::srgba_u8(red, green, blue, alpha)),
                                        BorderColor::all(SWATCH_BORDER_COLOR),
                                        Outline::new(
                                            Val::Px(RING_WIDTH),
                                            Val::Px(RING_OFFSET),
                                            Color::NONE,
                                        ),
                                        Pickable::IGNORE,
                                    ));
                                }
                            });
                    }
                });
        });
}

/// Shows the panel while the brush is on or text is being coloured, and rings the current
/// colour and the hovered one.
pub(super) fn show_palette(
    window: Single<&Window, With<PrimaryWindow>>,
    brush: Res<Brush>,
    text: Option<Res<TextTool>>,
    mut panel: Single<&mut Visibility, With<PalettePanel>>,
    mut swatches: Query<(&Swatch, &mut Outline)>,
) {
    let text_color = text.and_then(|text| text.palette());
    let shown = brush.active || text_color.is_some();
    panel.set_if_neq(if shown {
        Visibility::Inherited
    } else {
        Visibility::Hidden
    });
    if !shown {
        return;
    }
    let current = if brush.active {
        Some(brush.color)
    } else {
        text_color.flatten()
    };
    let hovered = brush
        .pointer
        .filter(|_| brush.stroke.is_none() && window.focused)
        .and_then(|pointer| swatch_at(window.size(), pointer));
    for (swatch, mut outline) in &mut swatches {
        let color = if Some(PALETTE[swatch.0]) == current {
            SELECTED_RING
        } else if hovered == Some(swatch.0) {
            HOVER_RING
        } else {
            Color::NONE
        };
        if outline.color != color {
            outline.color = color;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_swatches_by_position_in_the_bottom_centre_panel() {
        let window = Vec2::new(800.0, 600.0);
        let panel = panel_rect(window);
        assert_eq!(panel.center().x, 400.0);
        assert_eq!(panel.max.y, 600.0 - MARGIN);

        let first = panel.min + PADDING + SWATCH * 0.5;
        assert_eq!(swatch_at(window, first), Some(0));
        assert_eq!(
            swatch_at(window, first + Vec2::X * (SWATCH + GAP) * 5.0),
            Some(5)
        );
        assert_eq!(
            swatch_at(window, first + (SWATCH + GAP) * Vec2::new(3.0, 1.0)),
            Some(9)
        );
        assert_eq!(swatch_at(window, panel.min + 1.0), None);
        assert_eq!(swatch_at(window, panel.max - 1.0), None);
        assert_eq!(swatch_at(window, Vec2::new(400.0, 100.0)), None);
    }
}
