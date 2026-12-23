# `fae-image` Rust API

<!-- Generated from Rustdoc by scripts/generate-fae-image-api.py. Do not edit. -->

Paths use the `fae_image` crate name. Public declarations, inherent methods and documented members come from Rustdoc. Blanket and derived trait implementations are omitted.

## `fae_image`

Synchronous image editing, analysis, and text previews.

**Re-exports**

```rust
pub use canvas::Canvas;
pub use canvas::Color;
pub use canvas::Point;
pub use canvas::Rect;
pub use selection::Mask;
```

### `fae_image::ImageError`

```rust
pub enum ImageError {
    Unsupported(&'static str),
    Codec(String),
    Io(Error),
    Invalid(&'static str),
    Bounds,
    Dimensions,
    Limit(&'static str),
}
```

Error returned by image operations.

**`fae_image::ImageError::Unsupported`**

The format or a format feature is not supported.

**`fae_image::ImageError::Codec`**

Malformed image data or an encoding failure.

**`fae_image::ImageError::Io`**

A read or write failed.

**`fae_image::ImageError::Invalid`**

The operation received an invalid parameter.

**`fae_image::ImageError::Bounds`**

A pixel or rectangle is outside the canvas.

**`fae_image::ImageError::Dimensions`**

Two inputs must have the same dimensions.

**`fae_image::ImageError::Limit`**

An operation would exceed a configured resource limit.

### `fae_image::ImageLimits`

```rust
pub struct ImageLimits {
    pub max_input_bytes: usize,
    pub max_dimension: u32,
    pub max_pixels: usize,
    pub max_buffer_bytes: usize,
}
```

Resource budgets for a single canvas and its operations.

**`fae_image::ImageLimits::max_input_bytes`**

Maximum encoded input in bytes. Defaults to 64 MiB.

**`fae_image::ImageLimits::max_dimension`**

Maximum width or height. Defaults to 8192 pixels.

**`fae_image::ImageLimits::max_pixels`**

Maximum total pixels. Defaults to 16 Mi pixels.

**`fae_image::ImageLimits::max_buffer_bytes`**

Maximum estimated working buffer bytes. Defaults to 512 MiB.

### `fae_image::Result`

```rust
pub type Result<T> = Result<T, ImageError>;
```

Result of an image operation.

## `fae_image::analysis`

Image segmentation, measurement, and feature detection.

### `fae_image::analysis::adaptive_mean`

```rust
pub fn adaptive_mean(gray: &Mask, radius: u32) -> Result<Mask>
```

Adaptive threshold by the floored local mean in a square radius, in pixels. At the edges use only in-bounds pixels; samples at or above the mean are 255.

### `fae_image::analysis::connected_components`

```rust
pub fn connected_components(
    mask: &Mask,
    connectivity: Connectivity,
    max_results: usize,
) -> Result<Components>
```

Label connected runs of nonzero pixels as foreground, ignoring differences in coverage. Returns an error instead of truncating if `max_results` is exceeded.

### `fae_image::analysis::contours`

```rust
pub fn contours(mask: &Mask, max_results: usize) -> Result<Vec<Contour>>
```

Trace outer and hole contours of nonzero mask pixels, in discovery order. Return an error when `max_results` is exceeded, keeping parent indices intact.

### `fae_image::analysis::euclidean_distance`

```rust
pub fn euclidean_distance(mask: &Mask) -> Result<Field<f64>>
```

Return Euclidean distance, in pixels, from each index to the nearest nonzero mask pixel. If there are none, all distances are positive infinity.

### `fae_image::analysis::harris`

```rust
pub fn harris(gray: &Mask, options: HarrisOptions) -> Result<Vec<Corner>>
```

Detect Harris corners from grayscale input using clamped edges, signed Sobel derivatives, and Gaussian smoothing with sigma 1 pixel. Results are sorted by decreasing positive response, then by row and column.

### `fae_image::analysis::hough_circles`

```rust
pub fn hough_circles(gray: &Mask, options: CircleOptions) -> Result<Vec<Circle>>
```

Detect circles in grayscale input. Canny edge pixels vote in both gradient directions at each requested radius. Returns strongest votes first, with ties sorted by radius, row, and column. Distinct radii can share a center.

### `fae_image::analysis::hough_lines`

```rust
pub fn hough_lines(edges: &Mask, options: LineOptions) -> Result<Vec<Line>>
```

Detect Hough lines where nonzero pixels vote. Search all integer normal angles from 0 to 179 degrees. Returns strongest votes first, with ties sorted by angle and then signed distance; no foreground gives no results.

### `fae_image::analysis::integral`

```rust
pub fn integral(gray: &Mask) -> Result<IntegralImage>
```

Compute a 64-bit summed-area table for grayscale input.

### `fae_image::analysis::match_template`

```rust
pub fn match_template(
    gray: &Mask,
    template: &Mask,
    method: MatchMethod,
    max_results: usize,
) -> Result<Vec<TemplateMatch>>
```

Score every placement fully inside the grayscale image. Return up to `max_results` (1–65536) sorted best-first, breaking ties by row then column. A constant template is valid for squared difference and rejected for normalized correlation.

### `fae_image::analysis::morphology`

```rust
pub fn morphology(
    gray: &Mask,
    op: Morphology,
    element: &StructureElement,
) -> Result<Mask>
```

Apply grayscale morphology with the given element. Samples outside the image are ignored (equivalent to zero for dilation or 255 for erosion). At a pixel `p`, erosion samples `p + offset` and dilation samples `p - offset`.

### `fae_image::analysis::otsu`

```rust
pub fn otsu(gray: &Mask) -> Result<(u8, Mask)>
```

Compute an Otsu threshold and a binary mask of values strictly above it. All intensities are grayscale `0..=255`; foreground is 255.

### `fae_image::analysis::Circle`

```rust
pub struct Circle {
    pub center: Point,
    pub radius: u32,
    pub votes: u32,
}
```

One circle hypothesis from the Hough accumulator.

**`fae_image::analysis::Circle::center`**

Center in continuous canvas coordinates (pixel centers have half-integer offsets).

**`fae_image::analysis::Circle::radius`**

Radius in pixels.

**`fae_image::analysis::Circle::votes`**

Number of gradient votes for this center at this radius.

### `fae_image::analysis::CircleOptions`

