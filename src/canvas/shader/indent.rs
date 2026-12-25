//! Code-editor line editing for the shader source: Enter keeps and extends indentation,
//! Tab and Shift+Tab indent lines, Backspace removes a whole indent step, a closing
//! bracket typed on a blank line lines up with its opening line, and Ctrl+/ (or Cmd+/)
//! comments lines out and back in.

use std::ops::Range;

use bevy::{
    clipboard::Clipboard,
    input::keyboard::{Key, KeyboardInput},
    input_focus::FocusedInput,
    prelude::*,
    text::{EditableText, FontCx, LayoutCx, TextEdit},
};

use crate::canvas::text_history::select_and_reveal;

const WIDTH: usize = 4;
const INDENT: &str = "    ";
const PAIRS: [(char, char); 3] = [('{', '}'), ('(', ')'), ('[', ']')];
const COMMENT: &str = "//";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Enter,
    Indent,
    Outdent,
    Backspace,
    Close(char),
    ToggleComment,
}

#[derive(Debug, PartialEq, Eq)]
struct Replacement {
    range: Range<usize>,
    text: String,
    /// Anchor and focus after the edit.
    selection: (usize, usize),
}

/// Runs after Bevy's text input observer, which has already queued the plain edit for this key.
pub(super) fn on_editor_key(
    mut event: On<FocusedInput<KeyboardInput>>,
    mut texts: Query<&mut EditableText>,
    keys: Res<ButtonInput<Key>>,
    mut fonts: ResMut<FontCx>,
    mut layout: ResMut<LayoutCx>,
    mut clipboard: ResMut<Clipboard>,
) {
    let input = event.input.clone();
    let command = keys.any_pressed([Key::Super, Key::Control]);
    let slash = input.key_code == KeyCode::Slash
        || matches!(&input.logical_key, Key::Character(typed) if typed.as_str() == "/");
    let action = if command && slash && !keys.any_pressed([Key::Alt, Key::Shift]) {
        event.propagate(false);
        Some(Action::ToggleComment)
    } else if keys.any_pressed([Key::Super, Key::Control, Key::Alt]) {
        return;
    } else {
        key_action(&mut event, &input, keys.pressed(Key::Shift))
    };
    let Some(action) = action else {
        return;
    };
    if !input.state.is_pressed() {
        return;
    }
    let Ok(mut text) = texts.get_mut(event.focused_entity) else {
        return;
    };
    if text.is_composing() || text.pending_paste.is_some() {
        return;
    }
    let queued = match (action, text.pending_edits.last()) {
        (Action::Enter, Some(TextEdit::Insert(typed))) => typed.as_str() == "\n",
        (Action::Close(close), Some(TextEdit::Insert(typed))) => {
            typed.as_str() == close.encode_utf8(&mut [0; 4])
        }
        (Action::Backspace, Some(TextEdit::Backspace)) => true,
        _ => false,
    };
    let plain = queued.then(|| text.pending_edits.pop()).flatten();
    // Earlier keys of this frame decide the text and caret the edit is computed from.
    text.apply_pending_edits(&mut fonts, &mut layout, &mut clipboard, |_| true);
    let selection = text.editor().raw_selection();
    let selection = (selection.anchor().index(), selection.focus().index());
    let Some(replacement) = edit(text.editor().raw_text(), selection, action) else {
        text.pending_edits.extend(plain);
        return;
    };
    let mut driver = text.editor.driver(&mut fonts, &mut layout);
    driver.select_byte_range(replacement.range.start, replacement.range.end);
    driver.insert_or_replace_selection(&replacement.text);
    select_and_reveal(&mut text, replacement.selection, &mut fonts, &mut layout);
}

