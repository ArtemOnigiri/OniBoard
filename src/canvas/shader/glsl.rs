use naga::{
    ShaderStage,
    front::glsl,
    valid::{Capabilities, ValidationFlags, Validator},
};

pub(super) const DEFAULT_SOURCE: &str = r#"void mainImage(out vec4 fragColor, in vec2 fragCoord)
{
    vec2 uv = fragCoord / iResolution.xy;
    vec3 color = 0.5 + 0.5 * cos(iTime + uv.xyx + vec3(0., 2., 4.));
    fragColor = vec4(color, 1.0);
}
"#;

const HEADER: &str = r#"#version 450
layout(set = 0, binding = 0, std140) uniform BoardInputs {
    vec3 iResolution;
    vec4 iMouse;
    vec4 iDate;
    float iTime;
    float iTimeDelta;
    float iFrameRate;
    int iFrame;
    vec2 board_offset;
};
const float iSampleRate = 44100.0;
#define dFdy(x) (-dFdy(x))
vec4 board_frag_coord;
#define gl_FragCoord board_frag_coord
layout(location = 0) out vec4 board_color;
"#;

const FOOTER: &str = r#"
#undef gl_FragCoord
vec3 board_to_linear(vec3 color) {
    color = clamp(color, 0.0, 1.0);
    return mix(pow((color + 0.055) / 1.055, vec3(2.4)), color / 12.92,
               lessThanEqual(color, vec3(0.04045)));
}

void main() {
    // The target holds only the visible part of the pane, which starts at board_offset.
    vec2 pane_coord = gl_FragCoord.xy + board_offset;
    board_frag_coord = vec4(pane_coord.x, iResolution.y - pane_coord.y, gl_FragCoord.zw);
    vec4 color = vec4(0.0);
    mainImage(color, board_frag_coord.xy);
    board_color = vec4(board_to_linear(color.rgb), 1.0);
}
"#;

/// A compile failure with the editor lines (1-based) it points at, when known.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct CompileError {
    pub message: String,
    pub lines: Vec<usize>,
}

impl From<String> for CompileError {
    fn from(message: String) -> Self {
        Self {
            message,
            lines: Vec::new(),
        }
    }
}

pub(super) fn compile(source: &str) -> Result<String, CompileError> {
    let source = source.trim_start_matches('\u{feff}');
    // A copied Image pass usually omits this directive. Preserve its line if it is present.
    let source = if let Some(directive) = source.trim_start().strip_prefix("#version")
        && let Some((version, rest)) = directive.split_once('\n')
        && version.trim() == "300 es"
    {
        let preceding_lines = source
            .bytes()
            .take_while(u8::is_ascii_whitespace)
            .filter(|&byte| byte == b'\n')
            .count();
        format!("{}{rest}", "\n".repeat(preceding_lines + 1))
    } else {
        source.to_owned()
    };
    let wrapped = format!("{HEADER}{source}\n{FOOTER}");
    let header_lines = HEADER.lines().count();
    let source_lines = source.lines().count().max(1);
    // Lines of the wrapped shader that come from the editor, in editor numbering.
    let editor_line = |line: u32| {
        let line = line as usize;
        (header_lines + 1..=header_lines + source_lines)
            .contains(&line)
            .then(|| line - header_lines)
    };
    let mut options = glsl::Options::from(ShaderStage::Fragment);
    options.defines.insert("GL_ES".into(), "1".into());
    let module = glsl::Frontend::default()
        .parse(&options, &wrapped)
        .map_err(|errors| {
            let mut messages = Vec::new();
            let mut lines = Vec::new();
            for error in errors.errors.iter().take(4) {
                match editor_line(error.meta.location(&wrapped).line_number) {
                    Some(line) => {
                        messages.push(format!("Line {line} — {error}"));
                        lines.push(line);
                    }
                    None => messages.push(error.to_string()),
                }
            }
            CompileError {
                message: messages.join("\n"),
                lines,
            }
        })?;

    if module.global_variables.iter().any(|(_, global)| {
        global
            .binding
            .as_ref()
            .is_some_and(|binding| binding.group != 0 || binding.binding != 0)
            || matches!(
                global.space,
                naga::AddressSpace::Storage { .. } | naga::AddressSpace::Handle
            )
    }) {
        return Err(String::from(
            "Only single-pass Image shaders with built-in inputs are supported.",
        )
        .into());
    }

    let info = Validator::new(ValidationFlags::all(), Capabilities::empty())
        .validate(&module)
        .map_err(|error| {
            let lines: Vec<_> = error
                .spans()
                .filter_map(|(span, _)| editor_line(span.location(&wrapped).line_number))
                .collect();
            let message = format!(
                "{error}: {}",
                std::error::Error::source(&error).unwrap_or(&error)
            );
            CompileError {
                message: match lines.first() {
                    Some(line) => format!("Line {line} — {message}"),
                    None => message,
                },
                lines,
            }
        })?;
    naga::back::wgsl::write_string(&module, &info, naga::back::wgsl::WriterFlags::empty())
        .map_err(|error| error.to_string().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_an_image_pass_with_the_standard_inputs_to_valid_wgsl() {
        let image_pass = r#"#version 300 es
precision highp float;

#ifdef GL_ES
#define PHASE 0.25
#endif

void mainImage(out vec4 color, in vec2 pixel) {
    vec2 uv = (pixel + gl_FragCoord.xy + iMouse.xy) / iResolution.xy;
    float t = iTime + iTimeDelta + float(iFrame) / max(iFrameRate, 1.0);
    float angle = atan(uv.y, uv.x);
    float phase = mod(t + iDate.w / iSampleRate, 1.0) + PHASE;
    color = vec4(uv, cos(angle + phase) + dFdy(uv.y), 1.0);
}
"#;
        for source in [DEFAULT_SOURCE, image_pass] {
            let wgsl = compile(source).unwrap();
            let module = naga::front::wgsl::parse_str(&wgsl).unwrap();
            Validator::new(ValidationFlags::all(), Capabilities::empty())
                .validate(&module)
                .unwrap();
            assert_eq!(module.entry_points[0].name, "main");
            let (_, uniforms) = module
                .global_variables
                .iter()
                .find(|(_, global)| global.binding.is_some())
                .unwrap();
            let naga::TypeInner::Struct { members, span } = &module.types[uniforms.ty].inner else {
                panic!("the inputs must share one uniform block");
            };
            assert_eq!(*span as usize, super::super::preview::UNIFORM_BYTES);
            assert!(
                members
                    .iter()
                    .map(|member| member.offset)
                    .eq([0, 16, 32, 48, 52, 56, 60, 64])
            );
        }
    }

    #[test]
    fn reports_editor_line_numbers_for_unavailable_channels() {
        let source = "void mainImage(out vec4 color, in vec2 pos) {\n    color = texture(iChannel0, pos);\n}";
        let error = compile(source).unwrap_err();
        assert!(error.message.contains("Line 2"), "{error:?}");
        assert!(error.message.contains("iChannel0"), "{error:?}");
        assert_eq!(error.lines, [2]);
    }

    #[test]
    fn reports_editor_lines_of_validation_errors() {
        let source = "void mainImage(out vec4 color, in vec2 pos) {\n    color = vec4(1.0);\n}\n\nfloat broken() {\n    return;\n}";
        let error = compile(source).unwrap_err();
        assert!(!error.lines.is_empty(), "{error:?}");
        assert!(
            error.lines.iter().all(|line| (5..=7).contains(line)),
            "{error:?}"
        );
    }
}
