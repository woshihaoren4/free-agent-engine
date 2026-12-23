//! Image segmentation, measurement, and feature detection.

mod features;
pub use features::{
    Circle, CircleOptions, Contour, ContourKind, Corner, HarrisOptions, Line, LineOptions,
    MatchMethod, TemplateMatch, contours, harris, hough_circles, hough_lines, match_template,
};

use image::{GrayImage, ImageBuffer, Luma};
use imageproc::{contrast, distance_transform, integral_image, morphology, region_labelling};

use crate::{
    ImageError, Mask, Rect, Result,
    filter::{Field, field},
};

fn result_limit(max_results: usize) -> Result<()> {
    if (1..=65_536).contains(&max_results) {
        Ok(())
    } else {
        Err(ImageError::Invalid("result limit must be in 1–65536"))
    }
}

/// Compute an Otsu threshold and a binary mask of values strictly above it.
/// All intensities are grayscale `0..=255`; foreground is 255.
pub fn otsu(gray: &Mask) -> Result<(u8, Mask)> {
    // imageproc's histogram uses u32 counters.
    let pixels = gray.limits.area(gray.width(), gray.height(), 1)?;
    if u32::try_from(pixels).is_err() {
        return Err(ImageError::Limit("Otsu pixel count"));
    }
    let level = contrast::otsu_level(&gray.image);
    Ok((
        level,
        Mask {
            image: contrast::threshold(&gray.image, level, contrast::ThresholdType::Binary),
            limits: gray.limits,
        },
    ))
}

/// Adaptive threshold by the floored local mean in a square radius, in pixels.
/// At the edges use only in-bounds pixels; samples at or above the mean are 255.
pub fn adaptive_mean(gray: &Mask, radius: u32) -> Result<Mask> {
    if !(1..=4096).contains(&radius) {
        return Err(ImageError::Invalid(
            "adaptive mean radius must be in 1–4096",
        ));
    }
    let integral = integral(gray)?;
    gray.limits.area(gray.width(), gray.height(), 10)?;
    let image = GrayImage::from_fn(gray.width(), gray.height(), |x, y| {
        let l = x.saturating_sub(radius);
        let t = y.saturating_sub(radius);
        let r = x.saturating_add(radius).min(gray.width() - 1);
        let b = y.saturating_add(radius).min(gray.height() - 1);
        let sum = integral_image::sum_image_pixels(&integral.image, l, t, r, b)[0];
        let count = u64::from(r - l + 1) * u64::from(b - t + 1);
        Luma([
            if u64::from(gray.image.get_pixel(x, y).0[0]) >= sum / count {
                255
            } else {
                0
            },
        ])
    });
    Ok(Mask {
        image,
        limits: gray.limits,
    })
}

/// An integral image of unsigned 8-bit grayscale values.
pub struct IntegralImage {
    image: ImageBuffer<Luma<u64>, Vec<u64>>,
}

impl IntegralImage {
    /// Sum the grayscale values in a fully contained, nonempty source rectangle.
    pub fn sum(&self, rect: Rect) -> Result<u64> {
        rect.check(self.image.width() - 1, self.image.height() - 1)?;
        Ok(integral_image::sum_image_pixels(
            &self.image,
            rect.x,
            rect.y,
            rect.x + rect.width - 1,
            rect.y + rect.height - 1,
        )[0])
    }
}

/// Compute a 64-bit summed-area table for grayscale input.
pub fn integral(gray: &Mask) -> Result<IntegralImage> {
    let size = gray
        .width()
        .checked_add(1)
        .zip(gray.height().checked_add(1))
        .and_then(|(w, h)| (w as usize).checked_mul(h as usize))
        .ok_or(ImageError::Limit("integral dimensions"))?;
    gray.limits.bytes(size, 8)?;
    Ok(IntegralImage {
        image: integral_image::integral_image::<_, u64>(&gray.image),
    })
}

/// Neighbors considered connected in a binary image.
#[derive(Clone, Copy, Debug)]
pub enum Connectivity {
    /// Orthogonal neighbors only.
    Four,
    /// Orthogonal and diagonal neighbors.
    Eight,
}

/// Measurements of one foreground component.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Component {
    /// Positive label assigned in first-pixel order.
    pub label: u32,
    /// Number of pixels in the component.
    pub area: u64,
    /// Inclusive top left with exclusive right and bottom edges.
    pub bounds: Rect,
}

/// Label image and measurements of all foreground components.
#[derive(Clone, Debug)]
pub struct Components {
    /// Positive foreground labels; background is zero.
    pub labels: Field<u32>,
    /// Measurements sorted by label.
    pub components: Vec<Component>,
}