/// The action for a key pressed without command modifiers, if it is one handled here.
fn key_action(
    event: &mut On<FocusedInput<KeyboardInput>>,
    input: &KeyboardInput,
    shift: bool,
) -> Option<Action> {
    Some(match &input.logical_key {
        Key::Tab => {
            // Tab indents code instead of moving focus to another widget.
            event.propagate(false);
            if shift {
                Action::Outdent
            } else {
                Action::Indent
            }
        }
        Key::Enter => Action::Enter,
        Key::Backspace if !shift => Action::Backspace,
        _ => {
            let typed = input.text.as_deref()?;
            let mut chars = typed.chars();
            let typed = chars.next().filter(|_| chars.next().is_none())?;
            if !PAIRS.iter().any(|&(_, close)| close == typed) {
                return None;
            }
            Action::Close(typed)
        }
    })
}

fn edit(source: &str, selection: (usize, usize), action: Action) -> Option<Replacement> {
    let (start, end) = if selection.0 <= selection.1 {
        selection
    } else {
        (selection.1, selection.0)
    };
    match action {
        Action::Enter => Some(enter(source, start, end)),
        Action::Indent if source[start..end].contains('\n') => {
            Some(indent_lines(source, selection))
        }
        Action::Indent => {
            let column = source[line_start(source, start)..start].chars().count();
            let spaces = " ".repeat(WIDTH - column % WIDTH);
            let caret = start + spaces.len();
            Some(Replacement {
                range: start..end,
                text: spaces,
                selection: (caret, caret),
            })
        }
        Action::Outdent => outdent_lines(source, selection),
        Action::Backspace => backspace(source, start, end),
        Action::Close(close) => close_bracket(source, start, end, close),
        Action::ToggleComment => Some(toggle_comment(source, selection)),
    }
}

fn enter(source: &str, start: usize, end: usize) -> Replacement {
    let line = line_start(source, start);
    let before = &source[line..start];
    let after = &source[end..line_end(source, end)];
    // A caret inside the indentation keeps only the indentation to its left.
    let mut indent = leading_whitespace(before).to_owned();
    let opens = before.trim_end().chars().last().filter(|&c| opener(c));
    let rest = after.trim_start_matches([' ', '\t']);
    let closes = rest.chars().next().filter(|&c| closer(c));
    let mut text = String::from("\n");
    let mut range_end = end;
    if closes.is_some() {
        // The closing bracket moves to its own line, without the spaces before it.
        range_end = end + (after.len() - rest.len());
    }
    let caret_offset;
    match (opens, closes) {
        (Some(_), Some(_)) => {
            text.push_str(&indent);
            text.push_str(INDENT);
            caret_offset = text.len();
            text.push('\n');
            text.push_str(&indent);
        }
        (Some(_), None) => {
            text.push_str(&indent);
            text.push_str(INDENT);
            caret_offset = text.len();
        }
        (None, Some(_)) => {
            indent = outdented(&indent).to_owned();
            text.push_str(&indent);
            caret_offset = text.len();
        }
        (None, None) => {
            text.push_str(&indent);
            caret_offset = text.len();
        }
    }
    let caret = start + caret_offset;
    Replacement {
        range: start..range_end,
        text,
        selection: (caret, caret),
    }
}

/// The starts of the lines a selection covers. A selection ending at the start of a line
/// does not include that line.
fn selected_lines(source: &str, start: usize, end: usize) -> Vec<usize> {
    let last = if end > start && source[..end].ends_with('\n') {
        end - 1
    } else {
        end
    };
    let mut lines = vec![line_start(source, start)];
    lines.extend(
        source[start..last]
            .match_indices('\n')
            .map(|(index, _)| start + index + 1),
    );
    lines
}

fn indent_lines(source: &str, selection: (usize, usize)) -> Replacement {
    let (start, end) = (selection.0.min(selection.1), selection.0.max(selection.1));
    let lines: Vec<_> = selected_lines(source, start, end)
        .into_iter()
        .filter(|&line| !matches!(source[line..].chars().next(), None | Some('\n')))
        .collect();
    let edits: Vec<_> = lines.iter().map(|&line| (line..line, INDENT)).collect();
    rewrite(source, start, end, selection, &edits)
}

