//! Size, color, and geometry operations.

use image::{ImageBuffer, Rgba, imageops};
use palette::{FromColor, Hsv, Srgb};

use crate::{Canvas, Color, ImageError, Mask, Point, Rect, Result};

/// The filter used to resize a canvas.
#[derive(Clone, Copy, Debug)]
pub enum ResizeFilter {
    /// Nearest pixel; keeps the exact source bytes.
    Nearest,
    /// Triangle (linear) filter.
    Triangle,
    /// Catmull–Rom cubic filter.
    CatmullRom,
    /// Gaussian sampling filter.
    Gaussian,
    /// Lanczos filter with a radius of three.
    Lanczos3,
}

/// How target resize dimensions are interpreted.
#[derive(Clone, Copy, Debug)]
pub enum ResizeMode {
    /// Resize to exactly the requested width and height.
    Stretch,
    /// Preserve aspect ratio, rounding to the nearest nonzero pixel within the box.
    Fit,
}

type FloatImage = ImageBuffer<Rgba<f32>, Vec<f32>>;

pub(crate) fn premultiply(canvas: &Canvas) -> FloatImage {
    ImageBuffer::from_fn(canvas.width(), canvas.height(), |x, y| {
        Rgba(Color(canvas.image.get_pixel(x, y).0).premul())
    })
}

pub(crate) fn unpremultiply(img: &FloatImage, limits: crate::ImageLimits) -> Canvas {
    Canvas {
        image: ImageBuffer::from_fn(img.width(), img.height(), |x, y| {
            Rgba(Color::straight(img.get_pixel(x, y).0).0)
        }),
        limits,
    }
}

/// Resize to an exact size or fit into a box. Non-nearest filters resample
/// premultiplied sRGB and alpha; zero dimensions or excess buffers return an error.
pub fn resize(
    canvas: &Canvas,
    width: u32,
    height: u32,
    mode: ResizeMode,
    filter: ResizeFilter,
) -> Result<Canvas> {
    let limits = canvas.limits();
    if width == 0 || height == 0 {
        return Err(ImageError::Invalid("resize dimensions must be positive"));
    }
    if width.max(height) > limits.max_dimension {
        return Err(ImageError::Limit("resize dimensions"));
    }
    let (w, h) = match mode {
        ResizeMode::Stretch => (width, height),
        ResizeMode::Fit => {
            let gain = (f64::from(width) / f64::from(canvas.width()))
                .min(f64::from(height) / f64::from(canvas.height()));
            (
                (f64::from(canvas.width()) * gain).round().max(1.) as u32,
                (f64::from(canvas.height()) * gain).round().max(1.) as u32,
            )
        }
    };
    let dst = limits.area(w, h, 4)?;
    if (w, h) == canvas.image.dimensions() {
        return Ok(canvas.clone());
    }
    let kind = match filter {
        ResizeFilter::Nearest => {
            // Sample the center of each destination pixel. Integer math keeps
            // boundary ties exact and needs no intermediate resampling buffer.
            let at = |i, src, dst| {
                ((u64::from(i) * u64::from(src) + u64::from(src) / 2) / u64::from(dst)) as u32
            };
            let (sw, sh) = canvas.image.dimensions();
            let image = ImageBuffer::from_fn(w, h, |x, y| {
                *canvas.image.get_pixel(at(x, sw, w), at(y, sh, h))
            });
            return Ok(Canvas { image, limits });
        }
        ResizeFilter::Triangle => imageops::FilterType::Triangle,
        ResizeFilter::CatmullRom => imageops::FilterType::CatmullRom,
        ResizeFilter::Gaussian => imageops::FilterType::Gaussian,
        ResizeFilter::Lanczos3 => imageops::FilterType::Lanczos3,
    };
    let src = limits.area(canvas.width(), canvas.height(), 4)?;
    let mid = (canvas.width() as usize)
        .checked_mul(h as usize)
        .ok_or(ImageError::Limit("resize intermediate"))?;
    let working = src
        .checked_add(dst)
        .and_then(|n| n.checked_add(mid))
        .ok_or(ImageError::Limit("resize intermediate"))?;
    limits.bytes(working, 16)?;
    Ok(unpremultiply(
        &imageops::resize(&premultiply(canvas), w, h, kind),
        limits,
    ))
}

/// Copy a fully contained, nonempty rectangle into a new canvas.
pub fn crop(canvas: &Canvas, rect: Rect) -> Result<Canvas> {
    rect.check(canvas.width(), canvas.height())?;
    Ok(Canvas {
        image: imageops::crop_imm(&canvas.image, rect.x, rect.y, rect.width, rect.height)
            .to_image(),
        limits: canvas.limits(),
    })
}

