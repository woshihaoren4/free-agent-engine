use std::{cmp::Reverse, collections::BinaryHeap};

use image::{ImageBuffer, Luma};
use imageproc::{
    contours as ip_contours, filter as ip_filter, gradients, suppress, template_matching,
};

use super::{integral, result_limit};
use crate::{
    ImageError, Mask, Point, Rect, Result,
    filter::{self, BorderMode},
};

type Score = (u32, Reverse<(u32, u32, u32)>);

fn retain_best(heap: &mut BinaryHeap<Reverse<Score>>, cap: usize, score: Score) {
    if heap.len() < cap {
        heap.push(Reverse(score));
    } else if Reverse(score) < *heap.peek().unwrap() {
        *heap.peek_mut().unwrap() = Reverse(score);
    }
}

fn best(heap: BinaryHeap<Reverse<Score>>) -> impl Iterator<Item = (u32, (u32, u32, u32))> {
    heap.into_sorted_vec()
        .into_iter()
        .map(|Reverse((score, Reverse(coords)))| (score, coords))
}

/// Options for binary Hough line detection.
#[derive(Clone, Copy, Debug)]
pub struct LineOptions {
    /// Minimum number of nonzero pixels voting in a bin; must be positive.
    pub min_votes: u32,
    /// Nonmaximum suppression radius in angle and distance bins, up to 63.
    pub suppression_radius: u32,
    /// Maximum number of returned lines, from 1 to 65536.
    pub max_results: usize,
}

impl Default for LineOptions {
    fn default() -> Self {
        Self {
            min_votes: 16,
            suppression_radius: 4,
            max_results: 64,
        }
    }
}

/// One Hough line, using integer input pixel indices for coordinates.
#[derive(Clone, Copy, Debug)]
pub struct Line {
    /// Signed distance bin: `round(x cos(theta) + y sin(theta))`, in pixels.
    pub rho: i32,
    /// Angle of the normal from the positive x-axis, clockwise in degrees, 0–179.
    pub angle_degrees: u32,
    /// Number of foreground votes in the bin.
    pub votes: u32,
}

/// Detect Hough lines where nonzero pixels vote. Search all integer normal
/// angles from 0 to 179 degrees. Returns strongest votes first, with ties
/// sorted by angle and then signed distance; no foreground gives no results.
pub fn hough_lines(edges: &Mask, options: LineOptions) -> Result<Vec<Line>> {
    result_limit(options.max_results)?;
    if options.min_votes == 0 || options.suppression_radius > 63 {
        return Err(ImageError::Invalid(
            "line votes must be positive and suppression radius at most 63",
        ));
    }
    let points = edges.as_bytes().iter().filter(|&&p| p != 0).count();
    if points < options.min_votes as usize {
        return Ok(Vec::new());
    }
    if (points as u64).saturating_mul(180) > 250_000_000 {
        return Err(ImageError::Limit("Hough line votes"));
    }
    // Round to the nearest distance bin. Truncation splits perfectly
    // horizontal lines when cos(90°) is slightly below zero.
    let d = f64::from(edges.width() - 1)
        .hypot(f64::from(edges.height() - 1))
        .ceil() as u64;
    let bins = u32::try_from(2 * d + 1).map_err(|_| ImageError::Limit("Hough line diagonal"))?;
    let cells = (bins as usize)
        .checked_mul(180)
        .ok_or(ImageError::Limit("Hough line accumulator"))?;
    edges.limits.bytes(cells, 8)?;
    let d = d as i64;
    let mut accumulator: ImageBuffer<Luma<u32>, Vec<u32>> = ImageBuffer::new(bins, 180);
    let normals: [(f64, f64); 180] =
        std::array::from_fn(|angle| (angle as f64).to_radians().sin_cos());
    for (x, y, pixel) in edges.image.enumerate_pixels() {
        if pixel.0[0] == 0 {
            continue;
        }
        for (angle, &(s, c)) in normals.iter().enumerate() {
            let bin = (f64::from(x) * c + f64::from(y) * s).round() as i64 + d;
            accumulator.get_pixel_mut(bin as u32, angle as u32).0[0] += 1;
        }
    }
    let peaks = suppress::suppress_non_maximum(&accumulator, options.suppression_radius);
    let mut heap = BinaryHeap::new();
    for (bin, angle, &Luma([votes])) in peaks.enumerate_pixels() {
        if votes >= options.min_votes {
            retain_best(
                &mut heap,
                options.max_results,
                (votes, Reverse((angle, bin, 0))),
            );
        }
    }
    Ok(best(heap)
        .map(|(votes, (angle_degrees, bin, _))| Line {
            rho: (i64::from(bin) - d) as i32,
            angle_degrees,
            votes,
        })
        .collect())
}