fn outdent_lines(source: &str, selection: (usize, usize)) -> Option<Replacement> {
    let (start, end) = (selection.0.min(selection.1), selection.0.max(selection.1));
    let edits: Vec<_> = selected_lines(source, start, end)
        .into_iter()
        .filter_map(|line| {
            let removed = if source[line..].starts_with('\t') {
                1
            } else {
                source[line..]
                    .bytes()
                    .take(WIDTH)
                    .take_while(|&byte| byte == b' ')
                    .count()
            };
            (removed > 0).then_some((line..line + removed, ""))
        })
        .collect();
    (!edits.is_empty()).then(|| rewrite(source, start, end, selection, &edits))
}

/// Applies line edits, in order, between the first and last selected lines, keeping the
/// selection on the same text.
/// Comments the selected lines out with `// ` at their shallowest indentation, or, when
/// every non-blank one is already commented, removes the markers and one space after them.
fn toggle_comment(source: &str, selection: (usize, usize)) -> Replacement {
    let (start, end) = (selection.0.min(selection.1), selection.0.max(selection.1));
    let lines = selected_lines(source, start, end);
    let line_text = |line: usize| &source[line..line_end(source, line)];
    let mut code: Vec<_> = lines
        .iter()
        .copied()
        .filter(|&line| !line_text(line).trim().is_empty())
        .collect();
    if code.is_empty() {
        code = lines;
    }
    let commented = code
        .iter()
        .all(|&line| line_text(line).trim_start().starts_with(COMMENT));
    let edits: Vec<_> = if commented {
        code.iter()
            .map(|&line| {
                let marker = line + leading_whitespace(line_text(line)).len();
                let space = usize::from(source[marker + COMMENT.len()..].starts_with(' '));
                (marker..marker + COMMENT.len() + space, "")
            })
            .collect()
    } else {
        let indent = code
            .iter()
            .map(|&line| leading_whitespace(line_text(line)).len())
            .min()
            .unwrap_or_default();
        code.iter()
            .map(|&line| {
                let blank = line_text(line).trim().is_empty();
                let at = line + if blank { line_text(line).len() } else { indent };
                (at..at, "// ")
            })
            .collect()
    };
    rewrite(source, start, end, selection, &edits)
}

fn rewrite(
    source: &str,
    start: usize,
    end: usize,
    selection: (usize, usize),
    edits: &[(Range<usize>, &str)],
) -> Replacement {
    let from = line_start(source, start);
    let to = edits.last().map_or(end, |(range, _)| range.end).max(end);
    let mut text = String::new();
    let mut cursor = from;
    for (range, insert) in edits {
        text.push_str(&source[cursor..range.start]);
        text.push_str(insert);
        cursor = range.end;
    }
    text.push_str(&source[cursor..to]);
    // A position at a line start stays before the indent only as the selection's start.
    let map = |position: usize, lower: bool| {
        let mut shift = 0isize;
        for (range, insert) in edits {
            let past = if range.is_empty() && lower {
                position > range.start
            } else {
                position >= range.end
            };
            if past {
                shift += insert.len() as isize - range.len() as isize;
            } else if position > range.start {
                // Inside removed indentation: land where it started.
                shift -= (position - range.start) as isize;
            }
        }
        position.saturating_add_signed(shift)
    };
    // A caret moves past text inserted at it.
    let collapsed = selection.0 == selection.1;
    let lower_anchor = selection.0 < selection.1;
    Replacement {
        range: from..to,
        text,
        selection: (
            map(selection.0, lower_anchor && !collapsed),
            map(selection.1, !lower_anchor && !collapsed),
        ),
    }
}

