//! Antialiased drawing, erasure and basic text layout.

mod text;

pub use text::{Alignment, TextBounds, TextLayout, TextOptions, draw_text, measure_text};

use crate::{
    Canvas, Color, ImageError, Mask, Point, Result,
    composite::{BlendMode, blend_premul, opacity},
    selection::{FillRule, PathCommand, build_path, check_commands, check_point, oval},
};

/// A solid fill or a two-stop gradient. Gradients clamp outside their range
/// and interpolate premultiplied sRGB and alpha at pixel centers.
#[derive(Clone, Copy, Debug)]
pub enum Paint {
    /// A constant straight RGBA color.
    Solid(Color),
    /// Interpolate along the segment from `start` to `end`.
    Linear {
        /// Start point (first color).
        start: Point,
        /// End point (second color).
        end: Point,
        /// Colors at the two ends.
        colors: [Color; 2],
    },
    /// Interpolate with distance from `center`, reaching the second color at `radius`.
    Radial {
        /// Gradient center.
        center: Point,
        /// Positive radius in pixels.
        radius: f32,
        /// Center and outer colors.
        colors: [Color; 2],
    },
}

impl Paint {
    fn validate(self) -> Result<()> {
        match self {
            Self::Solid(_) => (),
            Self::Linear { start, end, .. } => {
                check_point(start)?;
                check_point(end)?;
                if (end.x - start.x).hypot(end.y - start.y) < 1e-6 {
                    return Err(ImageError::Invalid("gradient endpoints must differ"));
                }
            }
            Self::Radial { center, radius, .. } => {
                check_point(center)?;
                if !radius.is_finite() || radius <= 0. {
                    return Err(ImageError::Invalid("gradient radius must be positive"));
                }
            }
        }
        Ok(())
    }

    fn sample(self, x: f32, y: f32) -> [f32; 4] {
        let (t, colors) = match self {
            Self::Solid(color) => return color.premul(),
            Self::Linear { start, end, colors } => {
                let (dx, dy) = (end.x - start.x, end.y - start.y);
                (
                    ((x - start.x) * dx + (y - start.y) * dy) / (dx * dx + dy * dy),
                    colors,
                )
            }
            Self::Radial {
                center,
                radius,
                colors,
            } => ((x - center.x).hypot(y - center.y) / radius, colors),
        };
        let t = t.clamp(0., 1.);
        let [a, b] = colors.map(Color::premul);
        std::array::from_fn(|i| a[i] * (1. - t) + b[i] * t)
    }
}

/// How a stroke ends.
#[derive(Clone, Copy, Debug, Default)]
pub enum Cap {
    /// Stop at the endpoint.
    Butt,
    /// Extend around the endpoint with a semicircle.
    #[default]
    Round,
    /// Extend by half the stroke width with a square end.
    Square,
}

/// How segments meet at corners.
#[derive(Clone, Copy, Debug, Default)]
pub enum Join {
    /// Extend outer edges to their intersection, with bevel fallback at a miter limit of 4.
    Miter,
    /// Round the outer corner.
    #[default]
    Round,
    /// Cut the outer corner with a straight edge.
    Bevel,
}

/// Stroke width and geometry options.
#[derive(Clone, Copy, Debug)]
pub struct StrokeStyle {
    /// Full width in pixels, in `(0, 4096]`.
    pub width: f32,
    /// End shape for open paths.
    pub cap: Cap,
    /// Corner shape.
    pub join: Join,
}

impl Default for StrokeStyle {
    fn default() -> Self {
        Self {
            width: 1.,
            cap: Cap::Round,
            join: Join::Round,
        }
    }
}

fn check_width(width: f32) -> Result<()> {
    if width > 0. && width <= 4096. {
        Ok(())
    } else {
        Err(ImageError::Invalid(
            "stroke width must be in (0, 4096] pixels",
        ))
    }
}

impl StrokeStyle {
    fn outline(self, path: &tiny_skia::Path) -> Result<Option<tiny_skia::Path>> {
        check_width(self.width)?;
        let stroke = tiny_skia::Stroke {
            width: self.width,
            line_cap: match self.cap {
                Cap::Butt => tiny_skia::LineCap::Butt,
                Cap::Round => tiny_skia::LineCap::Round,
                Cap::Square => tiny_skia::LineCap::Square,
            },
            line_join: match self.join {
                Join::Miter => tiny_skia::LineJoin::Miter,
                Join::Round => tiny_skia::LineJoin::Round,
                Join::Bevel => tiny_skia::LineJoin::Bevel,
            },
            ..Default::default()
        };
        Ok(path.stroke(&stroke, 1.))
    }
}

