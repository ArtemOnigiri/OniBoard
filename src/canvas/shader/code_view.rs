//! What the shader editor draws around the editable text: line numbers, rows marking
//! compile errors and the syntax-highlighted source.
//!
//! Bevy draws an [`EditableText`] in one color, so the input's own glyphs are transparent
//! and a highlighted copy of its text is laid out on top with the same font and scroll
//! offset. The input still draws the caret and the selection underneath.

use std::ops::Range;

use bevy::{
    prelude::*,
    text::{EditableText, LineHeight},
    window::RequestRedraw,
};

use super::{ShaderView, editor::BASE_FONT_PIXELS, editor::PADDING};

/// Line height relative to the font size, shared by every text layer.
pub(super) const LINE_HEIGHT: f32 = 1.2;
/// Digit advance of Bevy's built-in monospace font relative to the font size. The line number
/// column is sized from it in the same frame as a zoom, instead of from last frame's layout.
const DIGIT_ADVANCE: f32 = 0.6;

const PLAIN: Color = Color::srgb_u8(217, 225, 239);
const COMMENT: Color = Color::srgb_u8(110, 118, 135);
const KEYWORD: Color = Color::srgb_u8(198, 146, 233);
const TYPE: Color = Color::srgb_u8(86, 182, 194);
const FUNCTION: Color = Color::srgb_u8(97, 175, 239);
const NUMBER: Color = Color::srgb_u8(209, 154, 102);
const INPUT: Color = Color::srgb_u8(229, 192, 123);
const DIRECTIVE: Color = Color::srgb_u8(224, 108, 117);

const LINE_NUMBER: Color = Color::srgb_u8(88, 95, 108);
const CURRENT_LINE_NUMBER: Color = Color::srgb_u8(170, 178, 192);
const ERROR_LINE_NUMBER: Color = Color::srgb_u8(255, 118, 108);
const ERROR_ROW: Color = Color::srgba(1.0, 0.33, 0.3, 0.16);

/// Entities and cached state of the layers around one editor's input.
pub(super) struct CodeLayers {
    gutter: Entity,
    numbers: Entity,
    rows: Entity,
    overlay: Entity,
    code_spans: Vec<Entity>,
    number_spans: Vec<Entity>,
    error_rows: Vec<Entity>,
    source: Option<String>,
    gutter_state: Option<GutterState>,
    font_pixels: f32,
}

#[derive(PartialEq)]
struct GutterState {
    lines: usize,
    caret_line: usize,
    errors: Vec<usize>,
}