fn backspace(source: &str, start: usize, end: usize) -> Option<Replacement> {
    if start != end {
        return None;
    }
    let before = &source[line_start(source, start)..start];
    if before.len() < 2 || before.bytes().any(|byte| byte != b' ') {
        return None;
    }
    let removed = match before.len() % WIDTH {
        0 => WIDTH,
        rest => rest,
    };
    let caret = start - removed;
    Some(Replacement {
        range: caret..start,
        text: String::new(),
        selection: (caret, caret),
    })
}

fn close_bracket(source: &str, start: usize, end: usize, close: char) -> Option<Replacement> {
    let line = line_start(source, start);
    let before = &source[line..start];
    if before.is_empty() || !before.chars().all(|c| c == ' ' || c == '\t') {
        return None;
    }
    let indent =
        matching_indent(&source[..line], close).unwrap_or_else(|| outdented(before).to_owned());
    let mut text = indent;
    text.push(close);
    let caret = line + text.len();
    Some(Replacement {
        range: line..end,
        text,
        selection: (caret, caret),
    })
}

/// The indentation of the line holding the unmatched bracket that `close` would close.
fn matching_indent(source: &str, close: char) -> Option<String> {
    let open = PAIRS.iter().find(|&&(_, c)| c == close)?.0;
    let mut depth = 0usize;
    for (index, c) in source.char_indices().rev() {
        if c == close {
            depth += 1;
        } else if c == open {
            if depth == 0 {
                let line = line_start(source, index);
                return Some(leading_whitespace(&source[line..]).to_owned());
            }
            depth -= 1;
        }
    }
    None
}

fn line_start(source: &str, position: usize) -> usize {
    source[..position].rfind('\n').map_or(0, |index| index + 1)
}

fn line_end(source: &str, position: usize) -> usize {
    source[position..]
        .find('\n')
        .map_or(source.len(), |index| position + index)
}

fn leading_whitespace(line: &str) -> &str {
    let text = line.trim_start_matches([' ', '\t']);
    &line[..line.len() - text.len()]
}

fn outdented(indent: &str) -> &str {
    if let Some(rest) = indent.strip_suffix('\t') {
        return rest;
    }
    let spaces = indent.len() - indent.trim_end_matches(' ').len();
    let removed = match spaces % WIDTH {
        0 => spaces.min(WIDTH),
        rest => rest,
    };
    &indent[..indent.len() - removed]
}

fn opener(c: char) -> bool {
    PAIRS.iter().any(|&(open, _)| open == c)
}

fn closer(c: char) -> bool {
    PAIRS.iter().any(|&(_, close)| close == c)
}

#[cfg(test)]
pub(super) mod tests {
    use bevy::input::ButtonState;

    use super::*;

    fn press(world: &mut World, editor: Entity, key_code: KeyCode, key: Key, text: Option<&str>) {
        let input = KeyboardInput {
            key_code,
            logical_key: key,
            state: ButtonState::Pressed,
            text: text.map(Into::into),
            repeat: false,
            window: Entity::PLACEHOLDER,
        };
        world.trigger(FocusedInput::new(editor, input, Entity::PLACEHOLDER));
    }

    #[test]
    fn editor_keys_replace_the_queued_plain_edit() {
        let mut world = World::new();
        world.init_resource::<FontCx>();
        world.init_resource::<LayoutCx>();
        world.init_resource::<Clipboard>();
        world.init_resource::<ButtonInput<Key>>();
        let editor = world
            .spawn(EditableText::new("void f() {"))
            .observe(on_editor_key)
            .id();
        // Bevy's text input observer queues the plain newline before this one runs.
        world
            .get_mut::<EditableText>(editor)
            .unwrap()
            .queue_edit(TextEdit::Insert("\n".into()));
        press(&mut world, editor, KeyCode::Enter, Key::Enter, None);
        press(&mut world, editor, KeyCode::Tab, Key::Tab, None);
        let text = world.get::<EditableText>(editor).unwrap();
        assert!(text.pending_edits.is_empty());
        assert_eq!(text.value().to_string(), "void f() {\n        ");
    }