/// Geometry of a freehand stroke.
#[derive(Clone, Copy, Debug)]
pub enum BrushStroke<'a> {
    /// Ordered polyline points with uniform width. A single point stamps the brush.
    Polyline(&'a [Point], StrokeStyle),
    /// Ordered points paired with full widths in pixels, linearly interpolated.
    Variable {
        /// Point and positive width at each vertex.
        points: &'a [(Point, f32)],
        /// End shape.
        cap: Cap,
        /// Corner shape.
        join: Join,
    },
    /// Bézier or straight segments with a uniform width.
    Path(&'a [PathCommand], StrokeStyle),
}

/// Geometry of a shape in continuous canvas coordinates.
#[derive(Clone, Copy, Debug)]
pub enum Shape<'a> {
    /// A straight segment; specify a stroke to make it visible.
    Line(Point, Point),
    /// Opposite corners: top left, then bottom right.
    Rectangle(Point, Point),
    /// Center and radius in pixels.
    Circle(Point, f32),
    /// Center, horizontal radius, and vertical radius in pixels.
    Ellipse(Point, f32, f32),
    /// Closed contours with a fill rule.
    Path(&'a [PathCommand], FillRule),
}

/// Fill and outline for a shape.
#[derive(Clone, Copy, Debug, Default)]
pub struct ShapeStyle {
    /// Optional fill paint, applied first.
    pub fill: Option<Paint>,
    /// Optional stroke width and paint, applied above the fill.
    pub stroke: Option<(StrokeStyle, Paint)>,
}

/// Shared coverage settings for drawing.
#[derive(Clone, Copy, Debug)]
pub struct DrawOptions<'a> {
    /// Opacity in 0–1; defaults to 1.
    pub opacity: f32,
    /// Optional same-sized selection multiplied by raster coverage.
    pub mask: Option<&'a Mask>,
}

impl Default for DrawOptions<'_> {
    fn default() -> Self {
        Self {
            opacity: 1.,
            mask: None,
        }
    }
}

impl DrawOptions<'_> {
    fn validate(self, canvas: &Canvas) -> Result<()> {
        opacity(self.opacity)?;
        if let Some(mask) = self.mask {
            mask.check(canvas.width(), canvas.height())?;
        }
        Ok(())
    }

    fn strength(self, x: u32, y: u32) -> f32 {
        self.opacity * self.mask.map_or(1., |m| m.fraction(x, y))
    }
}

fn raster(canvas: &Canvas, path: &tiny_skia::Path, rule: FillRule) -> Result<Mask> {
    Mask::raster(canvas.width(), canvas.height(), path, rule, canvas.limits())
}

fn stamp(point: Point, width: f32, cap: Cap) -> Result<tiny_skia::Path> {
    check_point(point)?;
    check_width(width)?;
    let radius = width / 2.;
    match cap {
        Cap::Round => oval(point, radius, radius),
        Cap::Square | Cap::Butt => rectangle(
            Point::new(point.x - radius, point.y - radius),
            Point::new(point.x + radius, point.y + radius),
        ),
    }
}

fn rectangle(a: Point, b: Point) -> Result<tiny_skia::Path> {
    check_point(a)?;
    check_point(b)?;
    let r = tiny_skia::Rect::from_ltrb(a.x, a.y, b.x, b.y)
        .filter(|r| r.width() > 0. && r.height() > 0.)
        .ok_or(ImageError::Invalid("rectangle must have positive extent"))?;
    Ok(tiny_skia::PathBuilder::from_rect(r))
}

