//! Code-editor clicks in the shader source: a double click selects one identifier, so
//! `iResolution.xy` is two words, and further clicks keep that selection instead of
//! selecting the whole source. Dragging after a double click extends it by whole words.
//!
//! Bevy counts every press on the input within its multi-click interval, wherever it
//! lands, so clicks on two different lines would make a double click. Presses here only
//! add up while the pointer stays near the previous one.

use std::ops::Range;

use bevy::{
    clipboard::Clipboard,
    input::keyboard::Key,
    picking::{
        events::{PointerDrag, PointerPress},
        pointer::PointerButton,
    },
    prelude::*,
    text::{EditableText, FontCx, LayoutCx, TextEdit},
    ui::{ComputedUiRenderTargetInfo, UiGlobalTransform},
};

/// How far, in editor target pixels, a press may land from the previous one to continue
/// a multi-click.
const MULTI_CLICK_DISTANCE: f32 = 8.0;

/// Click counting of one editor input.
#[derive(Component, Default)]
pub(super) struct EditorClicks {
    last_press: Option<Vec2>,
    count: u8,
    /// The word a multi-click selected; dragging from it extends the selection by words.
    word: Option<Range<usize>>,
}

/// Runs after Bevy's text input observer, which has already queued an edit for its own
/// click count.
pub(super) fn on_editor_press(
    press: On<PointerPress>,
    mut texts: Query<(
        &mut EditableText,
        &mut EditorClicks,
        &ComputedNode,
        &ComputedUiRenderTargetInfo,
        &UiGlobalTransform,
    )>,
    keys: Res<ButtonInput<Key>>,
    ui_scale: Res<UiScale>,
    mut fonts: ResMut<FontCx>,
    mut layout: ResMut<LayoutCx>,
    mut clipboard: ResMut<Clipboard>,
) {
    if press.button != PointerButton::Primary {
        return;
    }
    let Ok((mut text, mut clicks, node, target, transform)) = texts.get_mut(press.entity) else {
        return;
    };
    let position = press.pointer.position;
    let near = clicks
        .last_press
        .is_some_and(|last| last.distance(position) <= MULTI_CLICK_DISTANCE);
    let count = if press.count > 1 && near {
        clicks.count.saturating_add(1)
    } else {
        1
    };
    clicks.last_press = Some(position);
    clicks.count = count;
    if count == 1 {
        clicks.word = None;
    }
    if press.count == 1 || text.is_composing() || text.pending_paste.is_some() {
        return;
    }
    // Bevy queues a multi-click edit only for presses inside the text area.
    if !matches!(
        text.pending_edits.last(),
        Some(TextEdit::SelectWordAtPoint(_) | TextEdit::SelectAll)
    ) {
        return;
    }
    text.pending_edits.pop();
    let Some(point) = transform.try_inverse().map(|inverse| {
        let local = inverse.transform_point2(position * target.scale_factor() / ui_scale.0);
        local - node.content_box().min + text.viewport.offset
    }) else {
        return;
    };
    match count {
        1 => text.pending_edits.push(if keys.pressed(Key::Shift) {
            TextEdit::ShiftClickExtension(point)
        } else {
            TextEdit::MoveToPoint(point)
        }),
        2 => {
            let word = word_at_point(&mut text, point, &mut fonts, &mut layout, &mut clipboard);
            text.editor
                .driver(&mut fonts, &mut layout)
                .select_byte_range(word.start, word.end);
            clicks.word = Some(word);
        }
        // Further clicks keep the selected word.
        _ => {}
    }
}

/// Runs after Bevy's drag observer, which extends the selection by characters from its
/// anchor and so would cut a double-clicked word at the pointer.
pub(super) fn on_editor_drag(
    drag: On<PointerDrag>,
    mut texts: Query<(&mut EditableText, &EditorClicks)>,
    mut fonts: ResMut<FontCx>,
    mut layout: ResMut<LayoutCx>,
    mut clipboard: ResMut<Clipboard>,
) {
    if drag.button != PointerButton::Primary {
        return;
    }
    let Ok((mut text, clicks)) = texts.get_mut(drag.entity) else {
        return;
    };
    let Some(word) = clicks.word.clone() else {
        return;
    };
    if text.is_composing() || text.pending_paste.is_some() {
        return;
    }
    let Some(&TextEdit::ExtendSelectionToPoint(point)) = text.pending_edits.last() else {
        return;
    };
    text.pending_edits.pop();
    let target = word_at_point(&mut text, point, &mut fonts, &mut layout, &mut clipboard);
    let (anchor, focus) = extend_by_words(&word, &target);
    text.editor
        .driver(&mut fonts, &mut layout)
        .select_byte_range(anchor, focus);
}

