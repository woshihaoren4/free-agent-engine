//! Pixel storage and geometry shared by all operations.

use crate::{ImageError, ImageLimits, Result};

/// sRGB channels and straight alpha, in RGBA order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Color(pub [u8; 4]);

impl Color {
    /// Fully transparent black.
    pub const TRANSPARENT: Self = Self([0; 4]);
    /// Opaque black.
    pub const BLACK: Self = Self([0, 0, 0, 255]);
    /// Opaque white.
    pub const WHITE: Self = Self([255; 4]);

    pub(crate) fn premul(self) -> [f32; 4] {
        let [r, g, b, a] = self.0.map(|v| f32::from(v) / 255.);
        [r * a, g * a, b * a, a]
    }

    pub(crate) fn straight([r, g, b, a]: [f32; 4]) -> Self {
        let byte = |v: f32| (255. * v.clamp(0., 1.)).round() as u8;
        if byte(a) == 0 {
            Self::TRANSPARENT
        } else {
            Self([byte(r / a), byte(g / a), byte(b / a), byte(a)])
        }
    }
}

/// Position in continuous canvas coordinates. Pixel `(x, y)` is centered at
/// `(x + 0.5, y + 0.5)`, with positive axes pointing right and down.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// Horizontal position in pixels.
    pub x: f32,
    /// Vertical position in pixels.
    pub y: f32,
}

impl Point {
    /// Construct a point; geometry operations validate that coordinates are finite.
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub(crate) fn valid(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// Pixel rectangle, inclusive at the top left and exclusive at the bottom right.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rect {
    /// Left pixel index.
    pub x: u32,
    /// Top pixel index.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Rect {
    /// Construct a rectangle. Region operations reject zero or out-of-bounds extents.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub(crate) fn check(self, width: u32, height: u32) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Err(ImageError::Invalid("region dimensions must be positive"));
        }
        if self.x > width
            || self.y > height
            || self.width > width - self.x
            || self.height > height - self.y
        {
            return Err(ImageError::Bounds);
        }
        Ok(())
    }
}

/// A nonempty row-major RGBA8 canvas, with straight alpha and sRGB channels.
#[derive(Clone, Debug)]
pub struct Canvas {
    pub(crate) image: image::RgbaImage,
    pub(crate) limits: ImageLimits,
}

impl Canvas {
    /// Create a uniformly filled canvas, using default resource limits.
    pub fn new(width: u32, height: u32, color: Color) -> Result<Self> {
        Self::with_limits(width, height, color, ImageLimits::default())
    }

    /// Create a uniformly filled canvas, rejecting zero dimensions and excessive allocations.
    pub fn with_limits(width: u32, height: u32, color: Color, limits: ImageLimits) -> Result<Self> {
        limits.area(width, height, 4)?;
        Ok(Self {
            image: image::RgbaImage::from_pixel(width, height, image::Rgba(color.0)),
            limits,
        })
    }

    /// Take ownership of tightly packed row-major RGBA bytes; reject a length mismatch.
    pub fn from_rgba(width: u32, height: u32, bytes: Vec<u8>, limits: ImageLimits) -> Result<Self> {
        limits.area(width, height, 4)?;
        if bytes.len() != width as usize * height as usize * 4 {
            return Err(ImageError::Dimensions);
        }
        Ok(Self {
            image: image::RgbaImage::from_raw(width, height, bytes)
                .ok_or(ImageError::Dimensions)?,
            limits,
        })
    }

    /// Return the width in pixels.
    pub fn width(&self) -> u32 {
        self.image.width()
    }

    /// Return the height in pixels.
    pub fn height(&self) -> u32 {
        self.image.height()
    }

    /// Return the resource limits inherited by derived canvases.
    pub fn limits(&self) -> ImageLimits {
        self.limits
    }

    /// Borrow the complete row-major RGBA byte buffer.
    pub fn as_rgba(&self) -> &[u8] {
        self.image.as_raw()
    }

    /// Read the pixel at the given integer indices, or return an out-of-bounds error.
    pub fn get_pixel(&self, x: u32, y: u32) -> Result<Color> {
        self.image
            .get_pixel_checked(x, y)
            .map(|p| Color(p.0))
            .ok_or(ImageError::Bounds)
    }

    /// Replace a pixel in place, or return an out-of-bounds error.
    pub fn set_pixel(&mut self, x: u32, y: u32, color: Color) -> Result<()> {
        *self
            .image
            .get_pixel_mut_checked(x, y)
            .ok_or(ImageError::Bounds)? = image::Rgba(color.0);
        Ok(())
    }

    /// Read a fully contained region in row-major order.
    pub fn read_rect(&self, rect: Rect) -> Result<Vec<Color>> {
        rect.check(self.width(), self.height())?;
        Ok((rect.y..rect.y + rect.height)
            .flat_map(|y| {
                (rect.x..rect.x + rect.width).map(move |x| Color(self.image.get_pixel(x, y).0))
            })
            .collect())
    }

    /// Modify each pixel in place, visiting integer coordinates in row-major order.
    pub fn map_pixels(&mut self, mut map: impl FnMut(u32, u32, Color) -> Color) {
        for (x, y, pixel) in self.image.enumerate_pixels_mut() {
            pixel.0 = map(x, y, Color(pixel.0)).0;
        }
    }
}