/// Search settings for gradient-directed Hough circles.
#[derive(Clone, Copy, Debug)]
pub struct CircleOptions {
    /// Smallest integer radius to search, in pixels (inclusive, at least 1).
    pub min_radius: u32,
    /// Largest integer radius to search (inclusive, at most 512).
    pub max_radius: u32,
    /// Minimum center votes at a radius, at least 1.
    pub min_votes: u32,
    /// High Canny threshold in Sobel magnitude units; low is half of this.
    pub edge_threshold: f32,
    /// Nonmaximum suppression radius in center pixels at each tested radius, up to 63.
    pub suppression_radius: u32,
    /// Maximum number of returned center/radius pairs, from 1 to 65536.
    pub max_results: usize,
}

impl Default for CircleOptions {
    fn default() -> Self {
        Self {
            min_radius: 4,
            max_radius: 64,
            min_votes: 6,
            edge_threshold: 100.,
            suppression_radius: 4,
            max_results: 64,
        }
    }
}

/// One circle hypothesis from the Hough accumulator.
#[derive(Clone, Copy, Debug)]
pub struct Circle {
    /// Center in continuous canvas coordinates (pixel centers have half-integer offsets).
    pub center: Point,
    /// Radius in pixels.
    pub radius: u32,
    /// Number of gradient votes for this center at this radius.
    pub votes: u32,
}

/// Detect circles in grayscale input. Canny edge pixels vote in both gradient
/// directions at each requested radius. Returns strongest votes first, with
/// ties sorted by radius, row, and column. Distinct radii can share a center.
pub fn hough_circles(gray: &Mask, options: CircleOptions) -> Result<Vec<Circle>> {
    result_limit(options.max_results)?;
    let (min, max) = (options.min_radius, options.max_radius);
    if min == 0
        || max < min
        || max > 512
        || options.min_votes == 0
        || options.suppression_radius > 63
        || !(options.edge_threshold > 0. && options.edge_threshold.is_finite())
    {
        return Err(ImageError::Invalid(
            "invalid Hough circle radii, votes, threshold, or suppression radius",
        ));
    }
    let (w, h) = (gray.width(), gray.height());
    let pixels = gray.limits.area(w, h, 28)?;
    if pixels as u64 * u64::from(max - min + 1) > 100_000_000 {
        return Err(ImageError::Limit("Hough circle accumulator work"));
    }
    let edge = filter::canny(
        gray,
        options.edge_threshold / 2.,
        options.edge_threshold,
        BorderMode::Clamp,
    )?;
    if !edge.as_bytes().iter().any(|&v| v != 0) {
        return Ok(Vec::new());
    }
    let points: Vec<_> = {
        let smooth = ip_filter::gaussian_blur_f32(&gray.image, 2.);
        let gx = gradients::horizontal_sobel(&smooth);
        let gy = gradients::vertical_sobel(&smooth);
        edge.image
            .enumerate_pixels()
            .filter_map(|(x, y, p)| {
                if p.0[0] == 0 {
                    return None;
                }
                let dx = f32::from(gx.get_pixel(x, y).0[0]);
                let dy = f32::from(gy.get_pixel(x, y).0[0]);
                let norm = dx.hypot(dy);
                (norm > 0.).then(|| (x as f32, y as f32, dx / norm, dy / norm))
            })
            .collect()
    };
    let mut heap = BinaryHeap::new();
    let mut acc: ImageBuffer<Luma<u32>, Vec<u32>> = ImageBuffer::new(w, h);
    for r in min..=max {
        acc.as_mut().fill(0);
        for &(x, y, dx, dy) in &points {
            for radius in [r as f32, -(r as f32)] {
                let x = (x + radius * dx).round() as i64;
                let y = (y + radius * dy).round() as i64;
                if (0..i64::from(w)).contains(&x) && (0..i64::from(h)).contains(&y) {
                    acc.get_pixel_mut(x as u32, y as u32).0[0] += 1;
                }
            }
        }
        let peaks = suppress::suppress_non_maximum(&acc, options.suppression_radius);
        for (x, y, &Luma([score])) in peaks.enumerate_pixels() {
            if score >= options.min_votes {
                retain_best(&mut heap, options.max_results, (score, Reverse((r, y, x))));
            }
        }
    }
    Ok(best(heap)
        .map(|(votes, (radius, y, x))| Circle {
            center: Point::new(x as f32 + 0.5, y as f32 + 0.5),
            radius,
            votes,
        })
        .collect())
}