```rust
pub struct CircleOptions {
    pub min_radius: u32,
    pub max_radius: u32,
    pub min_votes: u32,
    pub edge_threshold: f32,
    pub suppression_radius: u32,
    pub max_results: usize,
}
```

Search settings for gradient-directed Hough circles.

**`fae_image::analysis::CircleOptions::min_radius`**

Smallest integer radius to search, in pixels (inclusive, at least 1).

**`fae_image::analysis::CircleOptions::max_radius`**

Largest integer radius to search (inclusive, at most 512).

**`fae_image::analysis::CircleOptions::min_votes`**

Minimum center votes at a radius, at least 1.

**`fae_image::analysis::CircleOptions::edge_threshold`**

High Canny threshold in Sobel magnitude units; low is half of this.

**`fae_image::analysis::CircleOptions::suppression_radius`**

Nonmaximum suppression radius in center pixels at each tested radius, up to 63.

**`fae_image::analysis::CircleOptions::max_results`**

Maximum number of returned center/radius pairs, from 1 to 65536.

### `fae_image::analysis::Component`

```rust
pub struct Component {
    pub label: u32,
    pub area: u64,
    pub bounds: Rect,
}
```

Measurements of one foreground component.

**`fae_image::analysis::Component::label`**

Positive label assigned in first-pixel order.

**`fae_image::analysis::Component::area`**

Number of pixels in the component.

**`fae_image::analysis::Component::bounds`**

Inclusive top left with exclusive right and bottom edges.

### `fae_image::analysis::Components`

```rust
pub struct Components {
    pub labels: Field<u32>,
    pub components: Vec<Component>,
}
```

Label image and measurements of all foreground components.

**`fae_image::analysis::Components::labels`**

Positive foreground labels; background is zero.

**`fae_image::analysis::Components::components`**

Measurements sorted by label.

### `fae_image::analysis::Connectivity`

```rust
pub enum Connectivity {
    Four,
    Eight,
}
```

Neighbors considered connected in a binary image.

**`fae_image::analysis::Connectivity::Four`**

Orthogonal neighbors only.

**`fae_image::analysis::Connectivity::Eight`**

Orthogonal and diagonal neighbors.

### `fae_image::analysis::Contour`

```rust
pub struct Contour {
    pub points: Vec<(u32, u32)>,
    pub kind: ContourKind,
    pub parent: Option<usize>,
}
```

A traced border, ordered around its perimeter.

**`fae_image::analysis::Contour::points`**

Border pixel indices in tracing order. The first point is not repeated at the end.

**`fae_image::analysis::Contour::kind`**

Outer or hole border.

**`fae_image::analysis::Contour::parent`**

Index of the enclosing contour in the same result, when present.

### `fae_image::analysis::ContourKind`

```rust
pub enum ContourKind {
    Outer,
    Hole,
}
```

Whether a border surrounds foreground or a hole.

**`fae_image::analysis::ContourKind::Outer`**

Outer border of a foreground region.

**`fae_image::analysis::ContourKind::Hole`**

Inner border around a background region.

### `fae_image::analysis::Corner`

```rust
pub struct Corner {
    pub x: u32,
    pub y: u32,
    pub score: f32,
}
```

A Harris corner at integer input pixel indices.

**`fae_image::analysis::Corner::x`**

Pixel column.

**`fae_image::analysis::Corner::y`**

Pixel row.

**`fae_image::analysis::Corner::score`**

Harris response; higher is stronger.

### `fae_image::analysis::HarrisOptions`

```rust
pub struct HarrisOptions {
    pub k: f32,
    pub min_score: f32,
    pub suppression_radius: u32,
    pub max_results: usize,
}
```

Thresholds and suppression settings for Harris corners.

**`fae_image::analysis::HarrisOptions::k`**

Harris constant in `(0, 0.25)`.

**`fae_image::analysis::HarrisOptions::min_score`**

Minimum positive response `det(M) - k * trace(M)^2`, in Sobel units to the fourth power.

**`fae_image::analysis::HarrisOptions::suppression_radius`**

Local maximum search radius in pixels, up to 63.

**`fae_image::analysis::HarrisOptions::max_results`**

Maximum number of returned points, from 1 to 65536.

### `fae_image::analysis::IntegralImage`

```rust
pub struct IntegralImage { /* private fields */ }
```

An integral image of unsigned 8-bit grayscale values.

#### `fae_image::analysis::IntegralImage::sum`

```rust
pub fn sum(&self, rect: Rect) -> Result<u64>
```

Sum the grayscale values in a fully contained, nonempty source rectangle.

### `fae_image::analysis::Line`

```rust
pub struct Line {
    pub rho: i32,
    pub angle_degrees: u32,
    pub votes: u32,
}
```

One Hough line, using integer input pixel indices for coordinates.

**`fae_image::analysis::Line::rho`**

Signed distance bin: `round(x cos(theta) + y sin(theta))`, in pixels.

**`fae_image::analysis::Line::angle_degrees`**

Angle of the normal from the positive x-axis, clockwise in degrees, 0–179.

**`fae_image::analysis::Line::votes`**

Number of foreground votes in the bin.

### `fae_image::analysis::LineOptions`

```rust
pub struct LineOptions {
    pub min_votes: u32,
    pub suppression_radius: u32,
    pub max_results: usize,
}
```

Options for binary Hough line detection.

**`fae_image::analysis::LineOptions::min_votes`**

Minimum number of nonzero pixels voting in a bin; must be positive.

**`fae_image::analysis::LineOptions::suppression_radius`**

Nonmaximum suppression radius in angle and distance bins, up to 63.

**`fae_image::analysis::LineOptions::max_results`**

Maximum number of returned lines, from 1 to 65536.

### `fae_image::analysis::MatchMethod`

```rust
pub enum MatchMethod {
    SquaredDifference,
    NormalizedCorrelation,
}
```

Grayscale template score.

**`fae_image::analysis::MatchMethod::SquaredDifference`**

Sum of squared intensity differences; smaller scores are better.

**`fae_image::analysis::MatchMethod::NormalizedCorrelation`**

Dot product divided by both vectors’ Euclidean lengths; larger scores (0 to 1) are better. Zero-energy image windows are skipped.

### `fae_image::analysis::Morphology`

```rust
pub enum Morphology {
    Dilate,
    Erode,
    Open,
    Close,
}
```

Morphological operation on an 8-bit grayscale image or mask.

**`fae_image::analysis::Morphology::Dilate`**

Local maximum.

