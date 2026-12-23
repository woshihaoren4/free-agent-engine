//! Neighborhood filters and edge detection.

use image::{ImageBuffer, Luma, Pixel};
use imageproc::{edges, filter, gradients};

use crate::{Canvas, Color, ImageError, ImageLimits, Mask, Result, edit};

/// Values used beyond the image boundary in neighborhood filters.
#[derive(Clone, Copy, Debug, Default)]
pub enum BorderMode<T = u8> {
    /// Repeat the closest edge pixel.
    #[default]
    Clamp,
    /// Reflect pixels without repeating the edge pixel (a one-pixel axis clamps).
    Reflect,
    /// Wrap to the opposite side.
    Wrap,
    /// Use the specified sample.
    Constant(T),
}

/// Row-major scalar output at image pixel indices.
#[derive(Clone, Debug)]
pub struct Field<T> {
    /// Number of pixels per row.
    pub width: u32,
    /// Number of rows.
    pub height: u32,
    /// Values in row-major order.
    pub values: Vec<T>,
}

pub(crate) fn field<P: Pixel>(img: ImageBuffer<P, Vec<P::Subpixel>>) -> Field<P::Subpixel> {
    Field {
        width: img.width(),
        height: img.height(),
        values: img.into_raw(),
    }
}

fn pad_dims(
    w: u32,
    h: u32,
    bx: u32,
    by: u32,
    limits: ImageLimits,
    stride: usize,
) -> Result<(u32, u32)> {
    let (pw, ph) = (w.checked_add(2 * bx), h.checked_add(2 * by));
    let (pw, ph) = pw
        .zip(ph)
        .ok_or(ImageError::Limit("filter padding dimensions"))?;
    let size = (pw as usize)
        .checked_mul(ph as usize)
        .filter(|&n| n <= u32::MAX as usize)
        .ok_or(ImageError::Limit("filter padding"))?;
    limits.bytes(size, stride)?;
    Ok((pw, ph))
}

fn padded<P: Pixel + 'static, T: Copy>(
    img: &ImageBuffer<P, Vec<P::Subpixel>>,
    bx: u32,
    by: u32,
    size: (u32, u32),
    mode: BorderMode<T>,
    convert: impl Fn(T) -> P,
) -> ImageBuffer<P, Vec<P::Subpixel>> {
    let index = |i: i64, len: u32| {
        let len = i64::from(len);
        if (0..len).contains(&i) {
            return Some(i as u32);
        }
        match mode {
            BorderMode::Clamp => Some(i.clamp(0, len - 1) as u32),
            BorderMode::Wrap => Some(i.rem_euclid(len) as u32),
            BorderMode::Reflect if len > 1 => {
                let p = i.rem_euclid(2 * (len - 1));
                Some(p.min(2 * (len - 1) - p) as u32)
            }
            BorderMode::Reflect => Some(0),
            BorderMode::Constant(_) => None,
        }
    };
    ImageBuffer::from_fn(size.0, size.1, |x, y| {
        if let (Some(x), Some(y)) = (
            index(i64::from(x) - i64::from(bx), img.width()),
            index(i64::from(y) - i64::from(by), img.height()),
        ) {
            *img.get_pixel(x, y)
        } else if let BorderMode::Constant(v) = mode {
            convert(v)
        } else {
            unreachable!()
        }
    })
}

fn trim<P: Pixel + 'static>(
    img: &ImageBuffer<P, Vec<P::Subpixel>>,
    bx: u32,
    by: u32,
    w: u32,
    h: u32,
) -> ImageBuffer<P, Vec<P::Subpixel>> {
    ImageBuffer::from_fn(w, h, |x, y| *img.get_pixel(x + bx, y + by))
}

/// Compute a two-dimensional convolution on grayscale `0..=255` input.
/// Coefficients are row-major and flipped in both axes. Kernel dimensions
/// must be odd and in 1–63; output is signed floating point without clipping.
pub fn convolve(
    gray: &Mask,
    width: u32,
    height: u32,
    coefficients: &[f32],
    border: BorderMode,
) -> Result<Field<f32>> {
    if width == 0
        || height == 0
        || width > 63
        || height > 63
        || width % 2 == 0
        || height % 2 == 0
        || coefficients.len() != (width * height) as usize
        || coefficients.iter().map(|x| f64::from(x.abs())).sum::<f64>() > f64::from(f32::MAX) / 512.
        || coefficients.iter().any(|x| !x.is_finite())
    {
        return Err(ImageError::Invalid(
            "expected finite coefficients in a nonempty odd kernel up to 63×63",
        ));
    }
    let (bx, by) = (width / 2, height / 2);
    let size = pad_dims(gray.width(), gray.height(), bx, by, gray.limits, 10)?;
    if u64::from(size.0) * u64::from(size.1) * coefficients.len() as u64 > 250_000_000 {
        return Err(ImageError::Limit("convolution work"));
    }
    gray.limits.bytes(coefficients.len(), 4)?;
    let flipped = coefficients.iter().copied().rev().collect::<Vec<_>>();
    let input = padded(&gray.image, bx, by, size, border, |v| Luma([v]));
    let out: ImageBuffer<Luma<f32>, _> =
        filter::Kernel::new(&flipped, width, height).filter(&input, |out, acc| *out = acc);
    Ok(field(trim(&out, bx, by, gray.width(), gray.height())))
}

fn gaussian_radius(sigma: f32) -> Result<u32> {
    if !(sigma > 0. && sigma <= 32.) {
        return Err(ImageError::Invalid(
            "Gaussian sigma must be in (0, 32] pixels",
        ));
    }
    Ok(if sigma < 0.01 {
        0
    } else {
        (2. * sigma).ceil() as u32
    })
}

