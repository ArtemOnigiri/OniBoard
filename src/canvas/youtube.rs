//! YouTube videos on the board: a pasted link becomes a card with the video's preview, the
//! YouTube logo and the title. The card moves and resizes like an image; its button opens the
//! video in the browser.

use std::{collections::HashMap, ops::Range, process::Command, sync::Arc, thread, time::Duration};

use bevy::{
    prelude::*,
    render::render_resource::{AsBindGroup, ShaderType},
    shader::ShaderRef,
    sprite::Anchor,
    sprite_render::{AlphaMode2d, Material2d, Material2dPlugin},
    text::{FontCx, FontSize, LayoutCx, LineBreak, LineHeight, TextLayout},
};
use image::{DynamicImage, ImageReader, Limits};
use serde::Deserialize;
use ureq::{Agent, http::Uri};
use uuid::Uuid;

use super::{
    CanvasCamera,
    board_images::{BoardImages, ImageAsset, ImageGeometry, ImageSnapshot, SyncVisibleImages},
    images::{BoardImage, PreparedImage, image_from_rgba},
    text::raster_points,
};

// The card's layout, in card widths from its top-left corner with y pointing down.
const PADDING: f32 = 0.035;
const THUMBNAIL: Rect = Rect {
    min: Vec2::new(PADDING, PADDING),
    max: Vec2::new(1.0 - PADDING, PADDING + (1.0 - 2.0 * PADDING) * 9.0 / 16.0),
};
const THUMBNAIL_RADIUS: f32 = 0.016;
const BUTTON_SIZE: f32 = 0.1;
const BUTTON_INSET: f32 = 0.035;
/// The button that opens the video, in the top-right corner of the preview.
const BUTTON: Rect = Rect {
    min: Vec2::new(
        THUMBNAIL.max.x - BUTTON_INSET - BUTTON_SIZE,
        THUMBNAIL.min.y + BUTTON_INSET,
    ),
    max: Vec2::new(
        THUMBNAIL.max.x - BUTTON_INSET,
        THUMBNAIL.min.y + BUTTON_INSET + BUTTON_SIZE,
    ),
};
const BUTTON_RADIUS: f32 = 0.014;
const TEXT_LEFT: f32 = 0.08;
const LABEL_CENTER: f32 = THUMBNAIL.max.y + 0.075;
const LOGO_HEIGHT: f32 = 0.04;
const LOGO: Rect = Rect {
    min: Vec2::new(TEXT_LEFT, LABEL_CENTER - LOGO_HEIGHT * 0.5),
    max: Vec2::new(
        TEXT_LEFT + LOGO_HEIGHT * 1.43,
        LABEL_CENTER + LOGO_HEIGHT * 0.5,
    ),
};
const LOGO_RADIUS: f32 = 0.011;
const LABEL_LEFT: f32 = LOGO.max.x + 0.022;
const LABEL_FONT: f32 = 0.034;
const TITLE_TOP: f32 = LABEL_CENTER + 0.05;
const TITLE_FONT: f32 = 0.05;
const TITLE_LINE_HEIGHT: f32 = 1.3;
const TITLE_LINES: usize = 2;
const TITLE_WIDTH: f32 = 1.0 - 2.0 * TEXT_LEFT;
const CARD_RADIUS: f32 = 0.024;
/// The card's height in card widths.
const CARD_ASPECT: f32 = TITLE_TOP + TITLE_FONT * TITLE_LINE_HEIGHT * TITLE_LINES as f32 + 0.06;
/// Base size in screen points before fitting and scaling a pasted card.
pub(super) const CARD_SIZE: Vec2 = Vec2::new(420.0, 420.0 * CARD_ASPECT);
/// Kurale has no bold face, so the title is drawn twice this many font sizes apart.
const BOLD_OFFSET: f32 = 0.04;
/// Parley lays text out at this size unless told otherwise.
const LAYOUT_FONT_SIZE: f32 = 16.0;

const BACKGROUND: Color = Color::WHITE;
const BORDER: Color = Color::srgb_u8(222, 222, 226);
const BUTTON_COLOR: Color = Color::srgb_u8(236, 236, 240);
const ICON_COLOR: Color = Color::srgb_u8(40, 40, 46);
const LOGO_COLOR: Color = Color::srgb_u8(255, 0, 0);
const LABEL_COLOR: Color = Color::srgb_u8(96, 96, 112);
const TITLE_COLOR: Color = Color::srgb_u8(17, 17, 17);