**`fae_image::analysis::Morphology::Erode`**

Local minimum.

**`fae_image::analysis::Morphology::Open`**

Erode followed by dilate.

**`fae_image::analysis::Morphology::Close`**

Dilate followed by erode.

### `fae_image::analysis::StructureElement`

```rust
pub struct StructureElement { /* private fields */ }
```

A set of neighbor offsets for morphology. Nonzero element pixels are active; the anchor is an index in the element’s own rectangle.

#### `fae_image::analysis::StructureElement::square`

```rust
pub fn square(radius: u8) -> Result<Self>
```

Construct a square of side `2*radius+1`, with radius up to 63.

#### `fae_image::analysis::StructureElement::from_mask`

```rust
pub fn from_mask(mask: &Mask, anchor: (u8, u8)) -> Result<Self>
```

Use any nonempty pattern up to 127×127, with an in-bounds anchor.

### `fae_image::analysis::TemplateMatch`

```rust
pub struct TemplateMatch {
    pub x: u32,
    pub y: u32,
    pub score: f32,
}
```

Score at one valid top-left placement of a template.

**`fae_image::analysis::TemplateMatch::x`**

Template’s top-left column in original image indices.

**`fae_image::analysis::TemplateMatch::y`**

Template’s top-left row in original image indices.

**`fae_image::analysis::TemplateMatch::score`**

Score in the units of the selected method.

## `fae_image::canvas`

Pixel storage and geometry shared by all operations.

### `fae_image::canvas::Canvas`

```rust
pub struct Canvas { /* private fields */ }
```

A nonempty row-major RGBA8 canvas, with straight alpha and sRGB channels.

#### `fae_image::canvas::Canvas::new`

```rust
pub fn new(width: u32, height: u32, color: Color) -> Result<Self>
```

Create a uniformly filled canvas, using default resource limits.

#### `fae_image::canvas::Canvas::with_limits`

```rust
pub fn with_limits(
    width: u32,
    height: u32,
    color: Color,
    limits: ImageLimits,
) -> Result<Self>
```

Create a uniformly filled canvas, rejecting zero dimensions and excessive allocations.

#### `fae_image::canvas::Canvas::from_rgba`

```rust
pub fn from_rgba(
    width: u32,
    height: u32,
    bytes: Vec<u8>,
    limits: ImageLimits,
) -> Result<Self>
```

Take ownership of tightly packed row-major RGBA bytes; reject a length mismatch.

#### `fae_image::canvas::Canvas::width`

```rust
pub fn width(&self) -> u32
```

Return the width in pixels.

#### `fae_image::canvas::Canvas::height`

```rust
pub fn height(&self) -> u32
```

Return the height in pixels.

#### `fae_image::canvas::Canvas::limits`

```rust
pub fn limits(&self) -> ImageLimits
```

Return the resource limits inherited by derived canvases.

#### `fae_image::canvas::Canvas::as_rgba`

```rust
pub fn as_rgba(&self) -> &[u8] ⓘ
```

Borrow the complete row-major RGBA byte buffer.

#### `fae_image::canvas::Canvas::get_pixel`

```rust
pub fn get_pixel(&self, x: u32, y: u32) -> Result<Color>
```

Read the pixel at the given integer indices, or return an out-of-bounds error.

#### `fae_image::canvas::Canvas::set_pixel`

```rust
pub fn set_pixel(&mut self, x: u32, y: u32, color: Color) -> Result<()>
```

Replace a pixel in place, or return an out-of-bounds error.

#### `fae_image::canvas::Canvas::read_rect`

```rust
pub fn read_rect(&self, rect: Rect) -> Result<Vec<Color>>
```

Read a fully contained region in row-major order.

#### `fae_image::canvas::Canvas::map_pixels`

```rust
pub fn map_pixels(&mut self, map: impl FnMut(u32, u32, Color) -> Color)
```

Modify each pixel in place, visiting integer coordinates in row-major order.

### `fae_image::canvas::Color`

```rust
pub struct Color(pub [u8; 4]);
```

sRGB channels and straight alpha, in RGBA order.

#### `fae_image::canvas::Color::TRANSPARENT`

```rust
pub const TRANSPARENT: Self
```

Fully transparent black.

#### `fae_image::canvas::Color::BLACK`

```rust
pub const BLACK: Self
```

Opaque black.

#### `fae_image::canvas::Color::WHITE`

```rust
pub const WHITE: Self
```

Opaque white.

### `fae_image::canvas::Point`

```rust
pub struct Point {
    pub x: f32,
    pub y: f32,
}
```

Position in continuous canvas coordinates. Pixel `(x, y)` is centered at `(x + 0.5, y + 0.5)`, with positive axes pointing right and down.

**`fae_image::canvas::Point::x`**

Horizontal position in pixels.

**`fae_image::canvas::Point::y`**

Vertical position in pixels.

#### `fae_image::canvas::Point::new`

```rust
pub const fn new(x: f32, y: f32) -> Self
```

Construct a point; geometry operations validate that coordinates are finite.

### `fae_image::canvas::Rect`

```rust
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
```

Pixel rectangle, inclusive at the top left and exclusive at the bottom right.

**`fae_image::canvas::Rect::x`**

Left pixel index.

**`fae_image::canvas::Rect::y`**

Top pixel index.

**`fae_image::canvas::Rect::width`**

Width in pixels.

**`fae_image::canvas::Rect::height`**

Height in pixels.

#### `fae_image::canvas::Rect::new`

```rust
pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self
```

Construct a rectangle. Region operations reject zero or out-of-bounds extents.

## `fae_image::codec`

Content-based inspection and bounded decoding, with explicit output formats.

### `fae_image::codec::decode`

```rust
pub fn decode(reader: impl Read, limits: ImageLimits) -> Result<Canvas>
```

Decode a static image into straight RGBA8, interpreting RGB as sRGB. EXIF orientation is ignored; pixels are returned in stored order. ICC and other metadata are not applied or retained. PNG uses the default image, including when the file also contains APNG frames.





```rust
use fae_image::{Canvas, Color, codec::{self, EncodeOptions}};
let mut data = Vec::new();
codec::encode(&Canvas::new(1, 1, Color::WHITE)?, EncodeOptions::Png, &mut data)?;
assert_eq!(codec::decode(data.as_slice(), Default::default())?.get_pixel(0, 0)?, Color::WHITE);
```

### `fae_image::codec::encode`

