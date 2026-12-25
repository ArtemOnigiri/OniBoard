use bevy::{
    prelude::*,
    text::{EditableText, FontCx, LayoutCx},
    window::RequestRedraw,
};

use super::ShaderEditor;
use crate::canvas::{
    board_images::{BoardImages, ImageSnapshot},
    history::HistoryStep,
};

#[derive(Message)]
pub(in crate::canvas) struct ShaderHistoryStep {
    pub editor: Entity,
    pub step: HistoryStep,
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
        if let Some(source) = board.shader_history(editor.0).capture(&previous, &text) {
            board.set_shader_source(editor.0, source);
            redraw.write(RequestRedraw);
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
        let Some(source) =
            board
                .shader_history(editor.0)
                .step(request.step, &mut text, &mut fonts, &mut layout)
        else {
            continue;
        };
        board.set_shader_source(editor.0, source);
        redraw.write(RequestRedraw);
    }
}