const MAX_TITLE_CHARS: usize = 200;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_THUMBNAIL_BYTES: u64 = 8 * 1024 * 1024;

pub(super) struct YouTubePlugin;

impl Plugin for YouTubePlugin {
    fn build(&self, app: &mut App) {
        app.add_plugins(Material2dPlugin::<YouTubeCardMaterial>::default())
            .add_systems(Startup, setup_card_assets)
            .add_systems(
                Update,
                (attach_cards, wrap_titles, place_cards)
                    .chain()
                    .after(SyncVisibleImages),
            );
    }
}

/// A link to a YouTube video, reduced to the video and the time it starts at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct YouTubeLink {
    pub id: String,
    pub start: Option<String>,
}

impl YouTubeLink {
    /// Recognizes `text` that is only a link to a YouTube video.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() || text.len() > 2048 || text.chars().any(char::is_whitespace) {
            return None;
        }
        let with_scheme;
        let text = if text.contains("://") {
            text
        } else {
            with_scheme = format!("https://{text}");
            &with_scheme
        };
        let uri: Uri = text.parse().ok()?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) {
            return None;
        }
        let host = uri.host()?.to_ascii_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host);
        let query = uri.query().unwrap_or("");
        let param = |name: &str| {
            query.split('&').find_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                (key == name).then_some(value)
            })
        };
        let mut segments = uri.path().split('/').filter(|segment| !segment.is_empty());
        let id = match host {
            "youtu.be" => segments.next()?,
            "youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" => {
                match segments.next()? {
                    "watch" => param("v")?,
                    "shorts" | "embed" | "live" | "v" => segments.next()?,
                    _ => return None,
                }
            }
            _ => return None,
        };
        if !valid_id(id) {
            return None;
        }
        let start = param("t")
            .or_else(|| param("start"))
            .filter(|start| valid_start(start))
            .map(str::to_owned);
        Some(Self {
            id: id.to_owned(),
            start,
        })
    }

    pub(super) fn is_valid(&self) -> bool {
        valid_id(&self.id) && self.start.as_deref().is_none_or(valid_start)
    }

    pub(super) fn url(&self) -> String {
        match &self.start {
            Some(start) => format!("https://www.youtube.com/watch?v={}&t={start}", self.id),
            None => format!("https://www.youtube.com/watch?v={}", self.id),
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_start(start: &str) -> bool {
    !start.is_empty()
        && start.len() <= 12
        && start
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'h' | b'm' | b's'))
}

/// A video on the board: its preview is an ordinary image asset.
pub(super) struct YouTubeVideo {
    pub asset: Arc<ImageAsset>,
    pub link: YouTubeLink,
    pub title: Arc<str>,
}

/// The preview and title fetched for a pasted link.
pub(super) struct FetchedVideo {
    pub image: PreparedImage,
    pub link: YouTubeLink,
    pub title: Arc<str>,
}

impl FetchedVideo {
    pub(super) fn fetch(link: YouTubeLink, max_size: u32) -> Option<Self> {
        let agent: Agent = Agent::config_builder()
            .https_only(true)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build()
            .into();
        let thumbnail = fetch_thumbnail(&agent, &link.id, max_size)
            .inspect_err(|error| warn!("Could not load the YouTube preview: {error}"))
            .ok()?;
        let title = fetch_title(&agent, &link)
            .inspect_err(|error| warn!("Could not load the YouTube title: {error}"))
            .unwrap_or_else(|_| "YouTube".into());
        Some(Self {
            image: PreparedImage::new(image_from_rgba(thumbnail.into_rgba8()))?,
            link,
            title: Arc::from(clean_title(&title)),
        })
    }
}

type FetchResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn fetch_title(agent: &Agent, link: &YouTubeLink) -> FetchResult<String> {
    #[derive(Deserialize)]
    struct OEmbed {
        title: String,
    }
    let canonical = YouTubeLink {
        id: link.id.clone(),
        start: None,
    };
    let response: OEmbed = agent
        .get("https://www.youtube.com/oembed")
        .query("url", canonical.url())
        .query("format", "json")
        .call()?
        .into_body()
        .read_json()?;
    Ok(response.title)
}

