//! Text previews with exact, nonoverlapping pixel blocks.

use std::{collections::BTreeMap, fmt::Write};

use crate::{Canvas, Color, ImageError, Rect, Result};

/// Settings for rendering a bounded text preview.
#[derive(Clone, Debug)]
pub struct PreviewOptions {
    /// A fully contained original-coordinate region; `None` means the whole image.
    pub region: Option<Rect>,
    /// Width and height of each block in pixels. Defaults to 1.
    pub shrink: u32,
    /// Maximum grid width. Defaults to 160 columns.
    pub max_columns: u32,
    /// Maximum grid height. Defaults to 80 rows.
    pub max_rows: u32,
    /// Maximum total output bytes, including labels and optional ANSI escapes. Defaults to 65536.
    pub max_bytes: usize,
    /// Include average alpha as a percentage.
    pub coverage: bool,
    /// Include this many colors, ranked by count in the selected region.
    pub colors: usize,
    /// Include exact RGBA values at these original-coordinate indices.
    pub samples: Vec<(u32, u32)>,
    /// Color the grid with ANSI foreground escapes. Defaults to false.
    pub ansi: bool,
    /// Show the maximum right/down luminance difference as a separate edge view.
    pub edges: bool,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self {
            region: None,
            shrink: 1,
            max_columns: 160,
            max_rows: 80,
            max_bytes: 65536,
            coverage: false,
            colors: 0,
            samples: Vec::new(),
            ansi: false,
            edges: false,
        }
    }
}

/// Render a region as ASCII. Edge blocks use only existing pixels. RGB is
/// averaged in premultiplied sRGB, then composited over white for display.
/// Fully transparent blocks are `?`. Exceeding a budget returns an error
/// suggesting a larger shrink factor or smaller region.
///
/// ```
/// use fae_image::{Canvas, Color, preview::{self, PreviewOptions}};
/// let image = Canvas::new(2, 2, Color::WHITE)?;
/// let text = preview::render(&image, &PreviewOptions { shrink: 2, ..Default::default() })?;
/// assert!(text.ends_with("@\n"));
/// # Ok::<(), fae_image::ImageError>(())
/// ```
pub fn render(canvas: &Canvas, options: &PreviewOptions) -> Result<String> {
    let r = options
        .region
        .unwrap_or(Rect::new(0, 0, canvas.width(), canvas.height()));
    r.check(canvas.width(), canvas.height())?;
    let n = options.shrink;
    if n == 0 {
        return Err(ImageError::Invalid("shrink must be a positive integer"));
    }
    let cols = r.width.div_ceil(n);
    let rows = r.height.div_ceil(n);
    let exhausted =
        || ImageError::Limit("preview output; increase --shrink or select a smaller --region");
    let budget = options.max_bytes.min(canvas.limits().max_buffer_bytes);
    let cells = u64::from(cols) * u64::from(rows);
    // Even the shortest sample line takes more than 20 bytes.
    if cols > options.max_columns
        || rows > options.max_rows
        || cells > budget as u64
        || options.samples.len() > budget / 20
    {
        return Err(exhausted());
    }
    canvas.limits().bytes(cells as usize, 4)?;
    if options.colors > 0 {
        canvas
            .limits()
            .bytes(canvas.limits().area(r.width, r.height, 1)?, 96)?;
    }
    for &(x, y) in &options.samples {
        canvas.get_pixel(x, y)?;
    }
    let mut out = format!(
        "Image: {}×{} | Region: x={} y={} width={} height={}\nPreview: {}×{} | Shrink: {} | {} | ? = transparent | background: white\n",
        canvas.width(),
        canvas.height(),
        r.x,
        r.y,
        r.width,
        r.height,
        cols,
        rows,
        n,
        if options.edges {
            "edges: weak -> strong: .:-=+*#%@"
        } else {
            "dark -> light: .:-=+*#%@"
        }
    );
    let mut grid = Vec::with_capacity(cells as usize);
    let mut colors = BTreeMap::new();
    let mut alpha = 0u64;
    for row in 0..rows {
        for col in 0..cols {
            let x = col * n;
            let y = row * n;
            let mut sums = [0u64; 4];
            let bw = n.min(r.width - x);
            let bh = n.min(r.height - y);
            for py in r.y + y..r.y + y + bh {
                for px in r.x + x..r.x + x + bw {
                    let rgba = canvas.image.get_pixel(px, py).0;
                    let a = u64::from(rgba[3]);
                    sums[3] += a;
                    for c in 0..3 {
                        sums[c] += u64::from(rgba[c]) * a;
                    }
                    if options.colors > 0 {
                        *colors
                            .entry(if a == 0 { Color::TRANSPARENT.0 } else { rgba })
                            .or_insert(0u64) += 1;
                    }
                }
            }
            let size = u64::from(bw) * u64::from(bh);
            let denom = size * 255;
            let rgb: [u8; 3] = std::array::from_fn(|c| {
                ((sums[c] + (denom - sums[3]) * 255 + denom / 2) / denom) as u8
            });
            alpha += sums[3];
            grid.push([rgb[0], rgb[1], rgb[2], u8::from(sums[3] != 0)]);
        }
    }
    let luma = |p: [u8; 4]| {
        (2126 * u32::from(p[0]) + 7152 * u32::from(p[1]) + 722 * u32::from(p[2]) + 5000) / 10000
    };
    for row in 0..rows as usize {
        for col in 0..cols as usize {
            let i = row * cols as usize + col;
            let [r, g, b, visible] = grid[i];
            let mut level = luma(grid[i]);
            if options.edges {
                level = [
                    (col + 1 < cols as usize, i + 1),
                    (row + 1 < rows as usize, i + cols as usize),
                ]
                .into_iter()
                .filter(|(inside, _)| *inside)
                .map(|(_, next)| level.abs_diff(luma(grid[next])))
                .max()
                .unwrap_or(0);
            }
            let ch = if visible == 0 {
                '?'
            } else {
                b".:-=+*#%@"[((level * 8 + 127) / 255) as usize] as char
            };
            if options.ansi && visible != 0 {
                write!(out, "\x1b[38;2;{r};{g};{b}m{ch}\x1b[0m").unwrap();
            } else {
                out.push(ch);
            }
            if out.len() > budget {
                return Err(exhausted());
            }
        }
        out.push('\n');
    }
    if options.coverage {
        writeln!(
            out,
            "Alpha coverage: {:.2}%",
            alpha as f64 * 100. / (255. * f64::from(r.width) * f64::from(r.height))
        )
        .unwrap();
    }
    if options.colors > 0 {
        let mut ranked: Vec<_> = colors.into_iter().collect();
        ranked.sort_unstable_by_key(|&(rgba, count)| (std::cmp::Reverse(count), rgba));
        for (rgba, count) in ranked.into_iter().take(options.colors) {
            writeln!(out, "Color: {rgba:?} × {count}").unwrap();
            if out.len() > budget {
                return Err(exhausted());
            }
        }
    }
    for &(x, y) in &options.samples {
        writeln!(out, "Pixel ({x}, {y}): {:?}", canvas.get_pixel(x, y)?.0).unwrap();
        if out.len() > budget {
            return Err(exhausted());
        }
    }
    if out.len() > budget {
        return Err(exhausted());
    }
    Ok(out)
}