fn stroke_mask(canvas: &Canvas, stroke: BrushStroke<'_>) -> Result<Option<Mask>> {
    let path = match stroke {
        BrushStroke::Path(commands, style) => {
            style.outline(&build_path(commands, false, canvas.limits())?)?
        }
        BrushStroke::Polyline(points, style) => {
            check_commands(points.len(), canvas.limits())?;
            check_width(style.width)?;
            let (&first, rest) = points
                .split_first()
                .ok_or(ImageError::Invalid("stroke needs at least one point"))?;
            check_point(first)?;
            if rest.iter().all(|&p| p == first) {
                Some(stamp(first, style.width, style.cap)?)
            } else {
                let mut b = tiny_skia::PathBuilder::new();
                b.move_to(first.x, first.y);
                for &p in rest {
                    check_point(p)?;
                    b.line_to(p.x, p.y);
                }
                style.outline(&b.finish().ok_or(ImageError::Invalid("stroke path"))?)?
            }
        }
        BrushStroke::Variable { points, cap, join } => {
            check_commands(points.len(), canvas.limits())?;
            for &(p, w) in points {
                check_point(p)?;
                check_width(w)?;
            }
            let (&(first, width), rest) = points
                .split_first()
                .ok_or(ImageError::Invalid("stroke needs at least one point"))?;
            if rest.iter().all(|&(p, _)| p == first) {
                Some(stamp(
                    first,
                    points.iter().map(|&(_, w)| w).fold(width, f32::max),
                    cap,
                )?)
            } else {
                Some(variable_path(points, cap, join, canvas.limits())?)
            }
        }
    };
    path.map(|path| raster(canvas, &path, FillRule::NonZero))
        .transpose()
}

fn variable_path(
    points: &[(Point, f32)],
    cap: Cap,
    join: Join,
    limits: crate::ImageLimits,
) -> Result<tiny_skia::Path> {
    use lyon_tessellation::{
        BuffersBuilder, LineCap, LineJoin, StrokeOptions, StrokeTessellator, StrokeVertex,
        VertexBuffers, math::point, path::Path,
    };
    let mut builder = Path::builder_with_attributes(1);
    builder.begin(point(points[0].0.x, points[0].0.y), &[points[0].1]);
    for &(p, w) in &points[1..] {
        builder.line_to(point(p.x, p.y), &[w]);
    }
    builder.end(false);
    let cap = match cap {
        Cap::Butt => LineCap::Butt,
        Cap::Round => LineCap::Round,
        Cap::Square => LineCap::Square,
    };
    let join = match join {
        Join::Miter => LineJoin::Miter,
        Join::Round => LineJoin::Round,
        Join::Bevel => LineJoin::Bevel,
    };
    let style = StrokeOptions::default()
        .with_line_width(1.)
        .with_variable_line_width(0)
        .with_line_cap(cap)
        .with_line_join(join)
        .with_tolerance(0.15);
    // Round joins can generate many vertices. Bound input and tessellation
    // storage before converting the mesh into one antialiased winding fill.
    limits.bytes(points.len(), 8192)?;
    let mut mesh: VertexBuffers<_, u32> = VertexBuffers::new();
    StrokeTessellator::new()
        .tessellate_path(
            &builder.build(),
            &style,
            &mut BuffersBuilder::new(&mut mesh, |v: StrokeVertex<'_, '_>| v.position()),
        )
        .map_err(|_| ImageError::Invalid("variable stroke could not be tessellated"))?;
    limits.bytes(mesh.indices.len(), 24)?;
    let mut path = tiny_skia::PathBuilder::new();
    for tri in mesh.indices.chunks_exact(3) {
        let (a, mut b, mut c) = (
            mesh.vertices[tri[0] as usize],
            mesh.vertices[tri[1] as usize],
            mesh.vertices[tri[2] as usize],
        );
        if (b - a).cross(c - a) < 0. {
            std::mem::swap(&mut b, &mut c);
        }
        path.move_to(a.x, a.y);
        path.line_to(b.x, b.y);
        path.line_to(c.x, c.y);
        path.close();
    }
    path.finish()
        .ok_or(ImageError::Invalid("variable stroke is degenerate"))
}

fn apply(canvas: &mut Canvas, coverage: &Mask, options: DrawOptions<'_>, paint: Paint) {
    canvas.map_pixels(|x, y, c| {
        let strength = coverage.fraction(x, y) * options.strength(x, y);
        if strength == 0. {
            c
        } else {
            blend_premul(
                c,
                paint.sample(x as f32 + 0.5, y as f32 + 0.5),
                strength,
                BlendMode::Normal,
            )
        }
    });
}