/// Grayscale template score.
#[derive(Clone, Copy, Debug)]
pub enum MatchMethod {
    /// Sum of squared intensity differences; smaller scores are better.
    SquaredDifference,
    /// Dot product divided by both vectors' Euclidean lengths; larger
    /// scores (0 to 1) are better. Zero-energy image windows are skipped.
    NormalizedCorrelation,
}

/// Score at one valid top-left placement of a template.
#[derive(Clone, Copy, Debug)]
pub struct TemplateMatch {
    /// Template's top-left column in original image indices.
    pub x: u32,
    /// Template's top-left row in original image indices.
    pub y: u32,
    /// Score in the units of the selected method.
    pub score: f32,
}

/// Score every placement fully inside the grayscale image. Return up to
/// `max_results` (1–65536) sorted best-first, breaking ties by row then column.
/// A constant template is valid for squared difference and rejected for
/// normalized correlation.
pub fn match_template(
    gray: &Mask,
    template: &Mask,
    method: MatchMethod,
    max_results: usize,
) -> Result<Vec<TemplateMatch>> {
    result_limit(max_results)?;
    let (tw, th) = (template.width(), template.height());
    if tw > gray.width() || th > gray.height() {
        return Err(ImageError::Dimensions);
    }
    let positions = u64::from(gray.width() - tw + 1) * u64::from(gray.height() - th + 1);
    if positions.saturating_mul(u64::from(tw) * u64::from(th)) > 250_000_000 {
        return Err(ImageError::Limit("template matching work"));
    }
    gray.limits.bytes(positions as usize, 4)?;
    let (op, table) = match method {
        MatchMethod::SquaredDifference => (
            template_matching::MatchTemplateMethod::SumOfSquaredErrors,
            None,
        ),
        MatchMethod::NormalizedCorrelation => {
            if template
                .as_bytes()
                .iter()
                .all(|&p| p == template.as_bytes()[0])
            {
                return Err(ImageError::Invalid(
                    "normalized correlation requires a nonconstant template",
                ));
            }
            (
                template_matching::MatchTemplateMethod::CrossCorrelationNormalized,
                Some(integral(gray)?),
            )
        }
    };
    let scores = template_matching::match_template(&gray.image, &template.image, op);
    let mut heap = BinaryHeap::new();
    for (x, y, &Luma([score])) in scores.enumerate_pixels() {
        let bits = if let Some(table) = &table {
            if table.sum(Rect::new(x, y, tw, th))? == 0 {
                continue;
            }
            score.clamp(0., 1.).to_bits()
        } else {
            !score.to_bits()
        };
        retain_best(&mut heap, max_results, (bits, Reverse((y, x, 0))));
    }
    Ok(best(heap)
        .map(|(bits, (y, x, _))| TemplateMatch {
            x,
            y,
            score: f32::from_bits(if table.is_some() { bits } else { !bits }),
        })
        .collect())
}

/// Thresholds and suppression settings for Harris corners.
#[derive(Clone, Copy, Debug)]
pub struct HarrisOptions {
    /// Harris constant in `(0, 0.25)`.
    pub k: f32,
    /// Minimum positive response `det(M) - k * trace(M)^2`, in Sobel units to the fourth power.
    pub min_score: f32,
    /// Local maximum search radius in pixels, up to 63.
    pub suppression_radius: u32,
    /// Maximum number of returned points, from 1 to 65536.
    pub max_results: usize,
}

impl Default for HarrisOptions {
    fn default() -> Self {
        Self {
            k: 0.04,
            min_score: 1_000_000.,
            suppression_radius: 2,
            max_results: 64,
        }
    }
}

