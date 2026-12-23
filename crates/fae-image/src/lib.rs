//! Synchronous image editing, analysis, and text previews.
#![deny(missing_docs)]

pub mod analysis;
pub mod canvas;
pub mod codec;
pub mod composite;
pub mod draw;
pub mod edit;
pub mod filter;
pub mod preview;
pub mod selection;

pub use canvas::{Canvas, Color, Point, Rect};
pub use selection::Mask;

/// Error returned by image operations.
#[derive(Debug, thiserror::Error)]
pub enum ImageError {
    /// The format or a format feature is not supported.
    #[error("unsupported image format: {0}")]
    Unsupported(&'static str),
    /// Malformed image data or an encoding failure.
    #[error("image codec: {0}")]
    Codec(String),
    /// A read or write failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The operation received an invalid parameter.
    #[error("invalid image parameter: {0}")]
    Invalid(&'static str),
    /// A pixel or rectangle is outside the canvas.
    #[error("image coordinates out of bounds")]
    Bounds,
    /// Two inputs must have the same dimensions.
    #[error("image dimensions do not match")]
    Dimensions,
    /// An operation would exceed a configured resource limit.
    #[error("image resource limit exceeded: {0}")]
    Limit(&'static str),
}

/// Result of an image operation.
pub type Result<T> = std::result::Result<T, ImageError>;

/// Resource budgets for a single canvas and its operations.
#[derive(Clone, Copy, Debug)]
pub struct ImageLimits {
    /// Maximum encoded input in bytes. Defaults to 64 MiB.
    pub max_input_bytes: usize,
    /// Maximum width or height. Defaults to 8192 pixels.
    pub max_dimension: u32,
    /// Maximum total pixels. Defaults to 16 Mi pixels.
    pub max_pixels: usize,
    /// Maximum estimated working buffer bytes. Defaults to 512 MiB.
    pub max_buffer_bytes: usize,
}

impl Default for ImageLimits {
    fn default() -> Self {
        Self {
            max_input_bytes: 64 << 20,
            max_dimension: 8192,
            max_pixels: 16 << 20,
            max_buffer_bytes: 512 << 20,
        }
    }
}

impl ImageLimits {
    pub(crate) fn bytes(self, len: usize, stride: usize) -> Result<usize> {
        len.checked_mul(stride)
            .filter(|&n| n <= self.max_buffer_bytes && n <= isize::MAX as usize)
            .ok_or(ImageError::Limit("working buffer"))
    }

    pub(crate) fn area(self, w: u32, h: u32, stride: usize) -> Result<usize> {
        if w == 0 || h == 0 {
            return Err(ImageError::Invalid("dimensions must be positive"));
        }
        let area = (w as usize)
            .checked_mul(h as usize)
            .filter(|&n| n <= self.max_pixels && w.max(h) <= self.max_dimension)
            .ok_or(ImageError::Limit("image dimensions or pixel count"))?;
        self.bytes(area, stride)?;
        Ok(area)
    }
}
