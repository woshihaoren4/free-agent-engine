//! Content-based inspection and bounded decoding, with explicit output formats.

use std::io::{Cursor, Read, Write};

use image::{
    ImageDecoder, ImageEncoder,
    codecs::{bmp, gif as image_gif, jpeg, png, webp},
};

use crate::{Canvas, Color, ImageError, ImageLimits, Result};

/// Static image formats accepted by the crate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageFormat {
    /// Portable Network Graphics.
    Png,
    /// Joint Photographic Experts Group format.
    Jpeg,
    /// WebP (lossless when encoding).
    WebP,
    /// Windows bitmap.
    Bmp,
    /// Single-frame GIF with indexed color.
    Gif,
}

/// Image header information, before any orientation correction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageInfo {
    /// Detected format.
    pub format: ImageFormat,
    /// Stored width in pixels.
    pub width: u32,
    /// Stored height in pixels.
    pub height: u32,
}

/// Pick an output codec and its format-specific settings.
#[derive(Clone, Copy, Debug)]
pub enum EncodeOptions {
    /// Lossless PNG with RGBA.
    Png,
    /// JPEG with a quality of 1–100 and an optional opaque sRGB matte.
    Jpeg {
        /// Larger values generally preserve more detail.
        quality: u8,
        /// Required if any source pixel is not opaque.
        background: Option<Color>,
    },
    /// Lossless WebP with RGBA.
    WebP,
    /// BMP with RGBA.
    Bmp,
    /// Static GIF; quantizes RGB and uses binary transparency (`alpha < 128`).
    Gif,
}

fn codec_error(e: image::ImageError) -> ImageError {
    match e {
        image::ImageError::IoError(e) => ImageError::Io(e),
        image::ImageError::Limits(_) => ImageError::Limit("decoder allocation or dimensions"),
        image::ImageError::Unsupported(_) => ImageError::Unsupported("codec feature"),
        _ => ImageError::Codec(e.to_string()),
    }
}

fn input(reader: impl Read, limits: ImageLimits) -> Result<Vec<u8>> {
    let max = limits.max_input_bytes.min(limits.max_buffer_bytes);
    let mut data = Vec::new();
    reader
        .take((max as u64).saturating_add(1))
        .read_to_end(&mut data)?;
    if data.len() > max {
        return Err(ImageError::Limit("encoded input bytes"));
    }
    Ok(data)
}

fn decoder(data: &[u8], limits: ImageLimits) -> Result<(ImageInfo, Box<dyn ImageDecoder + '_>)> {
    let cursor = Cursor::new(data);
    let mut cap = image::Limits::default();
    cap.max_image_width = Some(limits.max_dimension);
    cap.max_image_height = Some(limits.max_dimension);
    cap.max_alloc = Some((limits.max_buffer_bytes - data.len()) as u64);
    let (format, mut decoder): (_, Box<dyn ImageDecoder>) = match image::guess_format(data) {
        Ok(image::ImageFormat::Png) => (
            ImageFormat::Png,
            Box::new(png::PngDecoder::with_limits(cursor, cap.clone()).map_err(codec_error)?),
        ),
        Ok(image::ImageFormat::Jpeg) => {
            // The JPEG decoder keeps a copy of the encoded stream.
            let encoded = limits.bytes(data.len(), 2)?;
            cap.max_alloc = Some((limits.max_buffer_bytes - encoded) as u64);
            (
                ImageFormat::Jpeg,
                Box::new(jpeg::JpegDecoder::new(cursor).map_err(codec_error)?),
            )
        }
        Ok(image::ImageFormat::Bmp) => (
            ImageFormat::Bmp,
            Box::new(bmp::BmpDecoder::new(cursor).map_err(codec_error)?),
        ),
        Ok(image::ImageFormat::WebP) => {
            let d = webp::WebPDecoder::new(cursor).map_err(codec_error)?;
            if d.has_animation() {
                return Err(ImageError::Unsupported("animated WebP"));
            }
            (ImageFormat::WebP, Box::new(d))
        }
        Ok(image::ImageFormat::Gif) => {
            let mut options = gif::DecodeOptions::new();
            options.skip_frame_decoding(true);
            options.check_frame_consistency(true);
            let error = |e: gif::DecodingError| ImageError::Codec(e.to_string());
            let mut scan = options.read_info(cursor.clone()).map_err(error)?;
            limits.area(scan.width().into(), scan.height().into(), 4)?;
            if scan.next_frame_info().map_err(error)?.is_none() {
                return Err(ImageError::Codec("GIF has no image frame".into()));
            }
            if scan.next_frame_info().map_err(error)?.is_some() {
                return Err(ImageError::Unsupported("animated GIF"));
            }
            (
                ImageFormat::Gif,
                Box::new(image_gif::GifDecoder::new(cursor).map_err(codec_error)?),
            )
        }
        _ => {
            return Err(ImageError::Unsupported(
                "expected PNG, JPEG, WebP, BMP, or GIF",
            ));
        }
    };
    let (width, height) = decoder.dimensions();
    limits.area(width, height, 4)?;
    decoder.set_limits(cap).map_err(codec_error)?;
    Ok((
        ImageInfo {
            format,
            width,
            height,
        },
        decoder,
    ))
}

