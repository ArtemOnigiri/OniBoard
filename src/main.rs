use bevy::{prelude::*, winit::WinitSettings};

fn main() -> AppExit {
    App::new()
        .add_plugins(DefaultPlugins.set(WindowPlugin {
            primary_window: Some(Window {
                title: "Board".into(),
                resolution: (1280, 800).into(),
                ..default()
            }),
            ..default()
        }))
        .insert_resource(ClearColor(Color::srgb(0.96, 0.96, 0.94)))
        .insert_resource(WinitSettings::desktop_app())
        .add_systems(Startup, setup_canvas)
        .run()
}

fn setup_canvas(mut commands: Commands) {
    commands.spawn(Camera2d);
}
