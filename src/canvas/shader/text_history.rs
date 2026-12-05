use std::{collections::VecDeque, sync::Arc};

use bevy::{
    prelude::*,
    text::{EditableText, FontCx, LayoutCx, TextLineYBounds},
    window::RequestRedraw,
};

use super::ShaderEditor;
use crate::canvas::{
    board_images::{BoardImages, ImageSnapshot},
    history::{HISTORY_LIMIT, HistoryStep},
};

#[derive(Message)]
pub(in crate::canvas) struct ShaderHistoryStep {
    pub editor: Entity,
    pub step: HistoryStep,
}

#[derive(Default)]
pub(in crate::canvas) struct ShaderHistory {
    selection: Option<(usize, usize)>,
    undo: VecDeque<SourceEdit>,
    redo: Vec<SourceEdit>,
}

#[derive(Clone)]
struct SourceState {
    source: Arc<str>,
    selection: (usize, usize),
}

struct SourceEdit {
    before: SourceState,
    after: SourceState,
}

impl ShaderHistory {
    fn record(&mut self, previous: Arc<str>, source: Arc<str>, selection: (usize, usize)) {
        let before_selection = self
            .selection
            .replace(selection)
            .unwrap_or((previous.len(), previous.len()));
        self.redo.clear();
        if self.undo.len() == HISTORY_LIMIT {
            self.undo.pop_front();
        }
        self.undo.push_back(SourceEdit {
            before: SourceState {
                source: previous,
                selection: before_selection,
            },
            after: SourceState { source, selection },
        });
    }

    fn step(&mut self, step: HistoryStep) -> Option<SourceState> {
        let state = match step {
            HistoryStep::Undo => {
                let edit = self.undo.pop_back()?;
                let state = edit.before.clone();
                self.redo.push(edit);
                state
            }
            HistoryStep::Redo => {
                let edit = self.redo.pop()?;
                let state = edit.after.clone();
                self.undo.push_back(edit);
                state
            }
        };
        self.selection = Some(state.selection);
        Some(state)
    }
}

pub(in crate::canvas) fn save_source(
    mut editors: Query<(&ShaderEditor, &mut EditableText)>,
    mut steps: MessageReader<ShaderHistoryStep>,
    mut board: ResMut<BoardImages>,
    mut fonts: ResMut<FontCx>,
    mut layout: ResMut<LayoutCx>,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    for (editor, text) in &mut editors {
        // Record only committed text, including the result of a whole paste or IME commit.
        if !text.is_changed() || text.is_composing() {
            continue;
        }
        let Some(previous) = board.get(editor.0).and_then(ImageSnapshot::shader).cloned() else {
            continue;
        };
        let selection = text.editor().raw_selection();
        let selection = (selection.anchor().index(), selection.focus().index());
        let value = text.value();
        let history = board.shader_history(editor.0);
        if value != previous.as_ref() {
            let source: Arc<str> = Arc::from(value.to_string());
            history.record(previous, Arc::clone(&source), selection);
            board.set_shader_source(editor.0, source);
            redraw.write(RequestRedraw);
        } else {
            history.selection = Some(selection);
        }
    }

    for request in steps.read() {
        let Ok((editor, mut text)) = editors.get_mut(request.editor) else {
            continue;
        };
        if text.is_composing()
            || board
                .get(editor.0)
                .and_then(ImageSnapshot::shader)
                .is_none()
        {
            continue;
        }
        let Some(state) = board.shader_history(editor.0).step(request.step) else {
            continue;
        };
        restore_source(&mut text, &state, &mut fonts, &mut layout);
        board.set_shader_source(editor.0, state.source);
        redraw.write(RequestRedraw);
    }
}

fn restore_source(
    text: &mut EditableText,
    state: &SourceState,
    fonts: &mut FontCx,
    layout: &mut LayoutCx,
) {
    text.editor.set_text(&state.source);
    select_and_reveal(text, state.selection, fonts, layout);
}

/// Selects a byte range and scrolls the editor so its caret is visible.
pub(super) fn select_and_reveal(
    text: &mut EditableText,
    selection: (usize, usize),
    fonts: &mut FontCx,
    layout: &mut LayoutCx,
) {
    let mut driver = text.editor.driver(fonts, &mut layout.0);
    driver.select_byte_range(selection.0, selection.1);
    let Some(caret) = driver.editor.cursor_geometry(1.0) else {
        text.viewport.offset = Vec2::ZERO;
        return;
    };
    let layout = driver.layout();
    text.viewport.reveal_caret(
        Rect::new(
            caret.x0 as f32,
            caret.y0 as f32,
            caret.x1 as f32,
            caret.y1 as f32,
        ),
        Vec2::new(layout.full_width(), layout.height()),
        text.cursor_margin,
        layout.lines().map(|line| TextLineYBounds::from_line(&line)),
    );
}