impl CodeLayers {
    /// Spawns the editor body under `root`: line numbers on the left, then the error rows,
    /// the `input` and the highlighted text stacked in that order.
    pub(super) fn spawn(
        commands: &mut Commands,
        root: Entity,
        input: impl Bundle,
    ) -> (Self, Entity) {
        let font = TextFont::default().with_font_size(BASE_FONT_PIXELS);
        let text_layer = |node: Node| {
            (
                node,
                Text::default(),
                font.clone(),
                LineHeight::RelativeToFont(LINE_HEIGHT),
                TextLayout::new(Justify::Left, LineBreak::NoWrap),
                Pickable::IGNORE,
            )
        };
        let fill = || Node {
            position_type: PositionType::Absolute,
            left: px(0.0),
            top: px(0.0),
            width: percent(100.0),
            height: percent(100.0),
            ..default()
        };
        let clip = |node: Node| Node {
            overflow: Overflow::clip(),
            overflow_clip_margin: OverflowClipMargin::content_box(),
            ..node
        };
        let body = commands
            .spawn((
                Node {
                    flex_grow: 1.0,
                    flex_basis: px(0.0),
                    min_height: px(0.0),
                    ..default()
                },
                Pickable::IGNORE,
                ChildOf(root),
            ))
            .id();
        let gutter = commands
            .spawn((
                clip(Node {
                    flex_shrink: 0.0,
                    width: px(gutter_width(
                        2.0 * DIGIT_ADVANCE * BASE_FONT_PIXELS,
                        PADDING,
                    )),
                    ..default()
                }),
                Pickable::IGNORE,
                ChildOf(body),
            ))
            .id();
        let numbers = commands
            .spawn((
                text_layer(Node {
                    position_type: PositionType::Absolute,
                    ..default()
                }),
                ChildOf(gutter),
            ))
            .id();
        let code = commands
            .spawn((
                Node {
                    flex_grow: 1.0,
                    min_width: px(0.0),
                    ..default()
                },
                Pickable::IGNORE,
                ChildOf(body),
            ))
            .id();
        let rows = commands
            .spawn((clip(fill()), Pickable::IGNORE, ChildOf(code)))
            .id();
        let input = commands
            .spawn((
                input,
                Node {
                    padding: UiRect::all(px(PADDING)),
                    ..fill()
                },
                LineHeight::RelativeToFont(LINE_HEIGHT),
                ChildOf(code),
            ))
            .id();
        let text_clip = commands
            .spawn((
                clip(Node {
                    padding: UiRect::all(px(PADDING)),
                    ..fill()
                }),
                Pickable::IGNORE,
                ChildOf(code),
            ))
            .id();
        let overlay = commands
            .spawn((
                text_layer(Node {
                    position_type: PositionType::Absolute,
                    ..default()
                }),
                ChildOf(text_clip),
            ))
            .id();
        let layers = Self {
            gutter,
            numbers,
            rows,
            overlay,
            code_spans: Vec::new(),
            number_spans: Vec::new(),
            error_rows: Vec::new(),
            source: None,
            gutter_state: None,
            font_pixels: BASE_FONT_PIXELS,
        };
        (layers, input)
    }
}

/// Digits in the widest line number, at least two.
fn number_width(lines: usize) -> usize {
    lines.to_string().len().max(2)
}

fn gutter_width(numbers_width: f32, padding: f32) -> f32 {
    numbers_width + padding * 1.5
}

