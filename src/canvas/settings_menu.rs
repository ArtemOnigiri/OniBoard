mod credentials;
mod language;
pub(super) use credentials::read as read_api_key;
pub(super) use language::SearchLanguage;

use bevy::{
    clipboard::Clipboard,
    input::keyboard::{Key, KeyboardInput},
    input_focus::InputFocus,
    picking::hover::Hovered,
    prelude::*,
    ui::{InteractionDisabled, Pressed},
    ui_widgets::{Activate, Button},
    window::{PrimaryWindow, WindowEvent},
};
use zeroize::{Zeroize, Zeroizing};

use super::{CanvasCamera, SHORTCUT_MODIFIERS, setup_canvas};
use credentials::Status;
use language::LanguagePreference;

pub(super) fn api_key_available() -> Result<bool, &'static str> {
    match credentials::status() {
        Status::Saved => Ok(true),
        Status::Missing => Ok(false),
        Status::Invalid => Err(credentials::INVALID),
        Status::Unavailable => Err(credentials::UNAVAILABLE),
    }
}

const MAX_KEY_LEN: usize = 1024;
pub(super) const MUTED: Color = Color::srgb_u8(168, 173, 184);
pub(super) const FOREGROUND: Color = Color::srgb_u8(237, 239, 244);
pub(super) const BUTTON: Color = Color::srgb_u8(55, 59, 69);

pub(super) struct SettingsMenuPlugin;

#[derive(SystemSet, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct SettingsInput;

impl Plugin for SettingsMenuPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SettingsMenu>()
            .add_systems(Startup, spawn_menu.after(setup_canvas))
            .add_systems(First, read_menu_input.in_set(SettingsInput))
            .add_systems(
                Update,
                (
                    sync_menu.run_if(resource_changed::<SettingsMenu>),
                    style_buttons,
                ),
            );
    }
}

#[derive(Resource)]
pub(super) struct SettingsMenu {
    open: bool,
    /// Another modal dialog, which handles Escape itself.
    dialog: bool,
    blocks_board_input: bool,
    status: Status,
    language: LanguagePreference,
    key_revision: u64,
    key: Zeroizing<String>,
    selected: bool,
    error: Option<&'static str>,
}

impl Default for SettingsMenu {
    fn default() -> Self {
        Self {
            open: false,
            dialog: false,
            blocks_board_input: false,
            status: Status::default(),
            language: LanguagePreference::default(),
            key_revision: 0,
            key: Zeroizing::new(String::with_capacity(MAX_KEY_LEN)),
            selected: false,
            error: None,
        }
    }
}

impl SettingsMenu {
    pub(super) fn key_revision(&self) -> u64 {
        self.key_revision
    }

    pub(super) fn search_language(&self) -> SearchLanguage {
        self.language.current
    }

    fn select_language(&mut self, language: SearchLanguage) {
        if self.language.save(language).is_err() {
            self.error = Some("Could not save the search language.");
            return;
        }
        self.error = None;
    }

