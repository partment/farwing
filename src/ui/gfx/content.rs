//! Retain the last submitted UI image description, independently of UI ticks.
use super::RendererOutput;
use egui::epaint::{ClippedShape, Shape};

pub(crate) fn merge(pending: &mut RendererOutput, next: RendererOutput) {
    // A hidden/busy window can receive repeated full image replacements. Keep
    // only the latest full image and its following patches, instead of retaining
    // every superseded bitmap until the window is visible again. Font atlas
    // patches and texture releases still preserve the renderer's normal order.
    pending.textures_delta.append(next.textures_delta);
    pending.shapes = next.shapes;
    pending.pixels_per_point = next.pixels_per_point;
}

pub(crate) struct Content {
    shapes: Vec<ClippedShape>,
    scale: f32,
    zoom: f32,
    transparent: bool,
}
fn external(shape: &Shape) -> bool {
    match shape {
        Shape::Callback(_) => true,
        Shape::Vec(shapes) => shapes.iter().any(external),
        _ => matches!(shape.texture_id(), egui::TextureId::User(_)),
    }
}
impl Content {
    pub fn new(output: &RendererOutput, zoom: f32, transparent: bool) -> Self {
        Self {
            shapes: output.shapes.clone(),
            scale: output.pixels_per_point,
            zoom,
            transparent,
        }
    }
    pub fn matches(&self, output: &RendererOutput, zoom: f32, transparent: bool) -> bool {
        output.textures_delta.is_empty()
            && self.scale == output.pixels_per_point
            && self.zoom == zoom
            && self.transparent == transparent
            && !output.shapes.iter().any(|s| external(&s.shape))
            && self.shapes == output.shapes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_shapes_only_reuse_unchanged_internal_textures() {
        let (mut output, _, _) = super::super::split_output(egui::FullOutput::default());
        output.pixels_per_point = 1.0;
        let cached = Content::new(&output, 1.0, false);
        assert!(cached.matches(&output, 1.0, false));
        assert!(!cached.matches(&output, 2.0, false));
        assert!(!cached.matches(&output, 1.0, true));
        output.pixels_per_point = 2.0;
        assert!(!cached.matches(&output, 1.0, false));
        output.pixels_per_point = 1.0;
        output
            .textures_delta
            .free
            .insert(egui::TextureId::Managed(3));
        assert!(!cached.matches(&output, 1.0, false));
        output.textures_delta.free.clear();
        let mesh = egui::Mesh::with_texture(egui::TextureId::User(1));
        output.shapes.push(ClippedShape {
            clip_rect: egui::Rect::EVERYTHING,
            shape: Shape::Vec(vec![Shape::mesh(mesh)]),
        });
        let external = Content::new(&output, 1.0, false);
        assert!(!external.matches(&output, 1.0, false));
    }
}