/// The selection `(anchor, focus)` that covers both the double-clicked `word` and the
/// `target` word under the pointer, with the focus on the pointer's side.
fn extend_by_words(word: &Range<usize>, target: &Range<usize>) -> (usize, usize) {
    if target.start < word.start {
        (word.end, target.start)
    } else {
        (word.start, target.end.max(word.end))
    }
}

/// Applies the queued edits, then finds the word under `point` in text coordinates.
fn word_at_point(
    text: &mut EditableText,
    point: Vec2,
    fonts: &mut FontCx,
    layout: &mut LayoutCx,
    clipboard: &mut Clipboard,
) -> Range<usize> {
    text.apply_pending_edits(fonts, layout, clipboard, |_| true);
    let mut driver = text.editor.driver(fonts, layout);
    driver.move_to_point(point.x, point.y);
    let caret = driver.editor.raw_selection().focus().index();
    // The caret lands on the nearer edge of the clicked character.
    let clicked_left = driver
        .editor
        .cursor_geometry(1.0)
        .is_some_and(|caret| (caret.x0 + caret.x1) as f32 * 0.5 > point.x);
    word_at(driver.editor.raw_text(), caret, clicked_left)
}

#[derive(PartialEq, Eq)]
enum Class {
    Identifier,
    Space,
    Other,
}

fn class(c: char) -> Class {
    if c.is_alphanumeric() || c == '_' {
        Class::Identifier
    } else if c == ' ' || c == '\t' {
        Class::Space
    } else {
        Class::Other
    }
}

/// The byte range of the identifier or the run of spaces under a click next to `caret`,
/// or the single punctuation character clicked. `clicked_left` tells that the click was
/// on the character before the caret.
fn word_at(source: &str, caret: usize, clicked_left: bool) -> Range<usize> {
    let previous = source[..caret].char_indices().next_back();
    let mut index = match previous {
        Some((index, _)) if clicked_left => index,
        _ => caret,
    };
    // Clicks past the end of a line pick its last character.
    if matches!(source[index..].chars().next(), None | Some('\n')) {
        match source[..index].char_indices().next_back() {
            Some((before, c)) if c != '\n' => index = before,
            _ => return caret..caret,
        }
    }
    let clicked = source[index..].chars().next().unwrap_or_default();
    let kind = class(clicked);
    if kind == Class::Other {
        return index..index + clicked.len_utf8();
    }
    let start = source[..index]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| class(c) == kind)
        .last()
        .map_or(index, |(start, _)| start);
    let end = source[index..]
        .char_indices()
        .find(|&(_, c)| class(c) != kind)
        .map_or(source.len(), |(offset, _)| index + offset);
    start..end
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Selects the word for a caret at `|`, rendering the selection with `[` and `]`.
    fn select(marked: &str, clicked_left: bool) -> String {
        let caret = marked.find('|').unwrap();
        let source = marked.replace('|', "");
        let word = word_at(&source, caret, clicked_left);
        let mut result = source;
        result.insert(word.end, ']');
        result.insert(word.start, '[');
        result
    }

    #[test]
    fn a_dot_separates_words() {
        assert_eq!(select("iReso|lution.xy", false), "[iResolution].xy");
        assert_eq!(select("iResolution.|xy", false), "iResolution.[xy]");
        assert_eq!(select("iResolution|.xy", true), "[iResolution].xy");
        assert_eq!(select("iResolution|.xy", false), "iResolution[.]xy");
        assert_eq!(select("uv.x|y", true), "uv.[xy]");
    }

    #[test]
    fn identifiers_keep_digits_and_underscores() {
        assert_eq!(select("vec|3 board_color2;", false), "[vec3] board_color2;");
        assert_eq!(select("vec3 board_co|lor2;", true), "vec3 [board_color2];");
    }

    #[test]
    fn spaces_and_punctuation() {
        assert_eq!(select("a  | b", false), "a[   ]b");
        assert_eq!(select("f(|x)", true), "f[(]x)");
        assert_eq!(select("1.0|);", false), "1.0[)];");
    }

    #[test]
    fn dragging_extends_the_double_clicked_word_by_words() {
        let word = 10..15;
        assert_eq!(extend_by_words(&word, &(20..24)), (10, 24));
        assert_eq!(extend_by_words(&word, &(2..6)), (15, 2));
        assert_eq!(extend_by_words(&word, &(10..15)), (10, 15));
        assert_eq!(extend_by_words(&word, &(12..13)), (10, 15));
    }

    #[test]
    fn clicks_past_the_line_end_pick_its_last_word() {
        assert_eq!(select("color;\nfrag|\nx", false), "color;\n[frag]\nx");
        assert_eq!(select("a\n|\nb", false), "a\n[]\nb");
        assert_eq!(select("end|", false), "[end]");
        assert_eq!(select("|", false), "[]");
    }
}