/// Blur premultiplied sRGB and alpha with a Gaussian. `sigma` is in `(0, 32]`
/// pixels. Returns a new canvas; an optional same-sized selection interpolates
/// between original and blurred pixels in premultiplied space.
pub fn gaussian_blur(
    canvas: &Canvas,
    sigma: f32,
    border: BorderMode<Color>,
    mask: Option<&Mask>,
) -> Result<Canvas> {
    let r = gaussian_radius(sigma)?;
    let (w, h) = (canvas.width(), canvas.height());
    if let Some(mask) = mask {
        mask.check(w, h)?;
    }
    if r == 0 {
        return Ok(canvas.clone());
    }
    let size = pad_dims(w, h, r, r, canvas.limits(), 64)?;
    let mut out = {
        let source = edit::premultiply(canvas);
        let input = padded(&source, r, r, size, border, |v| image::Rgba(v.premul()));
        let filtered = filter::gaussian_blur_f32(&input, sigma);
        trim(&filtered, r, r, w, h)
    };
    if let Some(mask) = mask {
        for (x, y, p) in out.enumerate_pixels_mut() {
            let orig = Color(canvas.image.get_pixel(x, y).0).premul();
            let t = mask.fraction(x, y);
            p.0 = std::array::from_fn(|i| orig[i] * (1. - t) + p.0[i] * t);
        }
    }
    let mut out = edit::unpremultiply(&out, canvas.limits());
    if let Some(mask) = mask {
        for (x, y, p) in out.image.enumerate_pixels_mut() {
            if mask.fraction(x, y) == 0. {
                *p = *canvas.image.get_pixel(x, y);
            }
        }
    }
    Ok(out)
}

pub(crate) fn feather(mask: &Mask, sigma: f32) -> Result<Mask> {
    let r = gaussian_radius(sigma)?;
    if r == 0 {
        return Ok(mask.clone());
    }
    let (w, h) = (mask.width(), mask.height());
    let size = pad_dims(w, h, r, r, mask.limits, 16)?;
    let source = ImageBuffer::from_fn(w, h, |x, y| {
        Luma([f32::from(mask.image.get_pixel(x, y).0[0])])
    });
    let input = padded(&source, r, r, size, BorderMode::Constant(0.), |v| Luma([v]));
    let result = filter::gaussian_blur_f32(&input, sigma);
    let image = ImageBuffer::from_fn(w, h, |x, y| {
        Luma([result.get_pixel(x + r, y + r).0[0].round() as u8])
    });
    Ok(Mask {
        image,
        limits: mask.limits,
    })
}

/// Median-filter grayscale values in a `(2*x_radius+1) × (2*y_radius+1)` window.
/// Radii are in pixels and may be zero, up to 63.
pub fn median(gray: &Mask, x_radius: u32, y_radius: u32, border: BorderMode) -> Result<Mask> {
    if x_radius > 63 || y_radius > 63 {
        return Err(ImageError::Limit("median radius (maximum 63)"));
    }
    let (w, h) = (gray.width(), gray.height());
    let size = pad_dims(w, h, x_radius, y_radius, gray.limits, 3)?;
    let input = padded(&gray.image, x_radius, y_radius, size, border, |v| Luma([v]));
    let out = filter::median_filter(&input, x_radius, y_radius);
    Ok(Mask {
        image: trim(&out, x_radius, y_radius, w, h),
        limits: gray.limits,
    })
}

/// Signed Sobel derivatives and floating-point Euclidean magnitude.
#[derive(Clone, Debug)]
pub struct Sobel {
    /// Horizontal derivative in grayscale channel units.
    pub x: Field<i16>,
    /// Vertical derivative in grayscale channel units.
    pub y: Field<i16>,
    /// `hypot(x, y)`, without rounding to 8 bits.
    pub magnitude: Field<f32>,
}

/// Find signed horizontal and vertical Sobel derivatives of grayscale samples.
pub fn sobel(gray: &Mask, border: BorderMode) -> Result<Sobel> {
    let (width, height) = (gray.width(), gray.height());
    let size = pad_dims(width, height, 1, 1, gray.limits, 14)?;
    let input = padded(&gray.image, 1, 1, size, border, |v| Luma([v]));
    let x = field(trim(
        &gradients::horizontal_sobel(&input),
        1,
        1,
        width,
        height,
    ));
    let y = field(trim(
        &gradients::vertical_sobel(&input),
        1,
        1,
        width,
        height,
    ));
    let values = x
        .values
        .iter()
        .zip(&y.values)
        .map(|(&x, &y)| f32::from(x).hypot(f32::from(y)))
        .collect();
    Ok(Sobel {
        x,
        y,
        magnitude: Field {
            width,
            height,
            values,
        },
    })
}

/// Canny edges of grayscale input, with Gaussian sigma 1.4 pixels. Thresholds
/// are Sobel magnitudes and must satisfy `0 <= low <= high` and `high > 0`.
/// A zero low threshold includes any nonzero thinned gradient.
pub fn canny(gray: &Mask, low: f32, high: f32, border: BorderMode) -> Result<Mask> {
    if !(low >= 0. && high > 0. && high >= low && high.is_finite()) {
        return Err(ImageError::Invalid(
            "Canny thresholds must satisfy 0 <= low <= high and high > 0",
        ));
    }
    let (w, h) = (gray.width(), gray.height());
    let r = 5;
    let size = pad_dims(w, h, r, r, gray.limits, 24)?;
    let input = padded(&gray.image, r, r, size, border, |v| Luma([v]));
    let out = edges::canny(&input, low.max(f32::MIN_POSITIVE).min(high), high);
    Ok(Mask {
        image: trim(&out, r, r, w, h),
        limits: gray.limits,
    })
}
