use ab_glyph::{Font, FontRef, GlyphId, OutlinedGlyph, ScaleFont, point};
use unicode_linebreak::{BreakOpportunity, linebreaks};
use unicode_segmentation::UnicodeSegmentation;

use super::DrawOptions;
use crate::{
    Canvas, Color, ImageError, ImageLimits, Result,
    composite::{BlendMode, blend},
};

/// Horizontal alignment within the layout box.
#[derive(Clone, Copy, Debug, Default)]
pub enum Alignment {
    /// Align line starts to the left edge.
    #[default]
    Left,
    /// Center each line.
    Center,
    /// Align line ends to the right edge.
    Right,
}

/// Font and line layout parameters, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct TextOptions {
    /// Font size in pixels, in `(0, 4096]`. Defaults to 16.
    pub size: f32,
    /// Optional positive wrapping width; a single wide grapheme may overhang.
    pub max_width: Option<f32>,
    /// Horizontal line alignment. Defaults to left.
    pub alignment: Alignment,
    /// Positive baseline distance. Defaults to font height plus line gap.
    pub line_height: Option<f32>,
    /// Extra spacing between glyphs, in pixels. Defaults to zero.
    pub letter_spacing: f32,
}

impl Default for TextOptions {
    fn default() -> Self {
        Self {
            size: 16.,
            max_width: None,
            alignment: Alignment::Left,
            line_height: None,
            letter_spacing: 0.,
        }
    }
}

/// Integer bounds of visible glyph pixels, relative to the top-left origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextBounds {
    /// Inclusive left edge, which can be negative for overhangs.
    pub left: i32,
    /// Inclusive top edge.
    pub top: i32,
    /// Exclusive right edge.
    pub right: i32,
    /// Exclusive bottom edge.
    pub bottom: i32,
}

/// Metrics for the layout box and rasterized glyphs.
#[derive(Clone, Debug)]
pub struct TextLayout {
    /// Requested width or the widest line's advance in pixels.
    pub width: f32,
    /// Layout height in pixels, including empty lines.
    pub height: f32,
    /// Baseline offsets from the top, in pixels and in reading order.
    pub baselines: Vec<f32>,
    /// Bounds of nonzero 8-bit glyph coverage before clipping or compositing,
    /// or `None` if no glyph has visible ink.
    pub ink: Option<TextBounds>,
}

type Layout = (TextLayout, Vec<OutlinedGlyph>);

