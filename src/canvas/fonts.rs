use bevy::{
    asset::uuid_handle,
    prelude::*,
    text::{DEFAULT_FONT_DATA, FontSource},
};

const FIRA_MONO: Handle<Font> = uuid_handle!("eb27802f-e48b-44dd-9474-2ec10adebf0e");
const KURALE: &[u8] = include_bytes!("../fonts/kurale/Kurale-Regular.ttf");

pub(super) fn install(app: &mut App) {
    let mut fonts = app.world_mut().resource_mut::<Assets<Font>>();
    fonts
        .insert(FIRA_MONO.id(), Font::from_bytes(DEFAULT_FONT_DATA.to_vec()))
        .expect("the shader editor font has a fixed asset ID");
    // Bevy's default TextFont resolves to this asset across UI and world-space text.
    fonts
        .insert(AssetId::default(), Font::from_bytes(KURALE.to_vec()))
        .expect("the default font has a fixed asset ID");
}

pub(super) fn code_font(size: f32) -> TextFont {
    // Code, caret and gutter layout rely on Fira Mono's advance widths.
    TextFont {
        font: FontSource::list([FontSource::from(FIRA_MONO), FontSource::default()]),
        ..TextFont::from_font_size(size)
    }
}

#[cfg(test)]
mod tests {
    use bevy::text::{FontCx, LayoutCx, load_font_assets_into_font_collection};

    use super::*;

    #[test]
    fn shapes_latin_and_cyrillic_board_text_and_keeps_monospace_code() {
        let mut app = App::new();
        app.init_resource::<Assets<Font>>()
            .init_resource::<FontCx>()
            .add_systems(Update, load_font_assets_into_font_collection);
        install(&mut app);
        app.update();

        let world = app.world_mut();
        let mut fonts = world.remove_resource::<FontCx>().unwrap();
        let assets = world.resource::<Assets<Font>>();
        let mut layout = LayoutCx::default();
        let cyrillic: String = ('\u{0410}'..='\u{044f}')
            .chain(['\u{0401}', '\u{0451}'])
            .collect();
        for (style, text, expected) in [
            (TextFont::default(), "Board notes ×•…—", KURALE),
            (TextFont::default(), cyrillic.as_str(), KURALE),
            (code_font(12.0), "0123456789", DEFAULT_FONT_DATA),
        ] {
            let mut builder = layout.ranged_builder(&mut fonts, text, 1.0, true);
            builder.push_default(style.font.resolve_font_family(assets).unwrap());
            let mut shaped = builder.build(text);
            shaped.break_all_lines(None);
            let mut count = 0;
            for run in shaped.lines().flat_map(|line| line.runs()) {
                assert!(run.font().data.as_ref() == expected);
                for cluster in run.clusters() {
                    for glyph in cluster.glyphs() {
                        assert_ne!(glyph.id, 0);
                        count += 1;
                    }
                }
            }
            assert_eq!(count, text.chars().count());
        }
    }
}
