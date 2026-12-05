use std::sync::LazyLock;

use bevy::{
    color::ColorToPacked,
    prelude::*,
    render::render_resource::{Extent3d, TextureDimension, TextureFormat},
};

const BYTES_PER_PIXEL: usize = 4;
static LINEAR_CHANNELS: LazyLock<[f32; 256]> =
    LazyLock::new(|| std::array::from_fn(|channel| channel as f32 / 255.0));
static SRGB_CHANNELS: LazyLock<[f32; 256]> = LazyLock::new(|| {
    std::array::from_fn(|channel| LinearRgba::from(Srgba::gray(channel as f32 / 255.0)).red)
});

pub(super) fn generate(image: &mut Image) {
    let descriptor = &mut image.texture_descriptor;
    if descriptor.dimension != TextureDimension::D2
        || descriptor.size.depth_or_array_layers != 1
        || descriptor.mip_level_count != 1
    {
        return;
    }
    let srgb = match descriptor.format {
        TextureFormat::Rgba8UnormSrgb => true,
        TextureFormat::Rgba8Unorm => false,
        _ => return,
    };
    let base = descriptor.size;
    let mip_count = base.max_mips(TextureDimension::D2);
    let Some(pixels) = image
        .data
        .as_mut()
        .filter(|pixels| pixels.len() == byte_len(base))
    else {
        return;
    };
    if base.width == 0 || base.height == 0 || mip_count < 2 {
        return;
    }

    let extents = (1..mip_count).map(|level| base.mip_level_size(level, TextureDimension::D2));
    let additional_bytes: usize = extents.clone().map(byte_len).sum();
    // wgpu expects tightly packed levels in order for a single-layer texture.
    pixels.resize(pixels.len() + additional_bytes, 0);
    let mut source_size = base;
    let mut source_start = 0;
    for mip_size in extents {
        let source_end = source_start + byte_len(source_size);
        let (previous, remaining) = pixels.split_at_mut(source_end);
        downsample(
            &previous[source_start..],
            source_size,
            &mut remaining[..byte_len(mip_size)],
            mip_size,
            srgb,
        );
        source_start = source_end;
        source_size = mip_size;
    }
    descriptor.mip_level_count = mip_count;
}

fn byte_len(size: Extent3d) -> usize {
    size.width as usize * size.height as usize * BYTES_PER_PIXEL
}

fn downsample(source: &[u8], size: Extent3d, target: &mut [u8], mip: Extent3d, srgb: bool) {
    let (source, _) = source.as_chunks::<BYTES_PER_PIXEL>();
    let (width, height) = (size.width as usize, size.height as usize);
    let (mip_width, mip_height) = (mip.width as usize, mip.height as usize);
    let channels = if srgb {
        &*SRGB_CHANNELS
    } else {
        &*LINEAR_CHANNELS
    };
    let area = (width * height) as f32;
    let column_coverages: Vec<_> = (0..mip_width)
        .map(|x| coverage(x, width, mip_width))
        .collect();
    for (y, row) in target
        .chunks_exact_mut(mip_width * BYTES_PER_PIXEL)
        .enumerate()
    {
        let rows = coverage(y, height, mip_height);
        let (pixels, _) = row.as_chunks_mut::<BYTES_PER_PIXEL>();
        for (pixel, columns) in pixels.iter_mut().zip(&column_coverages) {
            let mut rgb = Vec3::ZERO;
            let mut alpha = 0.0;
            // Average in linear light with alpha weighting, then store straight alpha.
            for (source_y, y_weight) in rows.clone() {
                for (source_x, x_weight) in columns.clone() {
                    let [r, g, b, a] = source[source_y * width + source_x];
                    let weight = f32::from(a) * (x_weight * y_weight);
                    rgb += Vec3::new(
                        channels[r as usize],
                        channels[g as usize],
                        channels[b as usize],
                    ) * weight;
                    alpha += weight;
                }
            }
            let rgb = if alpha > 0.0 { rgb / alpha } else { Vec3::ZERO };
            let color = LinearRgba::new(rgb.x, rgb.y, rgb.z, alpha / (area * 255.0));
            *pixel = if srgb {
                Srgba::from(color).to_u8_array()
            } else {
                color.to_u8_array()
            };
        }
    }
}

fn coverage(
    index: usize,
    source: usize,
    target: usize,
) -> impl Iterator<Item = (usize, f32)> + Clone {
    // Measure overlap in units of 1/target so odd dimensions keep their edge texels.
    let start = index * source;
    let end = start + source;
    (start / target..end.div_ceil(target)).map(move |sample| {
        let sample_start = sample * target;
        let overlap = end.min(sample_start + target) - start.max(sample_start);
        (sample, overlap as f32)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_every_level_for_an_odd_rectangular_image() {
        let pixel = [40, 80, 120, 128];
        let mut image =
            super::super::image_from_rgba(image::RgbaImage::from_pixel(5, 3, image::Rgba(pixel)));

        generate(&mut image);

        assert_eq!(image.size(), UVec2::new(5, 3));
        assert_eq!(image.texture_descriptor.mip_level_count, 3);
        // 5×3, 2×1 and 1×1, with no padding between levels.
        assert_eq!(image.data.unwrap(), pixel.repeat(15 + 2 + 1));
    }

    #[test]
    fn averages_odd_edge_texels_in_linear_light_with_alpha() {
        let base = [[0, 0, 0, 255], [255, 0, 0, 0], [255, 255, 255, 255]];
        let mut image =
            super::super::image_from_rgba(image::RgbaImage::from_raw(3, 1, base.concat()).unwrap());

        generate(&mut image);

        assert_eq!(image.texture_descriptor.mip_level_count, 2);
        assert_eq!(
            image.data.unwrap(),
            [base.concat(), vec![188, 188, 188, 170]].concat()
        );
    }
}