    /// Applies an action to text with `|` as the caret, or `[` and `]` around a selection
    /// whose focus is at `]`, and renders the result the same way.
    fn run(marked: &str, action: Action) -> String {
        let (source, selection) = parse(marked);
        let Some(edit) = edit(&source, selection, action) else {
            return marked.to_owned();
        };
        let mut result = source.clone();
        result.replace_range(edit.range.clone(), &edit.text);
        render(&result, edit.selection)
    }

    fn parse(marked: &str) -> (String, (usize, usize)) {
        if let Some(caret) = marked.find('|') {
            return (marked.replace('|', ""), (caret, caret));
        }
        let anchor = marked.find('[').unwrap();
        let focus = marked.find(']').unwrap() - 1;
        (marked.replace(['[', ']'], ""), (anchor, focus))
    }

    fn render(source: &str, (anchor, focus): (usize, usize)) -> String {
        let mut result = source.to_owned();
        if anchor == focus {
            result.insert(anchor, '|');
        } else {
            result.insert(focus.max(anchor), ']');
            result.insert(focus.min(anchor), '[');
        }
        result
    }

    #[test]
    fn enter_keeps_the_line_indentation() {
        assert_eq!(run("    a = 1;|", Action::Enter), "    a = 1;\n    |");
        assert_eq!(run("a = 1;|", Action::Enter), "a = 1;\n|");
        assert_eq!(run("\tx|", Action::Enter), "\tx\n\t|");
    }

    #[test]
    fn enter_after_an_opening_brace_indents_one_level_deeper() {
        assert_eq!(run("void f() {|", Action::Enter), "void f() {\n    |");
        assert_eq!(
            run("    if (a) {  |", Action::Enter),
            "    if (a) {  \n        |"
        );
        assert_eq!(run("    f(|", Action::Enter), "    f(\n        |");
    }

    #[test]
    fn enter_between_brackets_puts_the_closing_one_on_its_own_line() {
        assert_eq!(
            run("    x {| }", Action::Enter),
            "    x {\n        |\n    }"
        );
        assert_eq!(run("f(|)", Action::Enter), "f(\n    |\n)");
    }

    #[test]
    fn enter_before_a_closing_brace_outdents_it() {
        assert_eq!(run("        a;|}", Action::Enter), "        a;\n    |}");
    }

    #[test]
    fn enter_inside_the_indentation_keeps_only_what_is_left_of_the_caret() {
        assert_eq!(run("  |  x", Action::Enter), "  \n  |  x");
    }

    #[test]
    fn enter_replaces_a_selection() {
        assert_eq!(run("    a[bc]", Action::Enter), "    a\n    |");
    }

    #[test]
    fn tab_inserts_spaces_to_the_next_stop() {
        assert_eq!(run("|x", Action::Indent), "    |x");
        assert_eq!(run("ab|", Action::Indent), "ab  |");
        assert_eq!(run("a[b]c", Action::Indent), "a   |c");
    }

    #[test]
    fn tab_indents_every_selected_line_except_empty_ones() {
        assert_eq!(
            run("[a\n\n  b\n]c", Action::Indent),
            "[    a\n\n      b\n]c"
        );
        assert_eq!(run("x[a\nb]", Action::Indent), "    x[a\n    b]");
    }

    #[test]
    fn shift_tab_outdents_the_selected_lines() {
        assert_eq!(run("        a|", Action::Outdent), "    a|");
        assert_eq!(run("  |a", Action::Outdent), "|a");
        assert_eq!(run("[    a\n  b\n\tc]", Action::Outdent), "[a\nb\nc]");
        assert_eq!(run("a|", Action::Outdent), "a|");
    }