/// The largest preview the video has, without the bars of 4:3 previews.
fn fetch_thumbnail(agent: &Agent, id: &str, max_size: u32) -> FetchResult<DynamicImage> {
    let download = |name: &str| -> FetchResult<DynamicImage> {
        let bytes = agent
            .get(format!("https://i.ytimg.com/vi/{id}/{name}.jpg"))
            .call()?
            .into_body()
            .with_config()
            .limit(MAX_THUMBNAIL_BYTES)
            .read_to_vec()?;
        let mut reader = ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
        let mut limits = Limits::default();
        limits.max_image_width = Some(max_size);
        limits.max_image_height = Some(max_size);
        reader.limits(limits);
        Ok(reader.decode()?)
    };
    if let Ok(image) = download("maxresdefault") {
        return Ok(image);
    }
    // This preview is 4:3 with black bars above and below a 16:9 frame.
    let image = download("hqdefault")?;
    let (width, height) = (image.width(), image.height());
    let frame = width * 9 / 16;
    Ok(if frame > 0 && frame < height {
        image.crop_imm(0, (height - frame) / 2, width, frame)
    } else {
        image
    })
}

fn clean_title(title: &str) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = title.chars();
    let mut clean: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        clean.push('…');
    }
    clean
}

/// Opens the video in the default browser.
pub(super) fn open_in_browser(link: &YouTubeLink) {
    if !link.is_valid() {
        return;
    }
    let url = link.url();
    let command = if cfg!(target_os = "macos") {
        Command::new("open").arg(&url).spawn()
    } else if cfg!(target_os = "windows") {
        Command::new("explorer").arg(&url).spawn()
    } else {
        Command::new("xdg-open").arg(&url).spawn()
    };
    match command {
        // Reap the launcher so it does not linger after it exits.
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => warn!("Could not open {url}: {error}"),
    }
}

/// Moves `geometry` to the card's proportions, keeping its width and top edge.
pub(super) fn card_geometry(geometry: ImageGeometry) -> ImageGeometry {
    let rect = geometry.rect();
    let height = rect.width() * CARD_ASPECT;
    ImageGeometry {
        translation: Vec3::new(
            rect.center().x,
            rect.max.y - height * 0.5,
            geometry.translation.z,
        ),
        size: Vec2::new(rect.width(), height),
    }
}

/// The part of a card at `geometry` that `area` covers on the board.
fn card_area(geometry: ImageGeometry, area: Rect) -> Rect {
    let rect = geometry.rect();
    let width = rect.width();
    let place = |point: Vec2| Vec2::new(rect.min.x + point.x * width, rect.max.y - point.y * width);
    Rect::from_corners(place(area.min), place(area.max))
}

/// The video whose open button is the top thing under `point`.
pub(super) fn button_at(board: &BoardImages, point: Vec2) -> Option<YouTubeLink> {
    let item = board.at(point)?;
    let video = item.youtube()?;
    card_area(item.geometry, BUTTON)
        .contains(point)
        .then(|| video.link.clone())
}

/// The card's background, preview, button and logo, drawn over the preview's transparent sprite.
#[derive(Asset, TypePath, AsBindGroup, Clone)]
struct YouTubeCardMaterial {
    #[uniform(0)]
    style: CardStyle,
    #[texture(1)]
    #[sampler(2)]
    thumbnail: Handle<Image>,
}

#[derive(Clone, ShaderType)]
struct CardStyle {
    size: Vec2,
    thumbnail: Vec4,
    button: Vec4,
    logo: Vec4,
    card_radius: f32,
    thumbnail_radius: f32,
    button_radius: f32,
    logo_radius: f32,
    background: LinearRgba,
    border: LinearRgba,
    button_color: LinearRgba,
    icon: LinearRgba,
    logo_color: LinearRgba,
}

impl YouTubeCardMaterial {
    fn new(thumbnail: Handle<Image>) -> Self {
        let corners = |rect: Rect| rect.min.extend(rect.max.x).extend(rect.max.y);
        Self {
            style: CardStyle {
                size: Vec2::new(1.0, CARD_ASPECT),
                thumbnail: corners(THUMBNAIL),
                button: corners(BUTTON),
                logo: corners(LOGO),
                card_radius: CARD_RADIUS,
                thumbnail_radius: THUMBNAIL_RADIUS,
                button_radius: BUTTON_RADIUS,
                logo_radius: LOGO_RADIUS,
                background: BACKGROUND.to_linear(),
                border: BORDER.to_linear(),
                button_color: BUTTON_COLOR.to_linear(),
                icon: ICON_COLOR.to_linear(),
                logo_color: LOGO_COLOR.to_linear(),
            },
            thumbnail,
        }
    }
}