pub(super) fn sync_code_layers(
    mut commands: Commands,
    mut views: Query<&mut ShaderView>,
    texts: Query<&EditableText>,
    mut nodes: Query<&mut Node>,
    mut fonts: Query<&mut TextFont>,
    mut spans: Query<(&mut TextSpan, &mut TextColor)>,
    mut redraw: MessageWriter<RequestRedraw>,
) {
    for mut view in &mut views {
        let view = &mut *view;
        let surface = &mut view.editor;
        let Ok(text) = texts.get(surface.input) else {
            continue;
        };
        let layers = &mut surface.layers;
        let font_pixels = surface.raster_font_pixels;
        let zoom = font_pixels / BASE_FONT_PIXELS;
        let padding = PADDING * zoom;
        let line_height = font_pixels * LINE_HEIGHT;
        let offset = text.viewport.offset;
        let row_top = |line: usize| px(padding + (line - 1) as f32 * line_height - offset.y);
        let mut changed = false;

        if layers.font_pixels != font_pixels {
            layers.font_pixels = font_pixels;
            for entity in [layers.overlay, layers.numbers]
                .into_iter()
                .chain(layers.code_spans.iter().copied())
                .chain(layers.number_spans.iter().copied())
            {
                if let Ok(mut font) = fonts.get_mut(entity) {
                    font.font_size = FontSize::Px(font_pixels);
                }
            }
            changed = true;
        }

        // The IME preedit is part of the laid out text, so it is highlighted too.
        let source = text.editor().raw_text();
        if layers.source.as_deref() != Some(source) {
            let runs = highlight(source);
            let runs: Vec<_> = runs
                .iter()
                .map(|(range, color)| (&source[range.clone()], *color))
                .collect();
            sync_spans(
                &mut commands,
                layers.overlay,
                &mut layers.code_spans,
                &runs,
                font_pixels,
                &mut spans,
            );
            layers.source = Some(source.to_owned());
            changed = true;
        }

        let caret = text
            .editor()
            .raw_selection()
            .focus()
            .index()
            .min(source.len());
        let mut errors = view
            .compile_error
            .as_ref()
            .map(|error| error.lines.clone())
            .unwrap_or_default();
        errors.sort_unstable();
        errors.dedup();
        let gutter = GutterState {
            lines: source.matches('\n').count() + 1,
            caret_line: source[..caret].matches('\n').count() + 1,
            errors,
        };
        let lines = gutter.lines;
        if layers.gutter_state.as_ref() != Some(&gutter) {
            let numbers = line_numbers(&gutter);
            let runs: Vec<_> = numbers
                .iter()
                .map(|(text, color)| (text.as_str(), *color))
                .collect();
            sync_spans(
                &mut commands,
                layers.numbers,
                &mut layers.number_spans,
                &runs,
                font_pixels,
                &mut spans,
            );
            let rows = gutter.errors.len();
            for &line in &gutter.errors[layers.error_rows.len().min(rows)..] {
                layers.error_rows.push(
                    commands
                        .spawn((
                            Node {
                                position_type: PositionType::Absolute,
                                left: px(0.0),
                                top: row_top(line),
                                width: percent(100.0),
                                height: px(line_height),
                                ..default()
                            },
                            BackgroundColor(ERROR_ROW),
                            Pickable::IGNORE,
                            ChildOf(layers.rows),
                        ))
                        .id(),
                );
            }
            for entity in layers.error_rows.drain(rows..) {
                commands.entity(entity).despawn();
            }
            layers.gutter_state = Some(gutter);
            changed = true;
        }

        // Layout lags the input's scroll by a frame, so a moved layer asks for one more.
        let mut place = |entity: Entity, update: &dyn Fn(&mut Node)| {
            if let Ok(mut node) = nodes.get_mut(entity) {
                let mut next = node.clone();
                update(&mut next);
                if *node != next {
                    *node = next;
                    changed = true;
                }
            }
        };
        place(layers.overlay, &|node| {
            node.left = px(padding - offset.x);
            node.top = px(padding - offset.y);
        });
        place(layers.rows, &|node| {
            node.padding = UiRect::vertical(px(padding));
        });
        let numbers_width = number_width(lines) as f32 * DIGIT_ADVANCE * font_pixels;
        place(layers.gutter, &|node| {
            node.width = px(gutter_width(numbers_width, padding));
            node.padding = UiRect::vertical(px(padding));
        });
        place(layers.numbers, &|node| {
            node.left = px(padding);
            node.top = px(padding - offset.y);
        });
        let errors = layers
            .gutter_state
            .as_ref()
            .map(|state| state.errors.as_slice())
            .unwrap_or_default();
        for (&entity, &line) in layers.error_rows.iter().zip(errors) {
            place(entity, &|node| {
                node.top = row_top(line);
                node.height = px(line_height);
            });
        }
        if changed {
            redraw.write(RequestRedraw);
        }
    }
}

/// Updates the span children of a text node to `runs`, reusing existing spans.
fn sync_spans(
    commands: &mut Commands,
    parent: Entity,
    entities: &mut Vec<Entity>,
    runs: &[(&str, Color)],
    font_pixels: f32,
    spans: &mut Query<(&mut TextSpan, &mut TextColor)>,
) {
    for (index, &(text, color)) in runs.iter().enumerate() {
        if let Some(&entity) = entities.get(index)
            && let Ok((mut span, mut span_color)) = spans.get_mut(entity)
        {
            if span.0 != text {
                span.0 = text.to_owned();
            }
            span_color.set_if_neq(TextColor(color));
        } else {
            let entity = commands
                .spawn((
                    TextSpan::new(text),
                    TextColor(color),
                    TextFont::default().with_font_size(font_pixels),
                    LineHeight::RelativeToFont(LINE_HEIGHT),
                    // UI picking hits text spans on their own, past the parent's `Pickable`.
                    // Without this, clicks on glyphs never reach the input underneath.
                    Pickable::IGNORE,
                    ChildOf(parent),
                ))
                .id();
            if index < entities.len() {
                entities[index] = entity;
            } else {
                entities.push(entity);
            }
        }
    }
    for entity in entities.drain(runs.len().min(entities.len())..) {
        commands.entity(entity).despawn();
    }
}