/// Axis direction to reverse.
#[derive(Clone, Copy, Debug)]
pub enum Flip {
    /// Reverse the order of columns.
    Horizontal,
    /// Reverse the order of rows.
    Vertical,
}

/// Return a flipped copy of the canvas, preserving exact RGBA bytes.
pub fn flip(canvas: &Canvas, direction: Flip) -> Canvas {
    let image = match direction {
        Flip::Horizontal => imageops::flip_horizontal(&canvas.image),
        Flip::Vertical => imageops::flip_vertical(&canvas.image),
    };
    Canvas {
        image,
        limits: canvas.limits(),
    }
}

/// Rotate by a signed number of clockwise quarter turns, preserving exact pixels.
pub fn rotate_quarter(canvas: &Canvas, turns: i32) -> Canvas {
    let image = match turns.rem_euclid(4) {
        1 => imageops::rotate90(&canvas.image),
        2 => imageops::rotate180(&canvas.image),
        3 => imageops::rotate270(&canvas.image),
        _ => canvas.image.clone(),
    };
    Canvas {
        image,
        limits: canvas.limits(),
    }
}

/// A per-pixel color adjustment in sRGB. Each variant preserves alpha.
#[derive(Clone, Copy, Debug)]
pub enum Adjustment {
    /// Add a signed 8-bit channel offset, with saturation.
    Brightness(i16),
    /// Multiply distance from sRGB midpoint 0.5 by a nonnegative factor.
    Contrast(f32),
    /// Shift HSV hue by the specified degrees.
    Hue(f32),
    /// Multiply HSV saturation by a nonnegative factor and clamp to 1.
    Saturation(f32),
    /// Use Rec. 709 weights on encoded sRGB values.
    Grayscale,
}

/// Adjust colors in place, interpolating with the original using optional mask
/// coverage. Rejects mismatched mask sizes or nonfinite/invalid adjustments.
pub fn adjust(canvas: &mut Canvas, adjustment: Adjustment, mask: Option<&Mask>) -> Result<()> {
    match adjustment {
        Adjustment::Contrast(v) | Adjustment::Saturation(v) if !v.is_finite() || v < 0. => {
            return Err(ImageError::Invalid(
                "adjustment factor must be finite and nonnegative",
            ));
        }
        Adjustment::Hue(v) if !v.is_finite() => {
            return Err(ImageError::Invalid("hue must be finite"));
        }
        _ => (),
    }
    if let Some(mask) = mask {
        mask.check(canvas.width(), canvas.height())?;
    }
    canvas.map_pixels(|x, y, Color([r, g, b, a])| {
        let orig = [r, g, b];
        let unit = orig.map(|c| f32::from(c) / 255.);
        let changed = match adjustment {
            Adjustment::Brightness(v) => unit.map(|c| c + f32::from(v) / 255.),
            Adjustment::Contrast(v) => unit.map(|c| (c - 0.5) * v + 0.5),
            Adjustment::Grayscale => [luma(unit); 3],
            Adjustment::Hue(_) | Adjustment::Saturation(_) => {
                let [r, g, b] = unit;
                let mut hsv = Hsv::from_color(Srgb::new(r, g, b));
                match adjustment {
                    Adjustment::Hue(v) => hsv.hue += v.rem_euclid(360.),
                    Adjustment::Saturation(v) => hsv.saturation = (hsv.saturation * v).min(1.),
                    _ => unreachable!(),
                }
                let rgb = Srgb::from_color(hsv);
                [rgb.red, rgb.green, rgb.blue]
            }
        };
        let t = mask.map_or(1., |m| m.fraction(x, y));
        let [r, g, b] = std::array::from_fn(|i| {
            (255. * (unit[i] * (1. - t) + changed[i].clamp(0., 1.) * t)).round() as u8
        });
        Color([r, g, b, a])
    });
    Ok(())
}

pub(crate) fn luma(rgb: [f32; 3]) -> f32 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

/// Row-major transform in continuous, pixel-center coordinates.
#[derive(Clone, Copy, Debug)]
pub enum Matrix {
    /// Two rows `[a,b,c, d,e,f]`; the last row is `[0,0,1]`.
    Affine([f64; 6]),
    /// Three rows in homogeneous coordinates.
    Projective([f64; 9]),
}

/// Sampling between pixel centers during a geometry transform.
#[derive(Clone, Copy, Debug)]
pub enum Interpolation {
    /// Round to the nearest pixel center, preserving RGBA bytes.
    Nearest,
    /// Interpolate the four nearest pixels in premultiplied sRGB.
    Bilinear,
    /// Interpolate in premultiplied sRGB with a Catmull–Rom kernel.
    Bicubic,
}