impl Material2d for YouTubeCardMaterial {
    fn fragment_shader() -> ShaderRef {
        "embedded://board/youtube_card.wesl".into()
    }

    fn alpha_mode(&self) -> AlphaMode2d {
        AlphaMode2d::Blend
    }
}

#[derive(Resource)]
struct CardAssets {
    rectangle: Handle<Mesh>,
}

fn setup_card_assets(mut commands: Commands, mut meshes: ResMut<Assets<Mesh>>) {
    commands.insert_resource(CardAssets {
        rectangle: meshes.add(Rectangle::new(1.0, 1.0)),
    });
}

/// The card drawn for a video, a child of the preview's sprite.
#[derive(Component)]
struct CardFace(Uuid);

/// Text on a video's card, a child of the preview's sprite.
#[derive(Component)]
struct CardText {
    id: Uuid,
    kind: CardTextKind,
}

#[derive(Clone, Copy, PartialEq)]
enum CardTextKind {
    Label,
    /// One of the two copies that make the title bold.
    Title {
        shifted: bool,
    },
}

/// A title that has yet to be broken into lines.
#[derive(Component)]
struct PendingTitle;

fn attach_cards(
    mut commands: Commands,
    board: Res<BoardImages>,
    assets: Option<Res<CardAssets>>,
    mut materials: ResMut<Assets<YouTubeCardMaterial>>,
    mut sprites: Query<(Entity, &BoardImage, &mut Sprite), Added<BoardImage>>,
) {
    let Some(assets) = assets else { return };
    for (entity, image, mut sprite) in &mut sprites {
        if board
            .get(image.id)
            .and_then(ImageSnapshot::youtube)
            .is_none()
        {
            continue;
        }
        // The card draws the preview itself, with rounded corners.
        sprite.color = Color::NONE;
        let material = materials.add(YouTubeCardMaterial::new(sprite.image.clone()));
        let id = image.id;
        commands.entity(entity).with_children(|card| {
            card.spawn((
                CardFace(id),
                Mesh2d(assets.rectangle.clone()),
                MeshMaterial2d(material),
                Transform::default(),
                Pickable::IGNORE,
            ));
            card.spawn((
                CardText {
                    id,
                    kind: CardTextKind::Label,
                },
                Text2d::new("YouTube"),
                TextFont::from_font_size(LAYOUT_FONT_SIZE),
                TextColor(LABEL_COLOR),
                TextLayout::new(Justify::Left, LineBreak::NoWrap),
                Anchor::CENTER_LEFT,
                Transform::default(),
                Pickable::IGNORE,
            ));
            for shifted in [false, true] {
                card.spawn((
                    CardText {
                        id,
                        kind: CardTextKind::Title { shifted },
                    },
                    PendingTitle,
                    Text2d::default(),
                    TextFont::from_font_size(LAYOUT_FONT_SIZE),
                    TextColor(TITLE_COLOR),
                    LineHeight::RelativeToFont(TITLE_LINE_HEIGHT),
                    TextLayout::new(Justify::Left, LineBreak::NoWrap),
                    Anchor::TOP_LEFT,
                    Transform::default(),
                    Pickable::IGNORE,
                ));
            }
        });
    }
}

/// Gives titles their lines once the font is ready. The lines are fixed, so that the title
/// wraps the same way at every zoom.
fn wrap_titles(
    mut commands: Commands,
    board: Res<BoardImages>,
    fonts: Res<Assets<Font>>,
    contexts: Option<(ResMut<FontCx>, ResMut<LayoutCx>)>,
    mut titles: Query<(Entity, &CardText, &mut Text2d), With<PendingTitle>>,
) {
    let Some((mut font_cx, mut layout_cx)) = contexts else {
        return;
    };
    let mut wrapped = HashMap::new();
    for (entity, text, mut title) in &mut titles {
        let Some(video) = board.get(text.id).and_then(ImageSnapshot::youtube) else {
            continue;
        };
        let lines = wrapped
            .entry(text.id)
            .or_insert_with(|| wrap_title(&video.title, &fonts, &mut font_cx, &mut layout_cx));
        if let Some(lines) = lines {
            title.0.clone_from(lines);
            commands.entity(entity).remove::<PendingTitle>();
        }
    }
}