/// Identify a static image by content and read its stored dimensions without
/// decoding pixels. The stream is consumed up to the configured input limit.
pub fn inspect(reader: impl Read, limits: ImageLimits) -> Result<ImageInfo> {
    let data = input(reader, limits)?;
    Ok(decoder(&data, limits)?.0)
}

/// Decode a static image into straight RGBA8, interpreting RGB as sRGB.
/// EXIF orientation is ignored; pixels are returned in stored order.
/// ICC and other metadata are not applied or retained. PNG uses the default
/// image, including when the file also contains APNG frames.
///
/// ```
/// use fae_image::{Canvas, Color, codec::{self, EncodeOptions}};
/// let mut data = Vec::new();
/// codec::encode(&Canvas::new(1, 1, Color::WHITE)?, EncodeOptions::Png, &mut data)?;
/// assert_eq!(codec::decode(data.as_slice(), Default::default())?.get_pixel(0, 0)?, Color::WHITE);
/// # Ok::<(), fae_image::ImageError>(())
/// ```
pub fn decode(reader: impl Read, limits: ImageLimits) -> Result<Canvas> {
    let data = input(reader, limits)?;
    let (info, decoder) = decoder(&data, limits)?;
    let area = limits.area(info.width, info.height, 4)?;
    let decoded =
        usize::try_from(decoder.total_bytes()).map_err(|_| ImageError::Limit("decoded image"))?;
    let encoded = limits.bytes(
        data.len(),
        if info.format == ImageFormat::Jpeg {
            2
        } else {
            1
        },
    )?;
    let conversion = if decoder.color_type() == image::ColorType::Rgba8 {
        0
    } else {
        area * 4
    };
    let buffers = decoded
        .checked_add(conversion)
        .and_then(|n| n.checked_add(encoded))
        .ok_or(ImageError::Limit("decoder working buffers"))?;
    limits.bytes(buffers, 1)?;
    let image = image::DynamicImage::from_decoder(decoder)
        .map_err(codec_error)?
        .into_rgba8();
    Ok(Canvas { image, limits })
}

/// Encode a canvas to a caller-owned writer. JPEG rejects transparent input
/// without an opaque matte; GIF reduces color and transparency to its palette.
pub fn encode(canvas: &Canvas, options: EncodeOptions, writer: impl Write) -> Result<()> {
    let (w, h) = (canvas.width(), canvas.height());
    let data = canvas.as_rgba();
    let rgba = image::ExtendedColorType::Rgba8;
    match options {
        EncodeOptions::Png => png::PngEncoder::new(writer).write_image(data, w, h, rgba),
        EncodeOptions::WebP => {
            canvas.limits().area(w, h, 20)?;
            webp::WebPEncoder::new_lossless(writer).encode(data, w, h, rgba)
        }
        EncodeOptions::Bmp => bmp::BmpEncoder::new(&mut { writer }).encode(data, w, h, rgba),
        EncodeOptions::Gif => {
            canvas.limits().area(w, h, 8)?;
            let (w, h) = (
                u16::try_from(w).map_err(|_| ImageError::Limit("GIF width"))?,
                u16::try_from(h).map_err(|_| ImageError::Limit("GIF height"))?,
            );
            let mut rgba = canvas.as_rgba().to_vec();
            for p in rgba.chunks_exact_mut(4) {
                p[3] = if p[3] < 128 { 0 } else { 255 };
            }
            let frame = gif::Frame::from_rgba_speed(w, h, &mut rgba, 10);
            let mut encoder = gif::Encoder::new(writer, w, h, &[]).map_err(gif_error)?;
            encoder.write_frame(&frame).map_err(gif_error)?;
            encoder.into_inner().map_err(gif_error)?;
            return Ok(());
        }
        EncodeOptions::Jpeg {
            quality,
            background,
        } => {
            if !(1..=100).contains(&quality) || background.is_some_and(|c| c.0[3] != 255) {
                return Err(ImageError::Invalid(
                    "JPEG quality must be 1–100 and matte must be opaque",
                ));
            }
            if background.is_none() && data.chunks_exact(4).any(|p| p[3] != 255) {
                return Err(ImageError::Invalid(
                    "JPEG requires a matte for transparent pixels",
                ));
            }
            canvas.limits().area(w, h, 3)?;
            let bg = background.unwrap_or(Color::BLACK).0;
            let mut rgb = Vec::with_capacity(data.len() / 4 * 3);
            for p in data.chunks_exact(4) {
                let a = u32::from(p[3]);
                rgb.extend((0..3).map(|i| {
                    ((u32::from(p[i]) * a + u32::from(bg[i]) * (255 - a) + 127) / 255) as u8
                }));
            }
            jpeg::JpegEncoder::new_with_quality(writer, quality).encode(
                &rgb,
                w,
                h,
                image::ExtendedColorType::Rgb8,
            )
        }
    }
    .map_err(codec_error)
}

fn gif_error(e: gif::EncodingError) -> ImageError {
    match e {
        gif::EncodingError::Io(e) => ImageError::Io(e),
        _ => ImageError::Codec(e.to_string()),
    }
}