/// Geometry and pixel sampling settings for a transform.
#[derive(Clone, Copy, Debug)]
pub struct TransformOptions {
    /// Output width and height, in pixels.
    pub size: (u32, u32),
    /// How to sample mapped positions between input pixels.
    pub interpolation: Interpolation,
    /// Color used for individual samples outside the source or at infinity.
    pub fill: Color,
}

/// Map source coordinates to destination with `matrix`, using inverse sampling
/// at destination pixel centers. Reject singular or nonfinite matrices.
pub fn transform(canvas: &Canvas, matrix: Matrix, options: TransformOptions) -> Result<Canvas> {
    let m = match matrix {
        Matrix::Affine([a, b, c, d, e, f]) => [a, b, c, d, e, f, 0., 0., 1.],
        Matrix::Projective(m) => m,
    };
    if !m.iter().all(|a| a.is_finite()) {
        return Err(ImageError::Invalid("matrix must be finite"));
    }
    let scale = m.iter().map(|v| v.abs()).fold(0., f64::max);
    let inv = (scale > 0.)
        .then(|| nalgebra::Matrix3::from_row_slice(&m.map(|v| v / scale)))
        .and_then(|m| m.try_inverse())
        .filter(|m| m.iter().all(|v| v.is_finite()))
        .ok_or(ImageError::Invalid("matrix must be invertible"))?;
    let mut out = Canvas::with_limits(
        options.size.0,
        options.size.1,
        options.fill,
        canvas.limits(),
    )?;
    out.map_pixels(|x, y, _| {
        let p = inv * nalgebra::Vector3::new(f64::from(x) + 0.5, f64::from(y) + 0.5, 1.);
        sample(canvas, p.x / p.z - 0.5, p.y / p.z - 0.5, options)
    });
    Ok(out)
}

fn sample(canvas: &Canvas, x: f64, y: f64, options: TransformOptions) -> Color {
    let fill = options.fill;
    if !x.is_finite()
        || !y.is_finite()
        || x < -3.
        || y < -3.
        || x > f64::from(canvas.width()) + 2.
        || y > f64::from(canvas.height()) + 2.
    {
        return fill;
    }
    let get = |x: i64, y: i64| match (u32::try_from(x), u32::try_from(y)) {
        (Ok(x), Ok(y)) => canvas
            .image
            .get_pixel_checked(x, y)
            .map_or(fill, |p| Color(p.0)),
        _ => fill,
    };
    let (ix, iy) = (x.floor() as i64, y.floor() as i64);
    let (fx, fy) = ((x - x.floor()) as f32, (y - y.floor()) as f32);
    let lerp =
        |a: [f32; 4], b: [f32; 4], t: f32| std::array::from_fn(|i| a[i] * (1. - t) + b[i] * t);
    match options.interpolation {
        Interpolation::Nearest => get(ix + i64::from(fx >= 0.5), iy + i64::from(fy >= 0.5)),
        Interpolation::Bilinear => Color::straight(lerp(
            lerp(get(ix, iy).premul(), get(ix + 1, iy).premul(), fx),
            lerp(get(ix, iy + 1).premul(), get(ix + 1, iy + 1).premul(), fx),
            fy,
        )),
        Interpolation::Bicubic => {
            let kernel = |d: f32| {
                let d = d.abs();
                if d <= 1. {
                    ((1.5 * d - 2.5) * d) * d + 1.
                } else {
                    ((-0.5 * d + 2.5) * d - 4.) * d + 2.
                }
            };
            let mut rgba = [0.; 4];
            for j in -1..=2 {
                for i in -1..=2 {
                    let w = kernel(i as f32 - fx) * kernel(j as f32 - fy);
                    let pixel = get(ix + i, iy + j).premul();
                    for c in 0..4 {
                        rgba[c] += w * pixel[c];
                    }
                }
            }
            Color::straight(rgba)
        }
    }
}

/// Rotate clockwise by `radians` around a source-coordinate pivot, keeping that
/// pivot at the same destination coordinate. The caller chooses output size.
pub fn rotate(
    canvas: &Canvas,
    radians: f64,
    pivot: Point,
    options: TransformOptions,
) -> Result<Canvas> {
    let (s, c) = radians.sin_cos();
    let (x, y) = (f64::from(pivot.x), f64::from(pivot.y));
    transform(
        canvas,
        Matrix::Affine([c, -s, x - c * x + s * y, s, c, y - s * x - c * y]),
        options,
    )
}