/// Line numbers padded to one width, grouped into runs of one color.
fn line_numbers(state: &GutterState) -> Vec<(String, Color)> {
    let width = number_width(state.lines);
    let mut runs: Vec<(String, Color)> = Vec::new();
    for line in 1..=state.lines {
        let color = if state.errors.contains(&line) {
            ERROR_LINE_NUMBER
        } else if line == state.caret_line {
            CURRENT_LINE_NUMBER
        } else {
            LINE_NUMBER
        };
        let text = format!("{line:>width$}");
        match runs.last_mut() {
            Some((run, run_color)) if *run_color == color => {
                run.push('\n');
                run.push_str(&text);
            }
            Some((run, _)) => {
                run.push('\n');
                runs.push((text, color));
            }
            None => runs.push((text, color)),
        }
    }
    runs
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    Plain,
    Comment,
    Keyword,
    Type,
    Function,
    Number,
    Input,
    Directive,
}

impl Token {
    fn color(self) -> Color {
        match self {
            Token::Plain => PLAIN,
            Token::Comment => COMMENT,
            Token::Keyword => KEYWORD,
            Token::Type => TYPE,
            Token::Function => FUNCTION,
            Token::Number => NUMBER,
            Token::Input => INPUT,
            Token::Directive => DIRECTIVE,
        }
    }
}

const KEYWORDS: &[&str] = &[
    "attribute",
    "break",
    "case",
    "centroid",
    "const",
    "continue",
    "default",
    "discard",
    "do",
    "else",
    "false",
    "flat",
    "for",
    "highp",
    "if",
    "in",
    "inout",
    "invariant",
    "layout",
    "lowp",
    "mediump",
    "noperspective",
    "out",
    "precision",
    "return",
    "smooth",
    "struct",
    "switch",
    "true",
    "uniform",
    "varying",
    "while",
];

const TYPES: &[&str] = &[
    "bool",
    "bvec2",
    "bvec3",
    "bvec4",
    "double",
    "dvec2",
    "dvec3",
    "dvec4",
    "float",
    "int",
    "ivec2",
    "ivec3",
    "ivec4",
    "mat2",
    "mat2x2",
    "mat2x3",
    "mat2x4",
    "mat3",
    "mat3x2",
    "mat3x3",
    "mat3x4",
    "mat4",
    "mat4x2",
    "mat4x3",
    "mat4x4",
    "sampler2D",
    "sampler3D",
    "samplerCube",
    "uint",
    "uvec2",
    "uvec3",
    "uvec4",
    "vec2",
    "vec3",
    "vec4",
    "void",
];

/// Inputs the board provides to every shader.
const INPUTS: &[&str] = &[
    "gl_FragCoord",
    "iChannel0",
    "iChannel1",
    "iChannel2",
    "iChannel3",
    "iChannelResolution",
    "iChannelTime",
    "iDate",
    "iFrame",
    "iFrameRate",
    "iMouse",
    "iResolution",
    "iSampleRate",
    "iTime",
    "iTimeDelta",
];

/// Splits GLSL source into colored runs that cover it completely. Whitespace joins the run
/// before it, so neighbouring tokens of one kind share a run.
fn highlight(source: &str) -> Vec<(Range<usize>, Color)> {
    let mut runs: Vec<(Range<usize>, Color)> = Vec::new();
    for (range, token) in tokens(source) {
        let color = token.color();
        let blank = source[range.clone()].trim().is_empty();
        match runs.last_mut() {
            Some((run, run_color)) if *run_color == color || blank => run.end = range.end,
            _ => runs.push((range, color)),
        }
    }
    runs
}