/// A Harris corner at integer input pixel indices.
#[derive(Clone, Copy, Debug)]
pub struct Corner {
    /// Pixel column.
    pub x: u32,
    /// Pixel row.
    pub y: u32,
    /// Harris response; higher is stronger.
    pub score: f32,
}

/// Detect Harris corners from grayscale input using clamped edges, signed Sobel
/// derivatives, and Gaussian smoothing with sigma 1 pixel. Results are sorted
/// by decreasing positive response, then by row and column.
pub fn harris(gray: &Mask, options: HarrisOptions) -> Result<Vec<Corner>> {
    result_limit(options.max_results)?;
    if !(options.k > 0.
        && options.k < 0.25
        && options.min_score >= 0.
        && options.min_score.is_finite())
        || options.suppression_radius > 63
    {
        return Err(ImageError::Invalid(
            "invalid Harris constant, score, or suppression radius",
        ));
    }
    let (w, h) = (gray.width(), gray.height());
    gray.limits.area(w, h, 40)?;
    let gx = gradients::horizontal_sobel(&gray.image);
    let gy = gradients::vertical_sobel(&gray.image);
    let smooth = |a: &ImageBuffer<Luma<i16>, Vec<i16>>, b: &ImageBuffer<Luma<i16>, Vec<i16>>| {
        let products = ImageBuffer::from_fn(w, h, |x, y| {
            Luma([f32::from(a.get_pixel(x, y).0[0]) * f32::from(b.get_pixel(x, y).0[0])])
        });
        ip_filter::gaussian_blur_f32(&products, 1.)
    };
    let (xx, xy, yy) = (smooth(&gx, &gx), smooth(&gx, &gy), smooth(&gy, &gy));
    let scores = ImageBuffer::from_fn(w, h, |x, y| {
        let (a, b, c) = (
            xx.get_pixel(x, y).0[0],
            xy.get_pixel(x, y).0[0],
            yy.get_pixel(x, y).0[0],
        );
        let response = a * c - b * b - options.k * (a + c).powi(2);
        // Positive finite IEEE-754 values preserve order as u32, allowing
        // imageproc's integer nonmaximum suppression without quantization.
        Luma([if response > 0. && response >= options.min_score {
            response.to_bits()
        } else {
            0
        }])
    });
    let peaks = suppress::suppress_non_maximum(&scores, options.suppression_radius);
    let mut heap = BinaryHeap::new();
    for (x, y, &Luma([score])) in peaks.enumerate_pixels() {
        if score != 0 {
            retain_best(&mut heap, options.max_results, (score, Reverse((y, x, 0))));
        }
    }
    Ok(best(heap)
        .map(|(s, (y, x, _))| Corner {
            x,
            y,
            score: f32::from_bits(s),
        })
        .collect())
}

/// Whether a border surrounds foreground or a hole.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContourKind {
    /// Outer border of a foreground region.
    Outer,
    /// Inner border around a background region.
    Hole,
}

/// A traced border, ordered around its perimeter.
#[derive(Clone, Debug)]
pub struct Contour {
    /// Border pixel indices in tracing order. The first point is not repeated at the end.
    pub points: Vec<(u32, u32)>,
    /// Outer or hole border.
    pub kind: ContourKind,
    /// Index of the enclosing contour in the same result, when present.
    pub parent: Option<usize>,
}

/// Trace outer and hole contours of nonzero mask pixels, in discovery order.
/// Return an error when `max_results` is exceeded, keeping parent indices intact.
pub fn contours(mask: &Mask, max_results: usize) -> Result<Vec<Contour>> {
    result_limit(max_results)?;
    let (w, h) = (mask.width(), mask.height());
    mask.limits.area(w, h, 96)?;
    if w.max(h) >= i32::MAX as u32 {
        return Err(ImageError::Limit("contour dimensions"));
    }
    let found = ip_contours::find_contours::<u32>(&mask.image);
    if found.len() > max_results {
        return Err(ImageError::Limit("contour count"));
    }
    Ok(found
        .into_iter()
        .map(|c| Contour {
            points: c.points.into_iter().map(|p| (p.x, p.y)).collect(),
            kind: match c.border_type {
                ip_contours::BorderType::Outer => ContourKind::Outer,
                ip_contours::BorderType::Hole => ContourKind::Hole,
            },
            parent: c.parent,
        })
        .collect())
}