    pub(super) fn blocks_board_input(&self) -> bool {
        self.blocks_board_input
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// Blocks board input from the next frame while another modal dialog is open.
    pub(super) fn set_dialog(&mut self, open: bool) {
        self.dialog = open;
    }

    fn clear_entry(&mut self) {
        self.key.zeroize();
        self.selected = false;
    }

    fn close(&mut self) {
        self.open = false;
        self.clear_entry();
        self.error = None;
    }

    fn save(&mut self) {
        if !self.status.accepts_key() || self.key.is_empty() {
            return;
        }
        if credentials::save(&self.key) {
            self.key_revision = self.key_revision.wrapping_add(1);
            self.clear_entry();
            self.status = Status::Saved;
            self.error = None;
        } else {
            self.error = Some("Could not save the API key.");
        }
    }

    fn remove(&mut self) {
        if !matches!(self.status, Status::Saved | Status::Invalid) {
            return;
        }
        let removed = credentials::remove();
        self.key_revision = self.key_revision.wrapping_add(1);
        self.clear_entry();
        if removed {
            self.status = Status::Missing;
            self.error = None;
        } else {
            self.status = credentials::status();
            self.error = Some("Could not remove the API key.");
        }
    }

    fn insert(&mut self, text: &str, replace: bool) {
        let replacing = replace || self.selected;
        let len = if replacing { 0 } else { self.key.len() };
        if text.is_empty()
            || text.len() > MAX_KEY_LEN - len
            || !text.bytes().all(|byte| byte.is_ascii_graphic())
        {
            self.error = Some("Enter a single key without spaces.");
            return;
        }
        if replacing {
            self.clear_entry();
        }
        self.key.push_str(text);
        self.error = None;
    }
}

const MODIFIERS: [KeyCode; 6] = [
    KeyCode::SuperLeft,
    KeyCode::SuperRight,
    KeyCode::ControlLeft,
    KeyCode::ControlRight,
    KeyCode::AltLeft,
    KeyCode::AltRight,
];

fn read_menu_input(
    window: Single<(Entity, &Window), With<PrimaryWindow>>,
    mut events: MessageReader<WindowEvent>,
    mut menu: ResMut<SettingsMenu>,
    mut focus: ResMut<InputFocus>,
    mut clipboard: ResMut<Clipboard>,
    mut modifiers: Local<ButtonInput<KeyCode>>,
    text_editors: Query<(), super::navigation::TextFields>,
) {
    let (window_entity, window) = *window;
    // Consume board input for the whole frame when closing, including the release of a UI button.
    let blocking = menu.open || menu.dialog;
    if menu.blocks_board_input != blocking {
        menu.blocks_board_input = blocking;
    }
    for event in events.read() {
        match event {
            WindowEvent::WindowFocused(event)
                if event.window == window_entity && !event.focused =>
            {
                modifiers.reset_all();
            }
            WindowEvent::KeyboardInput(key) if key.window == window_entity => {
                if MODIFIERS.contains(&key.key_code) {
                    if key.state.is_pressed() {
                        modifiers.press(key.key_code);
                    } else {
                        modifiers.release(key.key_code);
                    }
                    continue;
                }
                if !window.focused || !key.state.is_pressed() {
                    continue;
                }
                // Escape in a text field only ends its editing.
                let editing_text = focus
                    .get()
                    .is_some_and(|entity| text_editors.contains(entity));
                if key.key_code == KeyCode::Escape
                    && !key.repeat
                    && !((editing_text || menu.dialog) && !menu.open)
                {
                    menu.blocks_board_input = true;
                    if menu.open {
                        menu.close();
                    } else {
                        focus.clear();
                        menu.status = credentials::status();
                        menu.open = true;
                    }
                } else if menu.open && menu.status.accepts_key() {
                    edit_entry(&mut menu, key, &modifiers, &mut clipboard);
                }
            }
            _ => {}
        }
    }
}

fn edit_entry(
    menu: &mut SettingsMenu,
    key: &KeyboardInput,
    modifiers: &ButtonInput<KeyCode>,
    clipboard: &mut Clipboard,
) {
    let command = modifiers.any_pressed(SHORTCUT_MODIFIERS)
        && !modifiers.any_pressed([KeyCode::AltLeft, KeyCode::AltRight]);
    let plain = modifiers.get_pressed().next().is_none();
    match &key.logical_key {
        logical if *logical == Key::Paste || command && shortcut(key, "v", KeyCode::KeyV) => {
            if !key.repeat {
                match clipboard.fetch_text().poll_result() {
                    Some(Ok(text)) => menu.insert(Zeroizing::new(text).trim(), true),
                    _ => menu.error = Some("Could not paste a key from the clipboard."),
                }
            }
        }
        _ if command && shortcut(key, "a", KeyCode::KeyA) => {
            menu.selected = !menu.key.is_empty();
        }
        Key::Backspace | Key::Delete if plain => {
            if menu.selected {
                menu.clear_entry();
            } else {
                menu.key.pop();
            }
            menu.error = None;
        }
        Key::Enter if plain && !key.repeat => menu.save(),
        Key::Character(_) if plain => {
            if let Some(text) = &key.text {
                menu.insert(text, false);
            }
        }
        _ => {}
    }
}

fn shortcut(key: &KeyboardInput, character: &str, fallback: KeyCode) -> bool {
    match &key.logical_key {
        Key::Character(text) if text.is_ascii() => text.eq_ignore_ascii_case(character),
        _ => key.key_code == fallback,
    }
}

#[derive(Component)]
enum MenuElement {
    Root,
    Entry,
    Status,
    Save,
    Remove,
}

#[derive(Component, Clone, Copy)]
enum MenuButton {
    Language(SearchLanguage),
    Close,
    Save,
    Remove,
}

fn spawn_menu(mut commands: Commands, camera: Single<Entity, With<CanvasCamera>>) {
    commands
        .spawn((
            MenuElement::Root,
            UiTargetCamera(*camera),
            GlobalZIndex(i32::MAX),
            Node {
                display: Display::None,
                position_type: PositionType::Absolute,
                left: px(0),
                top: px(0),
                width: percent(100),
                height: percent(100),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                padding: UiRect::all(px(16)),
                ..default()
            },
            BackgroundColor(Color::srgba(0.0, 0.0, 0.0, 0.64)),
        ))
        .with_children(|root| {
            root.spawn((
                Node {
                    width: percent(100),
                    max_width: px(460),
                    padding: UiRect::all(px(24)),
                    border: UiRect::all(px(1)),
                    border_radius: BorderRadius::all(px(12)),
                    flex_direction: FlexDirection::Column,
                    row_gap: px(14),
                    ..default()
                },
                BackgroundColor(Color::srgb_u8(39, 42, 49)),
                BorderColor::all(Color::srgb_u8(67, 72, 84)),
            ))
            .with_children(|panel| {
                panel.spawn(label("OpenAI API key", 22.0, FOREGROUND));
                panel
                    .spawn((
                        MenuElement::Entry,
                        Node {
                            min_height: px(42),
                            align_items: AlignItems::Center,
                            padding: UiRect::horizontal(px(12)),
                            border: UiRect::all(px(1)),
                            border_radius: BorderRadius::all(px(6)),
                            overflow: Overflow::clip_x(),
                            ..default()
                        },
                        BackgroundColor(Color::srgb_u8(27, 30, 36)),
                        BorderColor::all(Color::srgb_u8(93, 102, 125)),
                    ))
                    .with_child((EntryText, label("", 16.0, MUTED)));
                panel.spawn((MenuElement::Status, label("", 15.0, MUTED)));
                panel.spawn(label("Search language", 18.0, FOREGROUND));
                panel
                    .spawn(Node {
                        flex_wrap: FlexWrap::Wrap,
                        column_gap: px(8),
                        row_gap: px(8),
                        ..default()
                    })
                    .with_children(|buttons| {
                        for language in [SearchLanguage::English, SearchLanguage::Russian] {
                            spawn_button(buttons, language.name(), MenuButton::Language(language));
                        }
                    });
                panel.spawn(label(
                    "Applies to voice search and new image descriptions.",
                    15.0,
                    MUTED,
                ));
                panel
                    .spawn(Node {
                        justify_content: JustifyContent::FlexEnd,
                        flex_wrap: FlexWrap::Wrap,
                        column_gap: px(8),
                        row_gap: px(8),
                        ..default()
                    })
                    .with_children(|buttons| {
                        spawn_button(buttons, "Close", MenuButton::Close);
                        spawn_button(buttons, "Save", MenuButton::Save).insert(MenuElement::Save);
                        spawn_button(buttons, "Remove", MenuButton::Remove)
                            .insert(MenuElement::Remove);
                    });
            });
        });
}

#[derive(Component)]
struct EntryText;

pub(super) fn label(text: &str, size: f32, color: Color) -> impl Bundle {
    (
        Text::new(text),
        TextFont::from_font_size(size),
        TextColor(color),
        Pickable::IGNORE,
    )
}

fn spawn_button<'a>(
    parent: &'a mut ChildSpawnerCommands,
    text: &str,
    action: MenuButton,
) -> EntityCommands<'a> {
    let mut button = parent.spawn((
        action,
        Button,
        Hovered::default(),
        Node {
            padding: UiRect::axes(px(15), px(8)),
            border_radius: BorderRadius::all(px(6)),
            ..default()
        },
        BackgroundColor(BUTTON),
    ));
    button
        .with_child(label(text, 15.0, FOREGROUND))
        .observe(on_button);
    button
}