fn layout(text: &str, font: &[u8], options: TextOptions, limits: ImageLimits) -> Result<Layout> {
    let sane = |v: f32| v.is_finite() && v.abs() <= 1_048_576.;
    if !(options.size > 0. && options.size <= 4096.)
        || options.max_width.is_some_and(|v| !sane(v) || v <= 0.)
        || options.line_height.is_some_and(|v| !sane(v) || v <= 0.)
        || !sane(options.letter_spacing)
    {
        return Err(ImageError::Invalid(
            "invalid text size, wrapping width, line height, or spacing",
        ));
    }
    if text.len() > limits.max_input_bytes || font.len() > limits.max_input_bytes {
        return Err(ImageError::Limit("text or font input bytes"));
    }
    limits.bytes(text.len().max(1), 256)?;
    let font = FontRef::try_from_slice(font)
        .map_err(|_| ImageError::Invalid("invalid font bytes"))?
        .into_scaled(options.size);
    let line_height = options
        .line_height
        .unwrap_or(font.height() + font.line_gap());
    if line_height <= 0. || !sane(line_height) || !sane(font.ascent()) {
        return Err(ImageError::Invalid("invalid font metrics"));
    }

    let mut glyphs = Vec::new();
    let mut lines = Vec::new();
    // Honor mandatory Unicode breaks as well as ordinary LF and CRLF.
    let mut paragraphs = Vec::new();
    let mandatory = |c| {
        matches!(
            c,
            '\n' | '\r' | '\u{0085}' | '\u{000b}' | '\u{000c}' | '\u{2028}' | '\u{2029}'
        )
    };
    let mut start = 0;
    let mut iter = text.char_indices().peekable();
    while let Some((i, c)) = iter.next() {
        if mandatory(c) {
            paragraphs.push(&text[start..i]);
            start = i + c.len_utf8();
            if c == '\r' && iter.peek().is_some_and(|&(_, next)| next == '\n') {
                iter.next();
                start += 1;
            }
        }
    }
    paragraphs.push(&text[start..]);

    for paragraph in paragraphs {
        let mut breaks = linebreaks(paragraph).peekable();
        let mut clusters = Vec::new();
        for (byte, grapheme) in paragraph.grapheme_indices(true) {
            let first = glyphs.len();
            for c in grapheme.chars() {
                let id = font.glyph_id(c);
                if id.0 == 0 {
                    return Err(ImageError::Invalid("font is missing a requested glyph"));
                }
                glyphs.push(id);
            }
            let end = byte + grapheme.len();
            while breaks.peek().is_some_and(|&(b, _)| b < end) {
                breaks.next();
            }
            let breakable = matches!(breaks.peek(), Some((b, BreakOpportunity::Allowed | BreakOpportunity::Mandatory)) if *b == end);
            let wrap_space = matches!(grapheme, " " | "\u{3000}");
            clusters.push((first, glyphs.len(), breakable, wrap_space));
        }
        if clusters.is_empty() {
            lines.push((glyphs.len(), glyphs.len(), 0.));
            continue;
        }
        let advance = |x: f32, prev: Option<GlyphId>, id| {
            x + prev.map_or(0., |p| font.kern(p, id) + options.letter_spacing) + font.h_advance(id)
        };
        let mut start = 0;
        while start < clusters.len() {
            let mut width = 0.;
            let mut last = None;
            let mut end = start;
            let mut wrap = None;
            let mut trailing_spaces = None;
            let mut resume = None;
            while end < clusters.len() {
                let (from, to, breakable, space) = clusters[end];
                let (mut next, mut prev) = (width, last);
                for &id in &glyphs[from..to] {
                    next = advance(next, prev, id);
                    prev = Some(id);
                }
                if end > start && !space && options.max_width.is_some_and(|w| next > w) {
                    if let Some((next_start, e, w)) = wrap {
                        resume = Some(next_start);
                        end = e;
                        width = w;
                    }
                    break;
                }
                if space {
                    trailing_spaces.get_or_insert((end, width));
                } else {
                    trailing_spaces = None;
                }
                width = next;
                last = prev;
                end += 1;
                if breakable {
                    let (visible_end, visible_width) = trailing_spaces.unwrap_or((end, width));
                    if visible_end > start {
                        wrap = Some((end, visible_end, visible_width));
                    }
                }
            }
            // Separator spaces may extend past the width so a wrapped word
            // can resume on the next line without a space-only line.
            if end == clusters.len()
                && options.max_width.is_some_and(|w| width > w)
                && let Some((e, w)) = trailing_spaces
            {
                resume = Some(end);
                end = e;
                width = w;
            }
            let from = clusters[start].0;
            let to = if end == start {
                from
            } else {
                clusters[end - 1].1
            };
            lines.push((from, to, width.max(0.)));
            start = resume.unwrap_or(end);
        }
    }

    let width = options
        .max_width
        .unwrap_or_else(|| lines.iter().map(|l| l.2).fold(0., f32::max));
    let height = line_height * lines.len() as f32;
    if !sane(width) || !sane(height) {
        return Err(ImageError::Limit("text layout extent"));
    }
    let mut metrics = TextLayout {
        width,
        height,
        baselines: Vec::new(),
        ink: None,
    };
    let mut positioned = Vec::new();
    let mut raster_work = 0usize;
    let mut outline_bytes = 0usize;
    for (i, (start, end, advance)) in lines.into_iter().enumerate() {
        let y = font.ascent() + i as f32 * line_height;
        metrics.baselines.push(y);
        let mut x = match options.alignment {
            Alignment::Left => 0.,
            Alignment::Center => (width - advance) / 2.,
            Alignment::Right => width - advance,
        };
        let mut last = None;
        for &id in &glyphs[start..end] {
            if let Some(last) = last {
                x += font.kern(last, id) + options.letter_spacing;
            }
            if !sane(x) || !sane(y) {
                return Err(ImageError::Limit("glyph position"));
            }
            if let Some(outline) = font.font().outline(id) {
                let bytes = limits.bytes(
                    outline.curves.capacity(),
                    std::mem::size_of::<ab_glyph::OutlineCurve>(),
                )?;
                outline_bytes = outline_bytes
                    .checked_add(bytes)
                    .ok_or(ImageError::Limit("text outlines"))?;
                limits.bytes(outline_bytes, 1)?;
                let glyph = OutlinedGlyph::new(
                    id.with_scale_and_position(options.size, point(x, y)),
                    outline,
                    font.scale_factor(),
                );
                let b = glyph.px_bounds();
                if ![b.min.x, b.max.x, b.min.y, b.max.y].into_iter().all(sane) {
                    return Err(ImageError::Limit("glyph bounds"));
                }
                let area = (b.width() as usize)
                    .checked_mul(b.height() as usize)
                    .ok_or(ImageError::Limit("glyph raster"))?;
                raster_work = raster_work
                    .checked_add(area)
                    .ok_or(ImageError::Limit("glyph raster"))?;
                limits.bytes(raster_work, 4)?;
                positioned.push(glyph);
            }
            x += font.h_advance(id);
            last = Some(id);
        }
    }
    Ok((metrics, positioned))
}

