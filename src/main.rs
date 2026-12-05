mod canvas;

use bevy::{prelude::*, window::WindowTheme, winit::WinitSettings};

use canvas::CanvasPlugin;

fn main() -> AppExit {
    #[cfg(feature = "benchmark")]
    if let Some(exit) = canvas::benchmark::run_if_requested() {
        return exit;
    }

    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "Board".into(),
                resolution: (1280, 800).into(),
                window_theme: Some(WindowTheme::Dark),
                recognize_pinch_gesture: true,
                ..default()
            }),
            ..default()
        }))
        .insert_resource(WinitSettings::desktop_app())
        .add_plugins(CanvasPlugin)
        .run()
}