/// Label connected runs of nonzero pixels as foreground, ignoring differences
/// in coverage. Returns an error instead of truncating if `max_results` is exceeded.
pub fn connected_components(
    mask: &Mask,
    connectivity: Connectivity,
    max_results: usize,
) -> Result<Components> {
    result_limit(max_results)?;
    let (w, h) = (mask.width(), mask.height());
    let pixels = mask.limits.area(w, h, 24)?;
    if pixels >= u32::MAX as usize {
        return Err(ImageError::Limit("component label count"));
    }
    mask.limits
        .bytes(max_results.min(pixels), std::mem::size_of::<Component>())?;
    let binary = GrayImage::from_fn(w, h, |x, y| {
        Luma([u8::from(mask.image.get_pixel(x, y).0[0] != 0)])
    });
    let conn = match connectivity {
        Connectivity::Four => region_labelling::Connectivity::Four,
        Connectivity::Eight => region_labelling::Connectivity::Eight,
    };
    let labels = region_labelling::connected_components(&binary, conn, Luma([0]));
    let mut components: Vec<Component> = Vec::new();
    for (x, y, &Luma([label])) in labels.enumerate_pixels() {
        if label == 0 {
            continue;
        }
        let i = label as usize - 1;
        if components.len() == i {
            if i == max_results {
                return Err(ImageError::Limit("connected components"));
            }
            components.push(Component {
                label,
                area: 1,
                bounds: Rect::new(x, y, 1, 1),
            });
        } else {
            let comp = &mut components[i];
            let r = comp.bounds;
            let (left, top) = (r.x.min(x), r.y.min(y));
            comp.area += 1;
            comp.bounds = Rect::new(
                left,
                top,
                (r.x + r.width).max(x + 1) - left,
                (r.y + r.height).max(y + 1) - top,
            );
        }
    }
    Ok(Components {
        labels: field(labels),
        components,
    })
}

/// Morphological operation on an 8-bit grayscale image or mask.
#[derive(Clone, Copy, Debug)]
pub enum Morphology {
    /// Local maximum.
    Dilate,
    /// Local minimum.
    Erode,
    /// Erode followed by dilate.
    Open,
    /// Dilate followed by erode.
    Close,
}

/// A set of neighbor offsets for morphology. Nonzero element pixels
/// are active; the anchor is an index in the element's own rectangle.
#[derive(Clone)]
pub struct StructureElement {
    offsets: morphology::Mask,
    reflected: Option<morphology::Mask>,
    count: usize,
}

impl StructureElement {
    /// Construct a square of side `2*radius+1`, with radius up to 63.
    pub fn square(radius: u8) -> Result<Self> {
        if radius > 63 {
            return Err(ImageError::Limit("structure element radius"));
        }
        Ok(Self {
            offsets: morphology::Mask::square(radius),
            reflected: None,
            count: (2 * radius as usize + 1).pow(2),
        })
    }

    /// Use any nonempty pattern up to 127×127, with an in-bounds anchor.
    pub fn from_mask(mask: &Mask, anchor: (u8, u8)) -> Result<Self> {
        if mask.width().max(mask.height()) > 127 {
            return Err(ImageError::Limit("structure element dimensions"));
        }
        mask.get(u32::from(anchor.0), u32::from(anchor.1))?;
        let count = mask.as_bytes().iter().filter(|&&p| p != 0).count();
        if count == 0 {
            return Err(ImageError::Invalid("structure element is empty"));
        }
        mask.limits.bytes(count, 16)?;
        let rotated = image::imageops::rotate180(&mask.image);
        let reflected_anchor = (
            (mask.width() - 1) as u8 - anchor.0,
            (mask.height() - 1) as u8 - anchor.1,
        );
        Ok(Self {
            offsets: morphology::Mask::from_image(&mask.image, anchor.0, anchor.1),
            reflected: Some(morphology::Mask::from_image(
                &rotated,
                reflected_anchor.0,
                reflected_anchor.1,
            )),
            count,
        })
    }
}

/// Apply grayscale morphology with the given element. Samples outside the image
/// are ignored (equivalent to zero for dilation or 255 for erosion). At a
/// pixel `p`, erosion samples `p + offset` and dilation samples `p - offset`.
pub fn morphology(gray: &Mask, op: Morphology, element: &StructureElement) -> Result<Mask> {
    let pixels = gray.limits.area(gray.width(), gray.height(), 4)?;
    let passes = if matches!(op, Morphology::Open | Morphology::Close) {
        2
    } else {
        1
    };
    if (pixels as u64).saturating_mul(element.count as u64 * passes) > 250_000_000 {
        return Err(ImageError::Limit("morphology work"));
    }
    let dilate = |image: &GrayImage| {
        morphology::grayscale_dilate(
            image,
            element.reflected.as_ref().unwrap_or(&element.offsets),
        )
    };
    let erode = |image: &GrayImage| morphology::grayscale_erode(image, &element.offsets);
    let image = match op {
        Morphology::Dilate => dilate(&gray.image),
        Morphology::Erode => erode(&gray.image),
        Morphology::Open => dilate(&erode(&gray.image)),
        Morphology::Close => erode(&dilate(&gray.image)),
    };
    Ok(Mask {
        image,
        limits: gray.limits,
    })
}

/// Return Euclidean distance, in pixels, from each index to the nearest
/// nonzero mask pixel. If there are none, all distances are positive infinity.
pub fn euclidean_distance(mask: &Mask) -> Result<Field<f64>> {
    let (width, height) = (mask.width(), mask.height());
    let pixels = mask.limits.area(width, height, 48)?;
    if mask.as_bytes().iter().all(|&p| p == 0) {
        return Ok(Field {
            width,
            height,
            values: vec![f64::INFINITY; pixels],
        });
    }
    let mut result = field(distance_transform::euclidean_squared_distance_transform(
        &mask.image,
    ));
    for d in &mut result.values {
        *d = d.sqrt();
    }
    Ok(result)
}
