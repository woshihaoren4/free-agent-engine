# fae-image

Synchronous Rust APIs for editing, drawing, measuring and viewing static
images. The library accepts caller-owned data and I/O streams.

```toml
[dependencies]
fae-image = { path = "/path/to/free-agent-engine/crates/fae-image" }
```

```rust
use std::fs::File;
use fae_image::{codec::{self, EncodeOptions}, edit::{self, ResizeFilter, ResizeMode}};

fn main() -> fae_image::Result<()> {
    let original = codec::decode(File::open("input.webp")?, Default::default())?;
    let resized = edit::resize(&original, 320, 240, ResizeMode::Fit, ResizeFilter::Lanczos3)?;
    codec::encode(&resized, EncodeOptions::Png, File::create("output.png")?)
}
```

| Module | Operations |
| --- | --- |
| `codec` | Inspect, decode and encode PNG, JPEG, WebP, BMP and single-frame GIF. |
| `canvas`, `selection` | Read and edit straight RGBA8 pixels; build and combine antialiased masks. |
| `edit`, `composite` | Crop, resize, adjust color, rotate, warp or blend an ordered stack of canvases. |
| `draw` | Fill and stroke shapes, draw curves and variable-width strokes, erase coverage, lay out and rasterize text. |
| `filter`, `analysis` | Convolution, Gaussian blur, median, Sobel, Canny, thresholding, morphology, labeling, integral images, distance, Hough lines and circles, template matching, Harris and contours. |
| `preview` | Render ASCII, optionally with exact pixels, alpha coverage, colors or edge view. |

Coordinates start at the upper left. Pixel `(x, y)` has center `(x+0.5,
y+0.5)`; rectangle right and bottom edges are exclusive. RGB is sRGB
and alpha is straight in public buffers. Sampling and gradients interpolate
premultiplied sRGB and alpha. The source-over blend formulas and detector
units are documented on their respective APIs.

`ImageLimits::default()` accepts encoded inputs up to 64 MiB, axes up to
8192 pixels, images up to 16 Mi pixels, and estimated working buffers up to
512 MiB. Individual operations also bound expensive kernels and searches.
EXIF orientation and color profiles are ignored. Text requires font bytes
with all requested glyphs and uses basic horizontal layout.

Run `cargo doc -p fae-image --no-deps --locked --open` to browse the API.
After changing the crate, run `python3 scripts/generate-fae-image-api.py`
from the workspace root before release. It runs the locked `cargo doc` build
and refreshes the crate's [Markdown API reference](API.md). Release the
reference with the crate so it matches the version in use. Update Rustdoc
comments in source to change the reference.
See the [layered drawing example](examples/layers.rs) and the
[FAE image Skill](../../docs/skills/fae-image/SKILL.md) for a complete workflow.