```rust
pub fn encode(
    canvas: &Canvas,
    options: EncodeOptions,
    writer: impl Write,
) -> Result<()>
```

Encode a canvas to a caller-owned writer. JPEG rejects transparent input without an opaque matte; GIF reduces color and transparency to its palette.

### `fae_image::codec::inspect`

```rust
pub fn inspect(reader: impl Read, limits: ImageLimits) -> Result<ImageInfo>
```

Identify a static image by content and read its stored dimensions without decoding pixels. The stream is consumed up to the configured input limit.

### `fae_image::codec::EncodeOptions`

```rust
pub enum EncodeOptions {
    Png,
    Jpeg {
        quality: u8,
        background: Option<Color>,
    },
    WebP,
    Bmp,
    Gif,
}
```

Pick an output codec and its format-specific settings.

**`fae_image::codec::EncodeOptions::Png`**

Lossless PNG with RGBA.

**`fae_image::codec::EncodeOptions::Jpeg`**

JPEG with a quality of 1–100 and an optional opaque sRGB matte.

**`fae_image::codec::EncodeOptions::Jpeg.quality`**

Larger values generally preserve more detail.

**`fae_image::codec::EncodeOptions::Jpeg.background`**

Required if any source pixel is not opaque.

**`fae_image::codec::EncodeOptions::WebP`**

Lossless WebP with RGBA.

**`fae_image::codec::EncodeOptions::Bmp`**

BMP with RGBA.

**`fae_image::codec::EncodeOptions::Gif`**

Static GIF; quantizes RGB and uses binary transparency (`alpha < 128`).

### `fae_image::codec::ImageFormat`

```rust
pub enum ImageFormat {
    Png,
    Jpeg,
    WebP,
    Bmp,
    Gif,
}
```

Static image formats accepted by the crate.

**`fae_image::codec::ImageFormat::Png`**

Portable Network Graphics.

**`fae_image::codec::ImageFormat::Jpeg`**

Joint Photographic Experts Group format.

**`fae_image::codec::ImageFormat::WebP`**

WebP (lossless when encoding).

**`fae_image::codec::ImageFormat::Bmp`**

Windows bitmap.

**`fae_image::codec::ImageFormat::Gif`**

Single-frame GIF with indexed color.

### `fae_image::codec::ImageInfo`

```rust
pub struct ImageInfo {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
}
```

Image header information, before any orientation correction.

**`fae_image::codec::ImageInfo::format`**

Detected format.

**`fae_image::codec::ImageInfo::width`**

Stored width in pixels.

**`fae_image::codec::ImageInfo::height`**

Stored height in pixels.

## `fae_image::composite`

Straight-alpha compositing in sRGB channel space.

### `fae_image::composite::compose_layers`

```rust
pub fn compose_layers(
    width: u32,
    height: u32,
    layers: &[Layer<'_>],
    limits: ImageLimits,
) -> Result<Canvas>
```

Composite borrowed layers from bottom to top onto a new transparent canvas. Each layer is clipped to the output size; an empty layer list is valid.

### `fae_image::composite::overlay`

```rust
pub fn overlay(
    dst: &mut Canvas,
    src: &Canvas,
    options: OverlayOptions<'_>,
) -> Result<()>
```

Overlay a source in place, clipping to the destination. The output alpha is `sa + da*(1-sa)`; premultiplied RGB is `(1-sa)*da*d + sa*((1-da)*s + da*B(d,s))`. Invalid opacity and mask dimensions are checked before editing.

### `fae_image::composite::BlendMode`

```rust
pub enum BlendMode {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    Difference,
}
```

Separable blend functions. `d` and `s` are destination and source sRGB channels normalized to 0–1. The result is used in source-over compositing.

**`fae_image::composite::BlendMode::Normal`**

`s`.

**`fae_image::composite::BlendMode::Multiply`**

`d * s`.

**`fae_image::composite::BlendMode::Screen`**

`1 - (1 - d) * (1 - s)`.

**`fae_image::composite::BlendMode::Overlay`**

`2*d*s` if `d <= 0.5`, otherwise `1 - 2*(1-d)*(1-s)`.

**`fae_image::composite::BlendMode::Darken`**

`min(d, s)`.

**`fae_image::composite::BlendMode::Lighten`**

`max(d, s)`.

**`fae_image::composite::BlendMode::Difference`**

`abs(d - s)`.

### `fae_image::composite::Layer`

```rust
pub struct Layer<'a> {
    pub canvas: &'a Canvas,
    pub options: OverlayOptions<'a>,
}
```

A borrowed source canvas and its placement in a layer stack.

**`fae_image::composite::Layer::canvas`**

Source canvas; it is not modified.

**`fae_image::composite::Layer::options`**

Placement, opacity, blend mode and optional source-local mask.

### `fae_image::composite::OverlayOptions`

```rust
pub struct OverlayOptions<'a> {
    pub offset: (i32, i32),
    pub opacity: f32,
    pub blend: BlendMode,
    pub mask: Option<&'a Mask>,
}
```

Placement and blending settings for a source canvas.

**`fae_image::composite::OverlayOptions::offset`**

Destination offset, in integer pixels from the top left.

**`fae_image::composite::OverlayOptions::opacity`**

Source opacity in 0–1, multiplied by the mask and source alpha.

**`fae_image::composite::OverlayOptions::blend`**

Blend mode. Defaults to normal source-over.

**`fae_image::composite::OverlayOptions::mask`**

Optional mask in source-local coordinates, with the same dimensions as the source.

## `fae_image::draw`

Antialiased drawing, erasure and basic text layout.

### `fae_image::draw::draw_shape`

```rust
pub fn draw_shape(
    canvas: &mut Canvas,
    shape: Shape<'_>,
    style: ShapeStyle,
    options: DrawOptions<'_>,
) -> Result<()>
```

Draw a clipped, antialiased shape in place. Fill goes underneath the outline, and all parameters and temporary masks are checked before modification.

### `fae_image::draw::draw_stroke`

```rust
pub fn draw_stroke(
    canvas: &mut Canvas,
    stroke: BrushStroke<'_>,
    paint: Paint,
    options: DrawOptions<'_>,
) -> Result<()>
```

Draw an antialiased stroke in place using source-over. Invalid coordinates, widths, opacity, selection dimensions, or resource limits return an error before modifying the canvas. Single-point butt and square caps stamp a square.