    #[test]
    fn backspace_removes_one_indent_step() {
        assert_eq!(run("        |", Action::Backspace), "    |");
        assert_eq!(run("      |", Action::Backspace), "    |");
        assert_eq!(run("x\n    |", Action::Backspace), "x\n|");
        assert_eq!(run(" |", Action::Backspace), " |");
        assert_eq!(run("  a |", Action::Backspace), "  a |");
    }

    /// A font context with Bevy's built-in font, so that byte ranges map to cursors.
    pub(in crate::canvas::shader) fn font_context() -> FontCx {
        let mut fonts = FontCx::default();
        let font = bevy::text::Font::from_bytes(bevy::text::DEFAULT_FONT_DATA.to_vec());
        fonts.context.collection.register_fonts(font.data, None);
        fonts.set_sans_serif_family("Fira Mono").unwrap();
        fonts
    }

    #[test]
    fn command_slash_toggles_comments_in_the_editor() {
        let mut world = World::new();
        world.insert_resource(font_context());
        world.init_resource::<LayoutCx>();
        world.init_resource::<Clipboard>();
        world.init_resource::<ButtonInput<Key>>();
        let editor = world
            .spawn(EditableText::new("    x = 1;"))
            .observe(on_editor_key)
            .id();
        let value = |world: &World| {
            world
                .get::<EditableText>(editor)
                .unwrap()
                .value()
                .to_string()
        };
        for modifier in [Key::Control, Key::Super] {
            world
                .resource_mut::<ButtonInput<Key>>()
                .press(modifier.clone());
            let slash = Key::Character("/".into());
            press(&mut world, editor, KeyCode::Slash, slash, Some("/"));
            assert_eq!(value(&world), "    // x = 1;");
            press(
                &mut world,
                editor,
                KeyCode::Slash,
                Key::Character("/".into()),
                Some("/"),
            );
            assert_eq!(value(&world), "    x = 1;");
            world.resource_mut::<ButtonInput<Key>>().release(modifier);
        }
        // Without the modifier, `/` is ordinary typing for Bevy's own observer.
        press(
            &mut world,
            editor,
            KeyCode::Slash,
            Key::Character("/".into()),
            Some("/"),
        );
        assert_eq!(value(&world), "    x = 1;");
    }

    #[test]
    fn toggles_a_comment_on_the_caret_line() {
        assert_eq!(run("    a = |1;", Action::ToggleComment), "    // a = |1;");
        assert_eq!(run("    |a;", Action::ToggleComment), "    // |a;");
        assert_eq!(run("    // a = |1;", Action::ToggleComment), "    a = |1;");
        assert_eq!(run("//a|", Action::ToggleComment), "a|");
        assert_eq!(run("x\n  |\ny", Action::ToggleComment), "x\n  // |\ny");
    }

    #[test]
    fn comments_selected_lines_at_their_shallowest_indentation() {
        assert_eq!(
            run("[    if (a) {\n\n        b;\n    }]", Action::ToggleComment),
            "[    // if (a) {\n\n    //     b;\n    // }]"
        );
        assert_eq!(run("a\n[b\n]c", Action::ToggleComment), "a\n[// b\n]c");
    }

    #[test]
    fn uncomments_only_when_every_selected_line_is_commented() {
        assert_eq!(
            run("[  // a\n  //b\n\n  // c]", Action::ToggleComment),
            "[  a\n  b\n\n  c]"
        );
        assert_eq!(run("[// a\nb]", Action::ToggleComment), "[// // a\n// b]");
    }

    #[test]
    fn closing_brace_on_a_blank_line_aligns_with_its_opening_line() {
        assert_eq!(
            run("    if (a) {\n        b;\n        |", Action::Close('}')),
            "    if (a) {\n        b;\n    }|"
        );
        assert_eq!(
            run("{\n    {\n    }\n        |", Action::Close('}')),
            "{\n    {\n    }\n}|"
        );
        assert_eq!(run("        |", Action::Close('}')), "    }|");
        assert_eq!(run("    a|", Action::Close('}')), "    a|");
    }
}