fn on_button(activate: On<Activate>, buttons: Query<&MenuButton>, mut menu: ResMut<SettingsMenu>) {
    if !menu.open {
        return;
    }
    match buttons.get(activate.entity) {
        Ok(MenuButton::Language(language)) => menu.select_language(*language),
        Ok(MenuButton::Close) => menu.close(),
        Ok(MenuButton::Save) => menu.save(),
        Ok(MenuButton::Remove) => menu.remove(),
        Err(_) => {}
    }
}

fn sync_menu(
    menu: Res<SettingsMenu>,
    mut elements: Query<(&MenuElement, &mut Node, Option<&mut Text>), Without<EntryText>>,
    mut entry: Single<(&mut Text, &mut TextColor), With<EntryText>>,
) {
    let status = menu.error.or(match menu.status {
        Status::Missing => None,
        Status::Saved => Some("API key saved."),
        Status::Invalid => Some(credentials::INVALID),
        Status::Unavailable => Some(credentials::UNAVAILABLE),
    });
    for (element, node, text) in &mut elements {
        let visible = match element {
            MenuElement::Root => menu.open,
            MenuElement::Entry | MenuElement::Save => menu.status.accepts_key(),
            MenuElement::Remove => matches!(menu.status, Status::Saved | Status::Invalid),
            MenuElement::Status => {
                if let Some(mut text) = text {
                    text.set_if_neq(Text::new(status.unwrap_or_default()));
                }
                status.is_some()
            }
        };
        node.map_unchanged(|node| &mut node.display)
            .set_if_neq(if visible {
                Display::Flex
            } else {
                Display::None
            });
    }

    let (text, color) = &mut *entry;
    if menu.key.is_empty() {
        text.set_if_neq(Text::new("Paste or type your key"));
        color.set_if_neq(TextColor(MUTED));
    } else {
        text.set_if_neq(Text::new("•".repeat(menu.key.len().min(20))));
        color.set_if_neq(TextColor(if menu.selected {
            Color::srgb_u8(145, 181, 255)
        } else {
            FOREGROUND
        }));
    }
}