fn tokens(source: &str) -> Vec<(Range<usize>, Token)> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    let mut line_start = true;
    while index < bytes.len() {
        let start = index;
        let byte = bytes[index];
        let rest = &source[index..];
        let token = if rest.starts_with("//") {
            index = rest.find('\n').map_or(bytes.len(), |end| index + end);
            Token::Comment
        } else if let Some(body) = rest.strip_prefix("/*") {
            index = body
                .find("*/")
                .map_or(bytes.len(), |end| index + 2 + end + 2);
            Token::Comment
        } else if byte == b'#' && line_start {
            index += 1;
            while index < bytes.len() && matches!(bytes[index], b' ' | b'\t') {
                index += 1;
            }
            index += identifier_length(&source[index..]);
            Token::Directive
        } else if byte.is_ascii_digit()
            || (byte == b'.' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit))
        {
            index += number_length(rest);
            Token::Number
        } else if byte == b'_' || byte.is_ascii_alphabetic() {
            index += identifier_length(rest);
            let word = &source[start..index];
            let called = source[index..]
                .trim_start_matches([' ', '\t'])
                .starts_with('(');
            if TYPES.contains(&word) {
                Token::Type
            } else if KEYWORDS.contains(&word) {
                Token::Keyword
            } else if INPUTS.contains(&word) {
                Token::Input
            } else if called {
                Token::Function
            } else {
                Token::Plain
            }
        } else {
            index += rest.chars().next().map_or(1, char::len_utf8);
            Token::Plain
        };
        line_start = match &source[start..index] {
            "\n" => true,
            text if text.trim().is_empty() => line_start,
            _ => false,
        };
        tokens.push((start..index, token));
    }
    tokens
}

fn identifier_length(text: &str) -> usize {
    text.bytes()
        .take_while(|&byte| byte == b'_' || byte.is_ascii_alphanumeric())
        .count()
}