```rust
use fae_image::{Canvas, Color, Point, draw::*};
let mut image = Canvas::new(12, 12, Color::TRANSPARENT)?;
draw_stroke(&mut image, BrushStroke::Polyline(&[Point::new(6., 6.)],
    StrokeStyle { width: 6., ..Default::default() }), Paint::Solid(Color::WHITE), Default::default())?;
assert_eq!(image.get_pixel(6, 6)?, Color::WHITE);
```

### `fae_image::draw::draw_text`

```rust
pub fn draw_text(
    canvas: &mut Canvas,
    origin: (i32, i32),
    text: &str,
    font: &[u8],
    options: TextOptions,
    color: Color,
    draw: DrawOptions<'_>,
) -> Result<TextLayout>
```

Draw the measured layout in place, placing its top-left box origin at the integer canvas coordinate `origin`. Ink outside the canvas is clipped. Selection and opacity multiply glyph coverage. The returned metrics are relative to the origin and independent of clipping, selection and paint alpha.

### `fae_image::draw::erase_mask`

```rust
pub fn erase_mask(
    canvas: &mut Canvas,
    coverage: &Mask,
    options: DrawOptions<'_>,
) -> Result<()>
```

Reduce alpha in place by mask coverage times strength and optional selection coverage. RGB is preserved unless alpha reaches zero. Mask sizes must match.

### `fae_image::draw::erase_stroke`

```rust
pub fn erase_stroke(
    canvas: &mut Canvas,
    stroke: BrushStroke<'_>,
    options: DrawOptions<'_>,
) -> Result<()>
```

Erase along an antialiased stroke using the same coverage rules as `erase_mask`.

### `fae_image::draw::measure_text`

```rust
pub fn measure_text(
    text: &str,
    font: &[u8],
    options: TextOptions,
    limits: ImageLimits,
) -> Result<TextLayout>
```

Measure basic horizontal text with a caller-provided TrueType/OpenType font. Uses glyph advances and kerning, Unicode line breaks, and grapheme fallback for long words. Returns an error on missing glyphs or invalid fonts/options. No shaping, bidi processing, or font fallback is performed.

### `fae_image::draw::Alignment`

```rust
pub enum Alignment {
    Left,
    Center,
    Right,
}
```

Horizontal alignment within the layout box.

**`fae_image::draw::Alignment::Left`**

Align line starts to the left edge.

**`fae_image::draw::Alignment::Center`**

Center each line.

**`fae_image::draw::Alignment::Right`**

Align line ends to the right edge.

### `fae_image::draw::BrushStroke`

```rust
pub enum BrushStroke<'a> {
    Polyline(&'a [Point], StrokeStyle),
    Variable {
        points: &'a [(Point, f32)],
        cap: Cap,
        join: Join,
    },
    Path(&'a [PathCommand], StrokeStyle),
}
```

Geometry of a freehand stroke.

**`fae_image::draw::BrushStroke::Polyline`**

Ordered polyline points with uniform width. A single point stamps the brush.

**`fae_image::draw::BrushStroke::Variable`**

Ordered points paired with full widths in pixels, linearly interpolated.

**`fae_image::draw::BrushStroke::Variable.points`**

Point and positive width at each vertex.

**`fae_image::draw::BrushStroke::Variable.cap`**

End shape.

**`fae_image::draw::BrushStroke::Variable.join`**

Corner shape.

**`fae_image::draw::BrushStroke::Path`**

Bézier or straight segments with a uniform width.

### `fae_image::draw::Cap`

```rust
pub enum Cap {
    Butt,
    Round,
    Square,
}
```

How a stroke ends.

**`fae_image::draw::Cap::Butt`**

Stop at the endpoint.

**`fae_image::draw::Cap::Round`**

Extend around the endpoint with a semicircle.

**`fae_image::draw::Cap::Square`**

Extend by half the stroke width with a square end.

### `fae_image::draw::DrawOptions`

```rust
pub struct DrawOptions<'a> {
    pub opacity: f32,
    pub mask: Option<&'a Mask>,
}
```

Shared coverage settings for drawing.

**`fae_image::draw::DrawOptions::opacity`**

Opacity in 0–1; defaults to 1.

**`fae_image::draw::DrawOptions::mask`**

Optional same-sized selection multiplied by raster coverage.

### `fae_image::draw::Join`

```rust
pub enum Join {
    Miter,
    Round,
    Bevel,
}
```

How segments meet at corners.

**`fae_image::draw::Join::Miter`**

Extend outer edges to their intersection, with bevel fallback at a miter limit of 4.

**`fae_image::draw::Join::Round`**

Round the outer corner.

**`fae_image::draw::Join::Bevel`**

Cut the outer corner with a straight edge.

### `fae_image::draw::Paint`

```rust
pub enum Paint {
    Solid(Color),
    Linear {
        start: Point,
        end: Point,
        colors: [Color; 2],
    },
    Radial {
        center: Point,
        radius: f32,
        colors: [Color; 2],
    },
}
```

A solid fill or a two-stop gradient. Gradients clamp outside their range and interpolate premultiplied sRGB and alpha at pixel centers.

**`fae_image::draw::Paint::Solid`**

A constant straight RGBA color.

**`fae_image::draw::Paint::Linear`**

Interpolate along the segment from `start` to `end`.

**`fae_image::draw::Paint::Linear.start`**

Start point (first color).

**`fae_image::draw::Paint::Linear.end`**

End point (second color).

**`fae_image::draw::Paint::Linear.colors`**

Colors at the two ends.

**`fae_image::draw::Paint::Radial`**

Interpolate with distance from `center`, reaching the second color at `radius`.

**`fae_image::draw::Paint::Radial.center`**

Gradient center.

**`fae_image::draw::Paint::Radial.radius`**

Positive radius in pixels.

**`fae_image::draw::Paint::Radial.colors`**

Center and outer colors.

### `fae_image::draw::Shape`

```rust
pub enum Shape<'a> {
    Line(Point, Point),
    Rectangle(Point, Point),
    Circle(Point, f32),
    Ellipse(Point, f32, f32),
    Path(&'a [PathCommand], FillRule),
}
```

Geometry of a shape in continuous canvas coordinates.

**`fae_image::draw::Shape::Line`**

A straight segment; specify a stroke to make it visible.

**`fae_image::draw::Shape::Rectangle`**

Opposite corners: top left, then bottom right.

**`fae_image::draw::Shape::Circle`**

Center and radius in pixels.