/// Breaks `title` into lines that fit the card, ending the last with an ellipsis when the title
/// does not fit. Returns `None` while the font is not ready.
fn wrap_title(
    title: &str,
    fonts: &Assets<Font>,
    font_cx: &mut FontCx,
    layout_cx: &mut LayoutCx,
) -> Option<String> {
    if title.is_empty() {
        return Some(String::new());
    }
    let font = TextFont::default().font;
    let max_width = (TITLE_WIDTH / TITLE_FONT - BOLD_OFFSET) * LAYOUT_FONT_SIZE;
    // Lays out `text` and returns its lines and the width of the widest.
    let mut measure = |text: &str, width: Option<f32>| -> Option<(Vec<Range<usize>>, f32)> {
        let family = font.resolve_font_family(fonts).ok()?;
        let mut builder = layout_cx
            .0
            .ranged_builder(&mut font_cx.context, text, 1.0, true);
        builder.push_default(family);
        let mut layout = builder.build(text);
        layout.break_all_lines(width);
        let lines = layout.lines().map(|line| line.text_range()).collect();
        // Glyphs have no width until the font has been loaded.
        (layout.width() > 0.0).then_some((lines, layout.width()))
    };
    let (lines, _) = measure(title, Some(max_width))?;
    let line = |range: &Range<usize>| title[range.clone()].trim();
    if lines.len() <= TITLE_LINES {
        return Some(lines.iter().map(line).collect::<Vec<_>>().join("\n"));
    }
    let mut kept: Vec<_> = lines[..TITLE_LINES - 1].iter().map(line).collect();
    let mut last = line(&lines[TITLE_LINES - 1]).to_owned();
    let ending = loop {
        let candidate = format!("{}…", last.trim_end());
        if last.is_empty() || measure(&candidate, None)?.1 <= max_width {
            break candidate;
        }
        last.pop();
    };
    kept.push(&ending);
    Some(kept.join("\n"))
}

/// The offset from `z` to the depth `steps` representable values above it, so that a card's
/// parts stay between the item and the next one up.
fn depth_above(z: f32, steps: usize) -> f32 {
    let mut above = z;
    for _ in 0..steps {
        above = above.next_up();
    }
    above - z
}

