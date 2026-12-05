use bevy::{ecs::system::EntityCommands, prelude::*, transform::TransformSystems};

pub(super) struct RectangleOutlinePlugin;

#[derive(SystemSet, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct LayoutRectangleOutlines;

impl Plugin for RectangleOutlinePlugin {
    fn build(&self, app: &mut App) {
        app.add_systems(
            PostUpdate,
            layout_outlines
                .in_set(LayoutRectangleOutlines)
                .before(TransformSystems::Propagate),
        );
    }
}

#[derive(Component, Default, PartialEq)]
pub(super) struct RectangleOutline {
    pub size: Vec2,
    pub thickness: f32,
}

impl RectangleOutline {
    pub(super) fn spawn<'a>(
        commands: &'a mut Commands,
        unit_rectangle: Handle<Mesh>,
        material: Handle<ColorMaterial>,
    ) -> EntityCommands<'a> {
        let mut outline = commands.spawn((
            Self::default(),
            Transform::default(),
            Visibility::Hidden,
            Pickable::IGNORE,
        ));
        outline.with_children(|children| {
            for normal in [Vec2::X, Vec2::NEG_X, Vec2::Y, Vec2::NEG_Y] {
                children.spawn((
                    OutlineEdge(normal),
                    Mesh2d(unit_rectangle.clone()),
                    MeshMaterial2d(material.clone()),
                    Visibility::Inherited,
                    Pickable::IGNORE,
                ));
            }
        });
        outline
    }
}

#[derive(Component)]
struct OutlineEdge(Vec2);

fn layout_outlines(
    outlines: Query<(&RectangleOutline, &Children), Changed<RectangleOutline>>,
    mut edges: Query<(&OutlineEdge, &mut Transform, &mut Visibility)>,
) {
    for (outline, children) in &outlines {
        let outer = outline.size + Vec2::splat(outline.thickness);
        let inner = (outline.size - Vec2::splat(outline.thickness)).max(Vec2::ZERO);
        let edge_thickness = (outer - inner) * 0.5;
        for &child in children {
            let Ok((edge, mut transform, mut visibility)) = edges.get_mut(child) else {
                continue;
            };
            // Horizontal edges include the corners; vertical edges fit between them.
            let size = if edge.0.x == 0.0 {
                Vec2::new(outer.x, edge_thickness.y)
            } else {
                Vec2::new(edge_thickness.x, inner.y)
            };
            if size.min_element() <= 0.0 {
                visibility.set_if_neq(Visibility::Hidden);
                continue;
            }
            let center = edge.0 * (outer + inner) * 0.25;
            transform.set_if_neq(
                Transform::from_translation(center.extend(0.0)).with_scale(size.extend(1.0)),
            );
            visibility.set_if_neq(Visibility::Inherited);
        }
    }
}