**`fae_image::draw::Shape::Ellipse`**

Center, horizontal radius, and vertical radius in pixels.

**`fae_image::draw::Shape::Path`**

Closed contours with a fill rule.

### `fae_image::draw::ShapeStyle`

```rust
pub struct ShapeStyle {
    pub fill: Option<Paint>,
    pub stroke: Option<(StrokeStyle, Paint)>,
}
```

Fill and outline for a shape.

**`fae_image::draw::ShapeStyle::fill`**

Optional fill paint, applied first.

**`fae_image::draw::ShapeStyle::stroke`**

Optional stroke width and paint, applied above the fill.

### `fae_image::draw::StrokeStyle`

```rust
pub struct StrokeStyle {
    pub width: f32,
    pub cap: Cap,
    pub join: Join,
}
```

Stroke width and geometry options.

**`fae_image::draw::StrokeStyle::width`**

Full width in pixels, in `(0, 4096]`.

**`fae_image::draw::StrokeStyle::cap`**

End shape for open paths.

**`fae_image::draw::StrokeStyle::join`**

Corner shape.

### `fae_image::draw::TextBounds`

```rust
pub struct TextBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}
```

Integer bounds of visible glyph pixels, relative to the top-left origin.

**`fae_image::draw::TextBounds::left`**

Inclusive left edge, which can be negative for overhangs.

**`fae_image::draw::TextBounds::top`**

Inclusive top edge.

**`fae_image::draw::TextBounds::right`**

Exclusive right edge.

**`fae_image::draw::TextBounds::bottom`**

Exclusive bottom edge.

### `fae_image::draw::TextLayout`

```rust
pub struct TextLayout {
    pub width: f32,
    pub height: f32,
    pub baselines: Vec<f32>,
    pub ink: Option<TextBounds>,
}
```

Metrics for the layout box and rasterized glyphs.

**`fae_image::draw::TextLayout::width`**

Requested width or the widest line’s advance in pixels.

**`fae_image::draw::TextLayout::height`**

Layout height in pixels, including empty lines.

**`fae_image::draw::TextLayout::baselines`**

Baseline offsets from the top, in pixels and in reading order.

**`fae_image::draw::TextLayout::ink`**

Bounds of nonzero 8-bit glyph coverage before clipping or compositing, or `None` if no glyph has visible ink.

### `fae_image::draw::TextOptions`

```rust
pub struct TextOptions {
    pub size: f32,
    pub max_width: Option<f32>,
    pub alignment: Alignment,
    pub line_height: Option<f32>,
    pub letter_spacing: f32,
}
```

Font and line layout parameters, in pixels.

**`fae_image::draw::TextOptions::size`**

Font size in pixels, in `(0, 4096]`. Defaults to 16.

**`fae_image::draw::TextOptions::max_width`**

Optional positive wrapping width; a single wide grapheme may overhang.

**`fae_image::draw::TextOptions::alignment`**

Horizontal line alignment. Defaults to left.

**`fae_image::draw::TextOptions::line_height`**

Positive baseline distance. Defaults to font height plus line gap.

**`fae_image::draw::TextOptions::letter_spacing`**

Extra spacing between glyphs, in pixels. Defaults to zero.

## `fae_image::edit`

Size, color, and geometry operations.

### `fae_image::edit::adjust`

```rust
pub fn adjust(
    canvas: &mut Canvas,
    adjustment: Adjustment,
    mask: Option<&Mask>,
) -> Result<()>
```

Adjust colors in place, interpolating with the original using optional mask coverage. Rejects mismatched mask sizes or nonfinite/invalid adjustments.

### `fae_image::edit::crop`

```rust
pub fn crop(canvas: &Canvas, rect: Rect) -> Result<Canvas>
```

Copy a fully contained, nonempty rectangle into a new canvas.

### `fae_image::edit::flip`

```rust
pub fn flip(canvas: &Canvas, direction: Flip) -> Canvas
```

Return a flipped copy of the canvas, preserving exact RGBA bytes.

### `fae_image::edit::resize`

```rust
pub fn resize(
    canvas: &Canvas,
    width: u32,
    height: u32,
    mode: ResizeMode,
    filter: ResizeFilter,
) -> Result<Canvas>
```

Resize to an exact size or fit into a box. Non-nearest filters resample premultiplied sRGB and alpha; zero dimensions or excess buffers return an error.

### `fae_image::edit::rotate`

```rust
pub fn rotate(
    canvas: &Canvas,
    radians: f64,
    pivot: Point,
    options: TransformOptions,
) -> Result<Canvas>
```

Rotate clockwise by `radians` around a source-coordinate pivot, keeping that pivot at the same destination coordinate. The caller chooses output size.

### `fae_image::edit::rotate_quarter`

```rust
pub fn rotate_quarter(canvas: &Canvas, turns: i32) -> Canvas
```

Rotate by a signed number of clockwise quarter turns, preserving exact pixels.

### `fae_image::edit::transform`

```rust
pub fn transform(
    canvas: &Canvas,
    matrix: Matrix,
    options: TransformOptions,
) -> Result<Canvas>
```

Map source coordinates to destination with `matrix`, using inverse sampling at destination pixel centers. Reject singular or nonfinite matrices.

### `fae_image::edit::Adjustment`

```rust
pub enum Adjustment {
    Brightness(i16),
    Contrast(f32),
    Hue(f32),
    Saturation(f32),
    Grayscale,
}
```

A per-pixel color adjustment in sRGB. Each variant preserves alpha.

**`fae_image::edit::Adjustment::Brightness`**

Add a signed 8-bit channel offset, with saturation.

**`fae_image::edit::Adjustment::Contrast`**

Multiply distance from sRGB midpoint 0.5 by a nonnegative factor.

**`fae_image::edit::Adjustment::Hue`**

Shift HSV hue by the specified degrees.

**`fae_image::edit::Adjustment::Saturation`**

Multiply HSV saturation by a nonnegative factor and clamp to 1.

**`fae_image::edit::Adjustment::Grayscale`**

Use Rec. 709 weights on encoded sRGB values.

### `fae_image::edit::Flip`

```rust
pub enum Flip {
    Horizontal,
    Vertical,
}
```

Axis direction to reverse.

**`fae_image::edit::Flip::Horizontal`**

Reverse the order of columns.

**`fae_image::edit::Flip::Vertical`**

Reverse the order of rows.

### `fae_image::edit::Interpolation`