fn raster(metrics: &mut TextLayout, glyphs: &[OutlinedGlyph], mut plot: impl FnMut(i32, i32, u8)) {
    for g in glyphs {
        let b = g.px_bounds();
        g.draw(|x, y, value| {
            let cov = (value.clamp(0., 1.) * 255.).round() as u8;
            if cov == 0 {
                return;
            }
            let (x, y) = (b.min.x as i32 + x as i32, b.min.y as i32 + y as i32);
            let bounds = metrics.ink.get_or_insert(TextBounds {
                left: x,
                top: y,
                right: x + 1,
                bottom: y + 1,
            });
            bounds.left = bounds.left.min(x);
            bounds.top = bounds.top.min(y);
            bounds.right = bounds.right.max(x + 1);
            bounds.bottom = bounds.bottom.max(y + 1);
            plot(x, y, cov);
        });
    }
}

/// Measure basic horizontal text with a caller-provided TrueType/OpenType font.
/// Uses glyph advances and kerning, Unicode line breaks, and grapheme fallback
/// for long words. Returns an error on missing glyphs or invalid fonts/options.
/// No shaping, bidi processing, or font fallback is performed.
pub fn measure_text(
    text: &str,
    font: &[u8],
    options: TextOptions,
    limits: ImageLimits,
) -> Result<TextLayout> {
    let (mut metrics, glyphs) = layout(text, font, options, limits)?;
    raster(&mut metrics, &glyphs, |_, _, _| {});
    Ok(metrics)
}

/// Draw the measured layout in place, placing its top-left box origin at the
/// integer canvas coordinate `origin`. Ink outside the canvas is clipped.
/// Selection and opacity multiply glyph coverage. The returned metrics are
/// relative to the origin and independent of clipping, selection and paint alpha.
pub fn draw_text(
    canvas: &mut Canvas,
    origin: (i32, i32),
    text: &str,
    font: &[u8],
    options: TextOptions,
    color: Color,
    draw: DrawOptions<'_>,
) -> Result<TextLayout> {
    draw.validate(canvas)?;
    let (mut metrics, glyphs) = layout(text, font, options, canvas.limits())?;
    raster(&mut metrics, &glyphs, |x, y, cov| {
        if let (Some(x), Some(y)) = (
            origin.0.checked_add(x).and_then(|x| u32::try_from(x).ok()),
            origin.1.checked_add(y).and_then(|y| u32::try_from(y).ok()),
        ) && let Some(pixel) = canvas.image.get_pixel_mut_checked(x, y)
        {
            pixel.0 = blend(
                Color(pixel.0),
                color,
                f32::from(cov) / 255. * draw.strength(x, y),
                BlendMode::Normal,
            )
            .0;
        }
    });
    Ok(metrics)
}