/// Keeps cards and their text on their items, with glyphs rasterized near their size on screen.
fn place_cards(
    board: Res<BoardImages>,
    camera: Single<&Projection, With<CanvasCamera>>,
    sprites: Query<&Sprite>,
    mut materials: ResMut<Assets<YouTubeCardMaterial>>,
    mut faces: Query<
        (
            &CardFace,
            &ChildOf,
            &mut Transform,
            &MeshMaterial2d<YouTubeCardMaterial>,
        ),
        Without<CardText>,
    >,
    mut texts: Query<(&CardText, &mut Transform, &mut TextFont), Without<CardFace>>,
) {
    let Projection::Orthographic(projection) = *camera else {
        return;
    };
    for (face, parent, mut transform, material) in &mut faces {
        let Some(item) = board.get(face.0) else {
            continue;
        };
        let geometry = item.geometry;
        transform.set_if_neq(
            Transform::from_xyz(0.0, 0.0, depth_above(geometry.translation.z, 1))
                .with_scale(geometry.size.extend(1.0)),
        );
        // Larger textures replace the thumbnail when the item is zoomed in.
        if let Ok(sprite) = sprites.get(parent.parent())
            && materials
                .get(&material.0)
                .is_some_and(|card| card.thumbnail != sprite.image)
            && let Some(mut card) = materials.get_mut(&material.0)
        {
            card.thumbnail = sprite.image.clone();
        }
    }
    for (text, mut transform, mut font) in &mut texts {
        let Some(item) = board.get(text.id) else {
            continue;
        };
        let geometry = item.geometry;
        let width = geometry.size.x;
        let (corner, size) = match text.kind {
            CardTextKind::Label => (Vec2::new(LABEL_LEFT, LABEL_CENTER), LABEL_FONT),
            CardTextKind::Title { shifted } => (
                Vec2::new(
                    TEXT_LEFT
                        + if shifted {
                            BOLD_OFFSET * TITLE_FONT
                        } else {
                            0.0
                        },
                    TITLE_TOP,
                ),
                TITLE_FONT,
            ),
        };
        let font_size = size * width;
        let raster = raster_points(font_size / projection.scale);
        let magnification = font_size / raster;
        // Children are placed from the centre of the card.
        let position = (corner - Vec2::new(0.5, CARD_ASPECT * 0.5)) * width * Vec2::new(1.0, -1.0);
        transform.set_if_neq(
            Transform::from_translation(position.extend(depth_above(geometry.translation.z, 2)))
                .with_scale(Vec3::new(magnification, magnification, 1.0)),
        );
        if font.font_size != FontSize::Px(raster) {
            font.font_size = FontSize::Px(raster);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(id: &str, start: Option<&str>) -> Option<YouTubeLink> {
        Some(YouTubeLink {
            id: id.into(),
            start: start.map(Into::into),
        })
    }

    #[test]
    fn recognizes_links_to_videos() {
        for (text, expected) in [
            (
                "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                link("dQw4w9WgXcQ", None),
            ),
            (
                "  youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=42s\n",
                link("dQw4w9WgXcQ", Some("42s")),
            ),
            (
                "https://youtu.be/dQw4w9WgXcQ?t=90",
                link("dQw4w9WgXcQ", Some("90")),
            ),
            (
                "https://m.youtube.com/shorts/dQw4w9WgXcQ?si=abc",
                link("dQw4w9WgXcQ", None),
            ),
            (
                "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?start=10",
                link("dQw4w9WgXcQ", Some("10")),
            ),
            (
                "https://YouTube.com/live/dQw4w9WgXcQ",
                link("dQw4w9WgXcQ", None),
            ),
            ("https://www.youtube.com/watch?v=short", None),
            (
                "https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw",
                None,
            ),
            ("https://example.com/watch?v=dQw4w9WgXcQ", None),
            ("see https://youtu.be/dQw4w9WgXcQ", None),
            ("ftp://youtu.be/dQw4w9WgXcQ", None),
            (
                "https://youtu.be/dQw4w9WgXcQ?t=1;rm",
                link("dQw4w9WgXcQ", None),
            ),
        ] {
            assert_eq!(YouTubeLink::parse(text), expected, "{text}");
        }
    }

    #[test]
    fn opens_the_canonical_link() {
        assert_eq!(
            link("dQw4w9WgXcQ", Some("1m2s")).unwrap().url(),
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m2s"
        );
    }

    fn wrap(title: &str) -> String {
        use bevy::text::load_font_assets_into_font_collection;

        let mut app = App::new();
        app.init_resource::<Assets<Font>>()
            .init_resource::<FontCx>()
            .init_resource::<LayoutCx>()
            .add_systems(Update, load_font_assets_into_font_collection);
        super::super::fonts::install(&mut app);
        app.update();
        let world = app.world_mut();
        let mut font_cx = world.remove_resource::<FontCx>().unwrap();
        let mut layout_cx = world.remove_resource::<LayoutCx>().unwrap();
        wrap_title(
            title,
            world.resource::<Assets<Font>>(),
            &mut font_cx,
            &mut layout_cx,
        )
        .unwrap()
    }

    #[test]
    fn titles_take_at_most_two_lines() {
        assert_eq!(wrap("A World Without Meaning"), "A World Without Meaning");
        let long = "A very long video title that cannot fit on two lines of the card \
            and therefore ends with an ellipsis somewhere on the second line";
        let wrapped = wrap(long);
        let lines: Vec<_> = wrapped.lines().collect();
        assert_eq!(lines.len(), 2, "{wrapped}");
        assert!(lines[1].ends_with('…'), "{wrapped}");
        assert!(long.starts_with(lines[0]), "{wrapped}");
    }

    #[test]
    fn shortens_long_titles_to_one_line_of_words() {
        assert_eq!(clean_title("  A\n title\t here "), "A title here");
        let long = "x".repeat(MAX_TITLE_CHARS + 5);
        assert_eq!(clean_title(&long).chars().count(), MAX_TITLE_CHARS + 1);
    }
}
