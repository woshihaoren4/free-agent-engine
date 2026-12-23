//! Coverage masks and shared path geometry.

use crate::{Canvas, ImageError, ImageLimits, Point, Rect, Result};

/// How interior points of a path are determined.
#[derive(Clone, Copy, Debug, Default)]
pub enum FillRule {
    /// Fill when the signed winding count is nonzero.
    #[default]
    NonZero,
    /// Fill when an odd number of edges are crossed.
    EvenOdd,
}

impl FillRule {
    fn skia(self) -> tiny_skia::FillRule {
        match self {
            Self::NonZero => tiny_skia::FillRule::Winding,
            Self::EvenOdd => tiny_skia::FillRule::EvenOdd,
        }
    }
}

/// Commands in a continuous path. Curve tuples specify control points first
/// and the endpoint last; all coordinates are in pixels.
#[derive(Clone, Copy, Debug)]
pub enum PathCommand {
    /// Start a subpath.
    MoveTo(Point),
    /// Add a straight segment.
    LineTo(Point),
    /// Add a quadratic Bézier segment: one control point, then endpoint.
    QuadTo(Point, Point),
    /// Add a cubic Bézier segment: two control points, then endpoint.
    CubicTo(Point, Point, Point),
    /// Close the current subpath with a straight segment.
    Close,
}

pub(crate) const MAX_PATH_COMMANDS: usize = 4096;

pub(crate) fn check_commands(len: usize, limits: ImageLimits) -> Result<()> {
    if len > MAX_PATH_COMMANDS {
        return Err(ImageError::Limit("path commands (maximum 4096)"));
    }
    limits.bytes(len, 128)?;
    Ok(())
}

pub(crate) fn check_point(p: Point) -> Result<()> {
    if !p.valid() || p.x.abs().max(p.y.abs()) > 1_048_576. {
        return Err(ImageError::Invalid(
            "path coordinates must be finite and within ±1048576 pixels",
        ));
    }
    Ok(())
}

pub(crate) fn build_path(
    commands: &[PathCommand],
    closed: bool,
    limits: ImageLimits,
) -> Result<tiny_skia::Path> {
    check_commands(commands.len(), limits)?;
    let mut builder = tiny_skia::PathBuilder::new();
    let mut active = false;
    let mut segments = false;
    let invalid = || {
        ImageError::Invalid(
            "path requires MoveTo before each subpath, segments, and Close for each filled contour",
        )
    };
    for &command in commands {
        match command {
            PathCommand::MoveTo(p) if !active || (!closed && segments) => {
                check_point(p)?;
                builder.move_to(p.x, p.y);
                active = true;
                segments = false;
            }
            PathCommand::LineTo(p) if active => {
                check_point(p)?;
                builder.line_to(p.x, p.y);
                segments = true;
            }
            PathCommand::QuadTo(c, p) if active => {
                check_point(c)?;
                check_point(p)?;
                builder.quad_to(c.x, c.y, p.x, p.y);
                segments = true;
            }
            PathCommand::CubicTo(a, b, p) if active => {
                check_point(a)?;
                check_point(b)?;
                check_point(p)?;
                builder.cubic_to(a.x, a.y, b.x, b.y, p.x, p.y);
                segments = true;
            }
            PathCommand::Close if active && segments => {
                builder.close();
                active = false;
            }
            _ => return Err(invalid()),
        }
    }
    if active && (closed || !segments) {
        return Err(invalid());
    }
    builder.finish().ok_or_else(invalid)
}

/// Row-major 8-bit coverage of a nonempty rectangle of pixels.
#[derive(Clone, Debug)]
pub struct Mask {
    pub(crate) image: image::GrayImage,
    pub(crate) limits: ImageLimits,
}

impl Mask {
    /// Take tightly packed row-major gray values as coverage; reject a length mismatch.
    pub fn from_gray(
        width: u32,
        height: u32,
        values: Vec<u8>,
        limits: ImageLimits,
    ) -> Result<Self> {
        if limits.area(width, height, 1)? != values.len() {
            return Err(ImageError::Dimensions);
        }
        Ok(Self {
            image: image::GrayImage::from_raw(width, height, values)
                .ok_or(ImageError::Dimensions)?,
            limits,
        })
    }

    /// Build a mask from a canvas using Rec. 709 sRGB luma over black.
    pub fn from_luma(canvas: &Canvas) -> Result<Self> {
        canvas.limits().area(canvas.width(), canvas.height(), 1)?;
        let image = image::GrayImage::from_fn(canvas.width(), canvas.height(), |x, y| {
            let [r, g, b, _] = crate::Color(canvas.image.get_pixel(x, y).0).premul();
            image::Luma([(255. * crate::edit::luma([r, g, b])).round() as u8])
        });
        Ok(Self {
            image,
            limits: canvas.limits(),
        })
    }