/// Draw an antialiased stroke in place using source-over. Invalid coordinates,
/// widths, opacity, selection dimensions, or resource limits return an error
/// before modifying the canvas. Single-point butt and square caps stamp a square.
///
/// ```
/// use fae_image::{Canvas, Color, Point, draw::*};
/// let mut image = Canvas::new(12, 12, Color::TRANSPARENT)?;
/// draw_stroke(&mut image, BrushStroke::Polyline(&[Point::new(6., 6.)],
///     StrokeStyle { width: 6., ..Default::default() }), Paint::Solid(Color::WHITE), Default::default())?;
/// assert_eq!(image.get_pixel(6, 6)?, Color::WHITE);
/// # Ok::<(), fae_image::ImageError>(())
/// ```
pub fn draw_stroke(
    canvas: &mut Canvas,
    stroke: BrushStroke<'_>,
    paint: Paint,
    options: DrawOptions<'_>,
) -> Result<()> {
    options.validate(canvas)?;
    paint.validate()?;
    if let Some(coverage) = stroke_mask(canvas, stroke)? {
        apply(canvas, &coverage, options, paint);
    }
    Ok(())
}

/// Draw a clipped, antialiased shape in place. Fill goes underneath the outline,
/// and all parameters and temporary masks are checked before modification.
pub fn draw_shape(
    canvas: &mut Canvas,
    shape: Shape<'_>,
    style: ShapeStyle,
    options: DrawOptions<'_>,
) -> Result<()> {
    options.validate(canvas)?;
    if let Some(paint) = style.fill {
        paint.validate()?;
    }
    if let Some((_, paint)) = style.stroke {
        paint.validate()?;
    }
    let (path, rule) = match shape {
        Shape::Line(a, b) => (
            build_path(
                &[PathCommand::MoveTo(a), PathCommand::LineTo(b)],
                false,
                canvas.limits(),
            )?,
            FillRule::NonZero,
        ),
        Shape::Rectangle(a, b) => (rectangle(a, b)?, FillRule::NonZero),
        Shape::Circle(p, r) => (oval(p, r, r)?, FillRule::NonZero),
        Shape::Ellipse(p, rx, ry) => (oval(p, rx, ry)?, FillRule::NonZero),
        Shape::Path(commands, rule) => (build_path(commands, true, canvas.limits())?, rule),
    };
    if style.fill.is_some() && style.stroke.is_some() {
        canvas.limits().area(canvas.width(), canvas.height(), 3)?;
    }
    let fill = style
        .fill
        .filter(|_| !matches!(shape, Shape::Line(..)))
        .map(|p| raster(canvas, &path, rule).map(|mask| (mask, p)))
        .transpose()?;
    let outline = if let Some((s, p)) = style.stroke {
        s.outline(&path)?
            .map(|path| raster(canvas, &path, FillRule::NonZero).map(|mask| (mask, p)))
            .transpose()?
    } else {
        None
    };
    for (coverage, paint) in fill.into_iter().chain(outline) {
        apply(canvas, &coverage, options, paint);
    }
    Ok(())
}

/// Reduce alpha in place by mask coverage times strength and optional selection
/// coverage. RGB is preserved unless alpha reaches zero. Mask sizes must match.
pub fn erase_mask(canvas: &mut Canvas, coverage: &Mask, options: DrawOptions<'_>) -> Result<()> {
    options.validate(canvas)?;
    coverage.check(canvas.width(), canvas.height())?;
    canvas.map_pixels(|x, y, mut c| {
        let amount = coverage.fraction(x, y) * options.strength(x, y);
        if amount == 0. {
            return c;
        }
        c.0[3] = (f32::from(c.0[3]) * (1. - amount)).round() as u8;
        if c.0[3] == 0 { Color::TRANSPARENT } else { c }
    });
    Ok(())
}

/// Erase along an antialiased stroke using the same coverage rules as [`erase_mask`].
pub fn erase_stroke(
    canvas: &mut Canvas,
    stroke: BrushStroke<'_>,
    options: DrawOptions<'_>,
) -> Result<()> {
    options.validate(canvas)?;
    if let Some(mask) = stroke_mask(canvas, stroke)? {
        erase_mask(canvas, &mask, options)?;
    }
    Ok(())
}