fn style_buttons(
    mut commands: Commands,
    menu: Res<SettingsMenu>,
    mut buttons: Query<(
        Entity,
        &MenuButton,
        &Hovered,
        Has<Pressed>,
        Has<InteractionDisabled>,
        &mut BackgroundColor,
    )>,
) {
    for (entity, action, hovered, pressed, was_disabled, mut background) in &mut buttons {
        let disabled = matches!(action, MenuButton::Save) && menu.key.is_empty();
        if disabled != was_disabled {
            if disabled {
                commands.entity(entity).insert(InteractionDisabled);
            } else {
                commands.entity(entity).remove::<InteractionDisabled>();
            }
        }
        let selected =
            matches!(action, MenuButton::Language(language) if *language == menu.search_language());
        background.set_if_neq(BackgroundColor(if disabled {
            Color::srgb_u8(45, 48, 55)
        } else if selected {
            Color::srgb_u8(54, 92, 160)
        } else if pressed {
            Color::srgb_u8(59, 71, 94)
        } else if hovered.get() {
            Color::srgb_u8(72, 78, 94)
        } else {
            BUTTON
        }));
    }
}

#[cfg(test)]
mod tests {
    use bevy::input::ButtonState;

    use super::*;

    fn menu_app() -> (App, Entity) {
        let mut app = App::new();
        app.add_message::<WindowEvent>()
            .init_resource::<InputFocus>()
            .init_resource::<Clipboard>()
            .add_plugins(SettingsMenuPlugin);
        let window = app
            .world_mut()
            .spawn((
                Window {
                    focused: true,
                    ..default()
                },
                PrimaryWindow,
            ))
            .id();
        app.world_mut().spawn(CanvasCamera);
        (app, window)
    }

    #[test]
    fn language_buttons_save_immediately_without_touching_the_api_key() {
        let directory =
            std::env::temp_dir().join(format!("board-language-{}", uuid::Uuid::new_v4()));
        let (mut app, _) = menu_app();
        {
            let mut menu = app.world_mut().resource_mut::<SettingsMenu>();
            menu.language = LanguagePreference::load(Some(directory.clone()), Some("en-US"));
            menu.open = true;
            menu.status = Status::Missing;
            menu.insert("test-key", false);
        }
        app.update();
        for (language, locale) in [
            (SearchLanguage::Russian, "en-US"),
            (SearchLanguage::English, "ru-RU"),
        ] {
            let world = app.world_mut();
            let entity = world
                .query::<(Entity, &MenuButton)>()
                .iter(world)
                .find_map(|(id, action)| {
                    matches!(action, MenuButton::Language(value) if *value == language)
                        .then_some(id)
                })
                .unwrap();
            world.trigger(Activate { entity });
            app.update();
            let menu = app.world().resource::<SettingsMenu>();
            assert_eq!(menu.search_language(), language);
            assert_eq!(menu.key.as_str(), "test-key");
            assert_eq!(menu.key_revision(), 0);
            assert_eq!(
                LanguagePreference::load(Some(directory.clone()), Some(locale)).current,
                language
            );
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_language_save_keeps_the_previous_choice() {
        let mut menu = SettingsMenu {
            language: LanguagePreference::load(None, Some("ru")),
            ..default()
        };
        menu.select_language(SearchLanguage::English);
        assert_eq!(menu.search_language(), SearchLanguage::Russian);
        assert!(menu.error.is_some());
    }

    #[test]
    fn escape_discards_the_masked_entry_and_keeps_board_input_blocked_until_next_frame() {
        let (mut app, window) = menu_app();
        {
            let mut menu = app.world_mut().resource_mut::<SettingsMenu>();
            menu.open = true;
            menu.status = Status::Missing;
            menu.insert("test-key", false);
        }
        app.update();
        let mut entry = app.world_mut().query_filtered::<&Text, With<EntryText>>();
        assert_eq!(entry.single(app.world()).unwrap().0, "••••••••");

        app.world_mut()
            .write_message(WindowEvent::KeyboardInput(KeyboardInput {
                key_code: KeyCode::Escape,
                logical_key: Key::Escape,
                state: ButtonState::Pressed,
                text: None,
                repeat: false,
                window,
            }));
        app.update();
        let menu = app.world().resource::<SettingsMenu>();
        assert!(!menu.open);
        assert!(menu.key.is_empty());
        assert!(menu.blocks_board_input());

        app.update();
        assert!(!app.world().resource::<SettingsMenu>().blocks_board_input());
    }
}