fn number_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    if text.starts_with("0x") || text.starts_with("0X") {
        let end = 2 + bytes[2..]
            .iter()
            .take_while(|byte| byte.is_ascii_hexdigit())
            .count();
        return end + usize::from(matches!(bytes.get(end), Some(b'u' | b'U')));
    }
    let mut index = 0;
    let digits = |index: &mut usize| {
        while bytes.get(*index).is_some_and(u8::is_ascii_digit) {
            *index += 1;
        }
    };
    digits(&mut index);
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        digits(&mut index);
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        let mut exponent = index + 1;
        if matches!(bytes.get(exponent), Some(b'+' | b'-')) {
            exponent += 1;
        }
        if bytes.get(exponent).is_some_and(u8::is_ascii_digit) {
            index = exponent;
            digits(&mut index);
        }
    }
    if text[index..].starts_with("lf") || text[index..].starts_with("LF") {
        index += 2;
    } else if matches!(bytes.get(index), Some(b'u' | b'U' | b'f' | b'F')) {
        index += 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bevy::window::{PrimaryWindow, WindowResolution};
    use uuid::Uuid;

    use super::*;
    use crate::canvas::{
        CanvasCamera,
        board_images::{BoardImages, ImageContent, ImageGeometry, ImageSnapshot},
        shader::{PlaybackIcons, ShaderItem, editor::sync_editor_views, glsl, spawn_views},
    };

    #[test]
    fn layers_follow_the_source_errors_and_scroll() {
        let mut app = App::new();
        app.init_resource::<Assets<Image>>()
            .init_resource::<PlaybackIcons>()
            .init_resource::<BoardImages>()
            .add_message::<RequestRedraw>()
            .add_systems(
                Update,
                (spawn_views, sync_editor_views, sync_code_layers).chain(),
            );
        let world = app.world_mut();
        world.spawn((
            Window {
                resolution: WindowResolution::new(800, 600),
                ..default()
            },
            PrimaryWindow,
        ));
        let canvas = world
            .spawn((
                CanvasCamera,
                Transform::default(),
                Projection::Orthographic(OrthographicProjection::default_2d()),
            ))
            .id();
        let id = Uuid::new_v4();
        let source = "void f() {\n    x;\n}";
        world.resource_mut::<BoardImages>().insert(ImageSnapshot {
            id,
            content: ImageContent::Shader(Arc::from(source)),
            geometry: ImageGeometry {
                translation: Vec3::ZERO,
                size: Vec2::new(960.0, 512.0),
            },
            playback: default(),
            orbit: default(),
            code_hidden: false,
        });
        let item = world.spawn(ShaderItem { id }).id();
        app.update();

        let mut view = app.world_mut().get_mut::<ShaderView>(item).unwrap();
        view.compile_error = Some(glsl::CompileError {
            message: "Line 2 — broken".into(),
            lines: vec![2, 2],
        });
        let input = view.editor.input;
        app.world_mut()
            .get_mut::<EditableText>(input)
            .unwrap()
            .viewport
            .offset = Vec2::new(5.0, 7.0);
        app.update();

        let world = app.world();
        let layers = &world.get::<ShaderView>(item).unwrap().editor.layers;
        let span_text = |entities: &[Entity]| {
            entities
                .iter()
                .map(|&entity| world.get::<TextSpan>(entity).unwrap().0.as_str())
                .collect::<String>()
        };
        assert_eq!(span_text(&layers.code_spans), source);
        assert_eq!(span_text(&layers.number_spans), " 1\n 2\n 3");
        let error_number = world.get::<TextColor>(layers.number_spans[1]).unwrap();
        assert_eq!(error_number.0, ERROR_LINE_NUMBER);
        assert_eq!(layers.error_rows.len(), 1);

        let font_pixels = world
            .get::<ShaderView>(item)
            .unwrap()
            .editor
            .raster_font_pixels;
        let padding = PADDING * font_pixels / BASE_FONT_PIXELS;
        let row = world.get::<Node>(layers.error_rows[0]).unwrap();
        assert_eq!(row.top, px(padding + font_pixels * LINE_HEIGHT - 7.0));
        assert_eq!(row.height, px(font_pixels * LINE_HEIGHT));
        let overlay = world.get::<Node>(layers.overlay).unwrap();
        assert_eq!(
            (overlay.left, overlay.top),
            (px(padding - 5.0), px(padding - 7.0))
        );
        let numbers = world.get::<Node>(layers.numbers).unwrap();
        assert_eq!(numbers.top, px(padding - 7.0));
        let input_color = world.get::<TextColor>(input).unwrap();
        assert_eq!(input_color.0, Color::NONE);

        // Zooming in changes the raster font; every layer follows within the same update.
        app.world_mut()
            .entity_mut(canvas)
            .insert(Projection::Orthographic(OrthographicProjection {
                scale: 0.25,
                ..OrthographicProjection::default_2d()
            }));
        app.update();
        let world = app.world();
        let editor = &world.get::<ShaderView>(item).unwrap().editor;
        let font_pixels = editor.raster_font_pixels;
        assert_ne!(font_pixels, BASE_FONT_PIXELS);
        let layers = &editor.layers;
        for entity in [input, layers.overlay, layers.numbers, layers.code_spans[0]] {
            let font = world.get::<TextFont>(entity).unwrap();
            assert_eq!(font.font_size, FontSize::Px(font_pixels));
        }
        let padding = PADDING * font_pixels / BASE_FONT_PIXELS;
        let gutter = world.get::<Node>(layers.gutter).unwrap();
        assert_eq!(
            gutter.width,
            px(gutter_width(2.0 * DIGIT_ADVANCE * font_pixels, padding))
        );
        let input_padding = world.get::<Node>(input).unwrap().padding.left;
        assert_eq!(input_padding, px(padding));
        let overlay = world.get::<Node>(layers.overlay).unwrap();
        let offset = world.get::<EditableText>(input).unwrap().viewport.offset;
        assert_eq!(overlay.left, px(padding - offset.x));
    }

    fn kinds(source: &str) -> Vec<(&str, Token)> {
        tokens(source)
            .into_iter()
            .filter(|(range, _)| !source[range.clone()].trim().is_empty())
            .map(|(range, token)| (&source[range], token))
            .collect()
    }

    #[test]
    fn classifies_glsl_tokens() {
        assert_eq!(
            kinds("vec3 c = mix(a, 1.5e-2, iTime); // done"),
            [
                ("vec3", Token::Type),
                ("c", Token::Plain),
                ("=", Token::Plain),
                ("mix", Token::Function),
                ("(", Token::Plain),
                ("a", Token::Plain),
                (",", Token::Plain),
                ("1.5e-2", Token::Number),
                (",", Token::Plain),
                ("iTime", Token::Input),
                (")", Token::Plain),
                (";", Token::Plain),
                ("// done", Token::Comment),
            ]
        );
    }

    #[test]
    fn keywords_constructors_and_calls() {
        assert_eq!(
            kinds("if (x) return vec2 (0.);"),
            [
                ("if", Token::Keyword),
                ("(", Token::Plain),
                ("x", Token::Plain),
                (")", Token::Plain),
                ("return", Token::Keyword),
                ("vec2", Token::Type),
                ("(", Token::Plain),
                ("0.", Token::Number),
                (")", Token::Plain),
                (";", Token::Plain),
            ]
        );
        assert_eq!(kinds("mainImage (")[0], ("mainImage", Token::Function));
    }

    #[test]
    fn numbers_with_suffixes_and_members() {
        assert_eq!(kinds("0x1Fu")[0], ("0x1Fu", Token::Number));
        assert_eq!(kinds(".5f")[0], (".5f", Token::Number));
        assert_eq!(kinds("2u")[0], ("2u", Token::Number));
        assert_eq!(
            kinds("uv.xy"),
            [
                ("uv", Token::Plain),
                (".", Token::Plain),
                ("xy", Token::Plain)
            ]
        );
    }

    #[test]
    fn comments_and_directives() {
        assert_eq!(
            kinds("a /* b\nc */ d"),
            [
                ("a", Token::Plain),
                ("/* b\nc */", Token::Comment),
                ("d", Token::Plain),
            ]
        );
        assert_eq!(kinds("/* open")[0], ("/* open", Token::Comment));
        assert_eq!(
            kinds("  #define PI 3.14\nx # y"),
            [
                ("#define", Token::Directive),
                ("PI", Token::Plain),
                ("3.14", Token::Number),
                ("x", Token::Plain),
                ("#", Token::Plain),
                ("y", Token::Plain),
            ]
        );
    }

    #[test]
    fn runs_cover_the_source_and_merge_whitespace() {
        let source = "float a = 1.0;\n// note\n";
        let runs = highlight(source);
        assert_eq!(runs.first().unwrap().0.start, 0);
        assert_eq!(runs.last().unwrap().0.end, source.len());
        assert!(runs.windows(2).all(|pair| pair[0].0.end == pair[1].0.start));
        assert!(runs.windows(2).all(|pair| pair[0].1 != pair[1].1));
        assert_eq!(runs[0], (0..6, TYPE));
    }

    #[test]
    fn digit_advance_matches_the_built_in_font() {
        let mut fonts = crate::canvas::shader::indent::tests::font_context();
        let mut layout = bevy::text::LayoutCx::default();
        let mut text = EditableText::new("0123456789");
        text.apply_pending_edits(
            &mut fonts,
            &mut layout,
            &mut bevy::clipboard::Clipboard::default(),
            |_| true,
        );
        let font_size = text.editor().get_font_size();
        let caret = text.editor().cursor_geometry(1.0).unwrap();
        let expected = 10.0 * DIGIT_ADVANCE * font_size;
        assert!(
            (caret.x0 as f32 - expected).abs() < 0.5,
            "{} vs {expected}",
            caret.x0
        );
    }

    #[test]
    fn line_numbers_mark_errors_and_the_caret_line() {
        let runs = line_numbers(&GutterState {
            lines: 4,
            caret_line: 1,
            errors: vec![3],
        });
        assert_eq!(
            runs,
            [
                (" 1\n".to_owned(), CURRENT_LINE_NUMBER),
                (" 2\n".to_owned(), LINE_NUMBER),
                (" 3\n".to_owned(), ERROR_LINE_NUMBER),
                (" 4".to_owned(), LINE_NUMBER),
            ]
        );
    }
}
