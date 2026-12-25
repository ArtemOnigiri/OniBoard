use std::{collections::VecDeque, sync::Arc};

use bevy::{
    prelude::*,
    text::{EditableText, FontCx, LayoutCx, TextLineYBounds},
};

use super::history::{HISTORY_LIMIT, HistoryStep};

#[derive(Default)]
pub(in crate::canvas) struct TextHistory {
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

impl TextHistory {
    /// Call after committed edits so cursor-only changes update the next undo position.
    pub(super) fn capture(&mut self, previous: &Arc<str>, text: &EditableText) -> Option<Arc<str>> {
        let selection = text.editor().raw_selection();
        let selection = (selection.anchor().index(), selection.focus().index());
        if text.value() == previous.as_ref() {
            self.selection = Some(selection);
            return None;
        }
        let source: Arc<str> = Arc::from(text.value().to_string());
        self.record(Arc::clone(previous), Arc::clone(&source), selection);
        Some(source)
    }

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

    pub(super) fn step(
        &mut self,
        step: HistoryStep,
        text: &mut EditableText,
        fonts: &mut FontCx,
        layout: &mut LayoutCx,
    ) -> Option<Arc<str>> {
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
        text.editor.set_text(&state.source);
        select_and_reveal(text, state.selection, fonts, layout);
        Some(state.source)
    }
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