    /// Build a hard-edged, fully contained rectangular mask.
    pub fn rectangle(width: u32, height: u32, rect: Rect, limits: ImageLimits) -> Result<Self> {
        rect.check(width, height)?;
        limits.area(width, height, 1)?;
        let image = image::GrayImage::from_fn(width, height, |x, y| {
            image::Luma([
                if (rect.x..rect.x + rect.width).contains(&x)
                    && (rect.y..rect.y + rect.height).contains(&y)
                {
                    255
                } else {
                    0
                },
            ])
        });
        Ok(Self { image, limits })
    }

    /// Rasterize an antialiased circle in continuous coordinates; clip it to the mask bounds.
    pub fn circle(
        width: u32,
        height: u32,
        center: Point,
        radius: f32,
        limits: ImageLimits,
    ) -> Result<Self> {
        Self::raster(
            width,
            height,
            &oval(center, radius, radius)?,
            FillRule::NonZero,
            limits,
        )
    }

    /// Rasterize closed contours with antialiasing and the chosen fill rule.
    /// Each subpath must end with `Close`; at most 4096 commands are accepted.
    pub fn path(
        width: u32,
        height: u32,
        commands: &[PathCommand],
        rule: FillRule,
        limits: ImageLimits,
    ) -> Result<Self> {
        Self::raster(
            width,
            height,
            &build_path(commands, true, limits)?,
            rule,
            limits,
        )
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.image.height()
    }

    /// Borrow all coverages as row-major bytes.
    pub fn as_bytes(&self) -> &[u8] {
        self.image.as_raw()
    }

    /// Read one coverage by integer coordinates, returning an error outside the mask.
    pub fn get(&self, x: u32, y: u32) -> Result<u8> {
        self.image
            .get_pixel_checked(x, y)
            .map(|p| p.0[0])
            .ok_or(ImageError::Bounds)
    }

    /// Per-pixel maximum coverage. Sizes must match.
    pub fn union(&self, other: &Self) -> Result<Self> {
        self.combine(other, u8::max)
    }

    /// Per-pixel minimum coverage. Sizes must match.
    pub fn intersection(&self, other: &Self) -> Result<Self> {
        self.combine(other, u8::min)
    }

    /// Subtract the other mask with saturation at zero. Sizes must match.
    pub fn difference(&self, other: &Self) -> Result<Self> {
        self.combine(other, u8::saturating_sub)
    }

    /// Return a mask with every coverage replaced with `255 - coverage`.
    pub fn invert(&self) -> Self {
        let mut out = self.clone();
        image::imageops::invert(&mut out.image);
        out
    }

    /// Soften coverage using Gaussian blur, with zero coverage beyond the canvas.
    /// The standard deviation is in pixels and must be in `(0, 32]`.
    pub fn feather(&self, sigma: f32) -> Result<Self> {
        crate::filter::feather(self, sigma)
    }

    fn combine(&self, other: &Self, f: impl Fn(u8, u8) -> u8) -> Result<Self> {
        other.check(self.width(), self.height())?;
        Self::from_gray(
            self.width(),
            self.height(),
            self.as_bytes()
                .iter()
                .zip(other.as_bytes())
                .map(|(&a, &b)| f(a, b))
                .collect(),
            self.limits,
        )
    }

    pub(crate) fn fraction(&self, x: u32, y: u32) -> f32 {
        f32::from(self.image.get_pixel(x, y).0[0]) / 255.
    }

    pub(crate) fn check(&self, width: u32, height: u32) -> Result<()> {
        if (width, height) == self.image.dimensions() {
            Ok(())
        } else {
            Err(ImageError::Dimensions)
        }
    }

    pub(crate) fn raster(
        width: u32,
        height: u32,
        path: &tiny_skia::Path,
        rule: FillRule,
        limits: ImageLimits,
    ) -> Result<Self> {
        limits.area(width, height, 2)?;
        let mut bitmap =
            tiny_skia::Mask::new(width, height).ok_or(ImageError::Limit("raster mask"))?;
        bitmap.fill_path(path, rule.skia(), true, tiny_skia::Transform::identity());
        Self::from_gray(width, height, bitmap.data().to_vec(), limits)
    }
}

pub(crate) fn oval(center: Point, rx: f32, ry: f32) -> Result<tiny_skia::Path> {
    check_point(Point::new(center.x - rx, center.y - ry))?;
    check_point(Point::new(center.x + rx, center.y + ry))?;
    let bounds =
        tiny_skia::Rect::from_ltrb(center.x - rx, center.y - ry, center.x + rx, center.y + ry)
            .ok_or(ImageError::Invalid("ellipse radii must be positive"))?;
    tiny_skia::PathBuilder::from_oval(bounds)
        .ok_or(ImageError::Invalid("ellipse radii must be positive"))
}