```rust
pub enum Interpolation {
    Nearest,
    Bilinear,
    Bicubic,
}
```

Sampling between pixel centers during a geometry transform.

**`fae_image::edit::Interpolation::Nearest`**

Round to the nearest pixel center, preserving RGBA bytes.

**`fae_image::edit::Interpolation::Bilinear`**

Interpolate the four nearest pixels in premultiplied sRGB.

**`fae_image::edit::Interpolation::Bicubic`**

Interpolate in premultiplied sRGB with a Catmull–Rom kernel.

### `fae_image::edit::Matrix`

```rust
pub enum Matrix {
    Affine([f64; 6]),
    Projective([f64; 9]),
}
```

Row-major transform in continuous, pixel-center coordinates.

**`fae_image::edit::Matrix::Affine`**

Two rows `[a,b,c, d,e,f]`; the last row is `[0,0,1]`.

**`fae_image::edit::Matrix::Projective`**

Three rows in homogeneous coordinates.

### `fae_image::edit::ResizeFilter`

```rust
pub enum ResizeFilter {
    Nearest,
    Triangle,
    CatmullRom,
    Gaussian,
    Lanczos3,
}
```

The filter used to resize a canvas.

**`fae_image::edit::ResizeFilter::Nearest`**

Nearest pixel; keeps the exact source bytes.

**`fae_image::edit::ResizeFilter::Triangle`**

Triangle (linear) filter.

**`fae_image::edit::ResizeFilter::CatmullRom`**

Catmull–Rom cubic filter.

**`fae_image::edit::ResizeFilter::Gaussian`**

Gaussian sampling filter.

**`fae_image::edit::ResizeFilter::Lanczos3`**

Lanczos filter with a radius of three.

### `fae_image::edit::ResizeMode`

```rust
pub enum ResizeMode {
    Stretch,
    Fit,
}
```

How target resize dimensions are interpreted.

**`fae_image::edit::ResizeMode::Stretch`**

Resize to exactly the requested width and height.

**`fae_image::edit::ResizeMode::Fit`**

Preserve aspect ratio, rounding to the nearest nonzero pixel within the box.

### `fae_image::edit::TransformOptions`

```rust
pub struct TransformOptions {
    pub size: (u32, u32),
    pub interpolation: Interpolation,
    pub fill: Color,
}
```

Geometry and pixel sampling settings for a transform.

**`fae_image::edit::TransformOptions::size`**

Output width and height, in pixels.

**`fae_image::edit::TransformOptions::interpolation`**

How to sample mapped positions between input pixels.

**`fae_image::edit::TransformOptions::fill`**

Color used for individual samples outside the source or at infinity.

## `fae_image::filter`

Neighborhood filters and edge detection.

### `fae_image::filter::canny`

```rust
pub fn canny(
    gray: &Mask,
    low: f32,
    high: f32,
    border: BorderMode,
) -> Result<Mask>
```

Canny edges of grayscale input, with Gaussian sigma 1.4 pixels. Thresholds are Sobel magnitudes and must satisfy `0 <= low <= high` and `high > 0`. A zero low threshold includes any nonzero thinned gradient.

### `fae_image::filter::convolve`

```rust
pub fn convolve(
    gray: &Mask,
    width: u32,
    height: u32,
    coefficients: &[f32],
    border: BorderMode,
) -> Result<Field<f32>>
```

Compute a two-dimensional convolution on grayscale `0..=255` input. Coefficients are row-major and flipped in both axes. Kernel dimensions must be odd and in 1–63; output is signed floating point without clipping.

### `fae_image::filter::gaussian_blur`

```rust
pub fn gaussian_blur(
    canvas: &Canvas,
    sigma: f32,
    border: BorderMode<Color>,
    mask: Option<&Mask>,
) -> Result<Canvas>
```

Blur premultiplied sRGB and alpha with a Gaussian. `sigma` is in `(0, 32]` pixels. Returns a new canvas; an optional same-sized selection interpolates between original and blurred pixels in premultiplied space.

### `fae_image::filter::median`

```rust
pub fn median(
    gray: &Mask,
    x_radius: u32,
    y_radius: u32,
    border: BorderMode,
) -> Result<Mask>
```

Median-filter grayscale values in a `(2*x_radius+1) × (2*y_radius+1)` window. Radii are in pixels and may be zero, up to 63.

### `fae_image::filter::sobel`

```rust
pub fn sobel(gray: &Mask, border: BorderMode) -> Result<Sobel>
```

Find signed horizontal and vertical Sobel derivatives of grayscale samples.

### `fae_image::filter::BorderMode`

```rust
pub enum BorderMode<T = u8> {
    Clamp,
    Reflect,
    Wrap,
    Constant(T),
}
```

Values used beyond the image boundary in neighborhood filters.

**`fae_image::filter::BorderMode::Clamp`**

Repeat the closest edge pixel.

**`fae_image::filter::BorderMode::Reflect`**

Reflect pixels without repeating the edge pixel (a one-pixel axis clamps).

**`fae_image::filter::BorderMode::Wrap`**

Wrap to the opposite side.

**`fae_image::filter::BorderMode::Constant`**

Use the specified sample.

### `fae_image::filter::Field`

```rust
pub struct Field<T> {
    pub width: u32,
    pub height: u32,
    pub values: Vec<T>,
}
```

Row-major scalar output at image pixel indices.

**`fae_image::filter::Field::width`**

Number of pixels per row.

**`fae_image::filter::Field::height`**

Number of rows.

**`fae_image::filter::Field::values`**

Values in row-major order.

### `fae_image::filter::Sobel`

```rust
pub struct Sobel {
    pub x: Field<i16>,
    pub y: Field<i16>,
    pub magnitude: Field<f32>,
}
```

Signed Sobel derivatives and floating-point Euclidean magnitude.

**`fae_image::filter::Sobel::x`**

Horizontal derivative in grayscale channel units.

**`fae_image::filter::Sobel::y`**

Vertical derivative in grayscale channel units.

**`fae_image::filter::Sobel::magnitude`**

`hypot(x, y)`, without rounding to 8 bits.

## `fae_image::preview`

Text previews with exact, nonoverlapping pixel blocks.

### `fae_image::preview::render`

```rust
pub fn render(canvas: &Canvas, options: &PreviewOptions) -> Result<String>
```

