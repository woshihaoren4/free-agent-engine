//! Straight-alpha compositing in sRGB channel space.

use crate::{Canvas, Color, ImageError, ImageLimits, Mask, Result};

/// Separable blend functions. `d` and `s` are destination and source sRGB
/// channels normalized to 0–1. The result is used in source-over compositing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BlendMode {
    /// `s`.
    #[default]
    Normal,
    /// `d * s`.
    Multiply,
    /// `1 - (1 - d) * (1 - s)`.
    Screen,
    /// `2*d*s` if `d <= 0.5`, otherwise `1 - 2*(1-d)*(1-s)`.
    Overlay,
    /// `min(d, s)`.
    Darken,
    /// `max(d, s)`.
    Lighten,
    /// `abs(d - s)`.
    Difference,
}

/// Placement and blending settings for a source canvas.
#[derive(Clone, Copy, Debug)]
pub struct OverlayOptions<'a> {
    /// Destination offset, in integer pixels from the top left.
    pub offset: (i32, i32),
    /// Source opacity in 0–1, multiplied by the mask and source alpha.
    pub opacity: f32,
    /// Blend mode. Defaults to normal source-over.
    pub blend: BlendMode,
    /// Optional mask in source-local coordinates, with the same dimensions as the source.
    pub mask: Option<&'a Mask>,
}

impl Default for OverlayOptions<'_> {
    fn default() -> Self {
        Self {
            offset: (0, 0),
            opacity: 1.,
            blend: BlendMode::Normal,
            mask: None,
        }
    }
}

/// A borrowed source canvas and its placement in a layer stack.
#[derive(Clone, Copy, Debug)]
pub struct Layer<'a> {
    /// Source canvas; it is not modified.
    pub canvas: &'a Canvas,
    /// Placement, opacity, blend mode and optional source-local mask.
    pub options: OverlayOptions<'a>,
}

pub(crate) fn opacity(value: f32) -> Result<()> {
    if (0. ..=1.).contains(&value) {
        Ok(())
    } else {
        Err(ImageError::Invalid("opacity must be in 0–1"))
    }
}

pub(crate) fn blend(dst: Color, src: Color, opacity: f32, mode: BlendMode) -> Color {
    blend_premul(dst, src.premul(), opacity, mode)
}

pub(crate) fn blend_premul(dst: Color, src: [f32; 4], opacity: f32, mode: BlendMode) -> Color {
    let sa = src[3] * opacity;
    if sa == 0. {
        return dst;
    }
    let da = f32::from(dst.0[3]) / 255.;
    let mut result = [0.; 4];
    for i in 0..3 {
        let s = src[i] / src[3];
        let d = f32::from(dst.0[i]) / 255.;
        let b = match mode {
            BlendMode::Normal => s,
            BlendMode::Multiply => d * s,
            BlendMode::Screen => 1. - (1. - d) * (1. - s),
            BlendMode::Overlay if d <= 0.5 => 2. * d * s,
            BlendMode::Overlay => 1. - 2. * (1. - d) * (1. - s),
            BlendMode::Darken => d.min(s),
            BlendMode::Lighten => d.max(s),
            BlendMode::Difference => (d - s).abs(),
        };
        result[i] = (1. - sa) * da * d + sa * ((1. - da) * s + da * b);
    }
    result[3] = sa + (1. - sa) * da;
    Color::straight(result)
}

fn validate(src: &Canvas, options: OverlayOptions<'_>) -> Result<()> {
    opacity(options.opacity)?;
    if let Some(mask) = options.mask {
        mask.check(src.width(), src.height())?;
    }
    Ok(())
}

/// Overlay a source in place, clipping to the destination. The output alpha is
/// `sa + da*(1-sa)`; premultiplied RGB is `(1-sa)*da*d + sa*((1-da)*s + da*B(d,s))`.
/// Invalid opacity and mask dimensions are checked before editing.
pub fn overlay(dst: &mut Canvas, src: &Canvas, options: OverlayOptions<'_>) -> Result<()> {
    validate(src, options)?;
    let (dx, dy) = (i64::from(options.offset.0), i64::from(options.offset.1));
    let (x0, y0) = ((-dx).max(0), (-dy).max(0));
    let (x1, y1) = (
        (i64::from(dst.width()) - dx).min(i64::from(src.width())),
        (i64::from(dst.height()) - dy).min(i64::from(src.height())),
    );
    for y in y0..y1 {
        for x in x0..x1 {
            let (sx, sy) = (x as u32, y as u32);
            let dest = dst.image.get_pixel_mut((x + dx) as u32, (y + dy) as u32);
            let coverage = options.mask.map_or(1., |m| m.fraction(sx, sy));
            dest.0 = blend(
                Color(dest.0),
                Color(src.image.get_pixel(sx, sy).0),
                coverage * options.opacity,
                options.blend,
            )
            .0;
        }
    }
    Ok(())
}

/// Composite borrowed layers from bottom to top onto a new transparent canvas.
/// Each layer is clipped to the output size; an empty layer list is valid.
pub fn compose_layers(
    width: u32,
    height: u32,
    layers: &[Layer<'_>],
    limits: ImageLimits,
) -> Result<Canvas> {
    for layer in layers {
        validate(layer.canvas, layer.options)?;
    }
    let mut canvas = Canvas::with_limits(width, height, Color::TRANSPARENT, limits)?;
    for layer in layers {
        overlay(&mut canvas, layer.canvas, layer.options)?;
    }
    Ok(canvas)
}