Render a region as ASCII. Edge blocks use only existing pixels. RGB is averaged in premultiplied sRGB, then composited over white for display. Fully transparent blocks are `?`. Exceeding a budget returns an error suggesting a larger shrink factor or smaller region.





```rust
use fae_image::{Canvas, Color, preview::{self, PreviewOptions}};
let image = Canvas::new(2, 2, Color::WHITE)?;
let text = preview::render(&image, &PreviewOptions { shrink: 2, ..Default::default() })?;
assert!(text.ends_with("@\n"));
```

### `fae_image::preview::PreviewOptions`

```rust
pub struct PreviewOptions {
    pub region: Option<Rect>,
    pub shrink: u32,
    pub max_columns: u32,
    pub max_rows: u32,
    pub max_bytes: usize,
    pub coverage: bool,
    pub colors: usize,
    pub samples: Vec<(u32, u32)>,
    pub ansi: bool,
    pub edges: bool,
}
```

Settings for rendering a bounded text preview.

**`fae_image::preview::PreviewOptions::region`**

A fully contained original-coordinate region; `None` means the whole image.

**`fae_image::preview::PreviewOptions::shrink`**

Width and height of each block in pixels. Defaults to 1.

**`fae_image::preview::PreviewOptions::max_columns`**

Maximum grid width. Defaults to 160 columns.

**`fae_image::preview::PreviewOptions::max_rows`**

Maximum grid height. Defaults to 80 rows.

**`fae_image::preview::PreviewOptions::max_bytes`**

Maximum total output bytes, including labels and optional ANSI escapes. Defaults to 65536.

**`fae_image::preview::PreviewOptions::coverage`**

Include average alpha as a percentage.

**`fae_image::preview::PreviewOptions::colors`**

Include this many colors, ranked by count in the selected region.

**`fae_image::preview::PreviewOptions::samples`**

Include exact RGBA values at these original-coordinate indices.

**`fae_image::preview::PreviewOptions::ansi`**

Color the grid with ANSI foreground escapes. Defaults to false.

**`fae_image::preview::PreviewOptions::edges`**

Show the maximum right/down luminance difference as a separate edge view.

## `fae_image::selection`

Coverage masks and shared path geometry.

### `fae_image::selection::FillRule`

```rust
pub enum FillRule {
    NonZero,
    EvenOdd,
}
```

How interior points of a path are determined.

**`fae_image::selection::FillRule::NonZero`**

Fill when the signed winding count is nonzero.

**`fae_image::selection::FillRule::EvenOdd`**

Fill when an odd number of edges are crossed.

### `fae_image::selection::Mask`

```rust
pub struct Mask { /* private fields */ }
```

Row-major 8-bit coverage of a nonempty rectangle of pixels.

#### `fae_image::selection::Mask::from_gray`

```rust
pub fn from_gray(
    width: u32,
    height: u32,
    values: Vec<u8>,
    limits: ImageLimits,
) -> Result<Self>
```

Take tightly packed row-major gray values as coverage; reject a length mismatch.

#### `fae_image::selection::Mask::from_luma`

```rust
pub fn from_luma(canvas: &Canvas) -> Result<Self>
```

Build a mask from a canvas using Rec. 709 sRGB luma over black.

#### `fae_image::selection::Mask::rectangle`

```rust
pub fn rectangle(
    width: u32,
    height: u32,
    rect: Rect,
    limits: ImageLimits,
) -> Result<Self>
```

Build a hard-edged, fully contained rectangular mask.

#### `fae_image::selection::Mask::circle`

```rust
pub fn circle(
    width: u32,
    height: u32,
    center: Point,
    radius: f32,
    limits: ImageLimits,
) -> Result<Self>
```

Rasterize an antialiased circle in continuous coordinates; clip it to the mask bounds.

#### `fae_image::selection::Mask::path`

```rust
pub fn path(
    width: u32,
    height: u32,
    commands: &[PathCommand],
    rule: FillRule,
    limits: ImageLimits,
) -> Result<Self>
```

Rasterize closed contours with antialiasing and the chosen fill rule. Each subpath must end with `Close`; at most 4096 commands are accepted.

#### `fae_image::selection::Mask::width`

```rust
pub fn width(&self) -> u32
```

Width in pixels.

#### `fae_image::selection::Mask::height`

```rust
pub fn height(&self) -> u32
```

Height in pixels.

#### `fae_image::selection::Mask::as_bytes`

```rust
pub fn as_bytes(&self) -> &[u8] ⓘ
```

Borrow all coverages as row-major bytes.

#### `fae_image::selection::Mask::get`

```rust
pub fn get(&self, x: u32, y: u32) -> Result<u8>
```

Read one coverage by integer coordinates, returning an error outside the mask.

#### `fae_image::selection::Mask::union`

```rust
pub fn union(&self, other: &Self) -> Result<Self>
```

Per-pixel maximum coverage. Sizes must match.

#### `fae_image::selection::Mask::intersection`

```rust
pub fn intersection(&self, other: &Self) -> Result<Self>
```

Per-pixel minimum coverage. Sizes must match.

#### `fae_image::selection::Mask::difference`

```rust
pub fn difference(&self, other: &Self) -> Result<Self>
```

Subtract the other mask with saturation at zero. Sizes must match.

#### `fae_image::selection::Mask::invert`

```rust
pub fn invert(&self) -> Self
```

Return a mask with every coverage replaced with `255 - coverage`.

#### `fae_image::selection::Mask::feather`

```rust
pub fn feather(&self, sigma: f32) -> Result<Self>
```

Soften coverage using Gaussian blur, with zero coverage beyond the canvas. The standard deviation is in pixels and must be in `(0, 32]`.

### `fae_image::selection::PathCommand`

```rust
pub enum PathCommand {
    MoveTo(Point),
    LineTo(Point),
    QuadTo(Point, Point),
    CubicTo(Point, Point, Point),
    Close,
}
```

Commands in a continuous path. Curve tuples specify control points first and the endpoint last; all coordinates are in pixels.

**`fae_image::selection::PathCommand::MoveTo`**

Start a subpath.

**`fae_image::selection::PathCommand::LineTo`**

Add a straight segment.

**`fae_image::selection::PathCommand::QuadTo`**

Add a quadratic Bézier segment: one control point, then endpoint.

**`fae_image::selection::PathCommand::CubicTo`**

Add a cubic Bézier segment: two control points, then endpoint.

**`fae_image::selection::PathCommand::Close`**

Close the current subpath with a straight segment.
