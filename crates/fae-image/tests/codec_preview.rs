use fae_image::{
    Canvas, Color, ImageError, ImageLimits, Rect,
    codec::{self, EncodeOptions, ImageFormat},
    preview::{self, PreviewOptions},
};

#[test]
fn round_trips_all_five_formats() {
    let mut image = Canvas::new(8, 8, Color([100, 140, 180, 255])).unwrap();
    let mut bytes = Vec::new();
    let mut encode = |format, options, source: &Canvas| {
        bytes.clear();
        codec::encode(source, options, &mut bytes).unwrap();
        let info = codec::inspect(&bytes[..], ImageLimits::default()).unwrap();
        assert_eq!((info.format, info.width, info.height), (format, 8, 8));
        codec::decode(&bytes[..], ImageLimits::default()).unwrap()
    };
    let jpeg = encode(
        ImageFormat::Jpeg,
        EncodeOptions::Jpeg {
            quality: 90,
            background: None,
        },
        &image,
    );
    let p = jpeg.get_pixel(4, 4).unwrap();
    assert!(
        p.0.into_iter()
            .zip([100, 140, 180, 255])
            .all(|(a, b)| a.abs_diff(b) <= 4)
    );

    image.set_pixel(0, 0, Color([47, 52, 81, 91])).unwrap();
    for (format, options) in [
        (ImageFormat::Png, EncodeOptions::Png),
        (ImageFormat::WebP, EncodeOptions::WebP),
        (ImageFormat::Bmp, EncodeOptions::Bmp),
    ] {
        let decoded = encode(format, options, &image);
        assert_eq!(decoded.as_rgba(), image.as_rgba(), "{format:?}");
    }
    let gif = encode(ImageFormat::Gif, EncodeOptions::Gif, &image);
    assert_eq!(gif.get_pixel(0, 0).unwrap().0[3], 0);
    assert_eq!(gif.get_pixel(1, 0).unwrap(), image.get_pixel(1, 0).unwrap());
}

#[test]
fn jpeg_requires_and_applies_matte() {
    let image = Canvas::new(16, 16, Color([255, 0, 0, 64])).unwrap();
    assert!(matches!(
        codec::encode(
            &image,
            EncodeOptions::Jpeg {
                quality: 90,
                background: None
            },
            Vec::new()
        ),
        Err(ImageError::Invalid(_))
    ));
    let mut bytes = Vec::new();
    codec::encode(
        &image,
        EncodeOptions::Jpeg {
            quality: 98,
            background: Some(Color::WHITE),
        },
        &mut bytes,
    )
    .unwrap();
    let p = codec::decode(bytes.as_slice(), Default::default())
        .unwrap()
        .get_pixel(0, 0)
        .unwrap();
    assert!(
        p.0.into_iter()
            .zip([255, 191, 191, 255])
            .all(|(a, b)| a.abs_diff(b) <= 4)
    );
}

#[test]
fn rejects_animations_and_limited_inputs() {
    let mut gif = Vec::new();
    {
        let mut encoder = gif::Encoder::new(&mut gif, 1, 1, &[0, 0, 0, 255, 255, 255]).unwrap();
        for color in [0u8, 1] {
            let frame = gif::Frame {
                width: 1,
                height: 1,
                buffer: std::borrow::Cow::Owned(vec![color]),
                ..Default::default()
            };
            encoder.write_frame(&frame).unwrap();
        }
    }
    for data in [
        gif.as_slice(),
        include_bytes!("fixtures/animated.webp").as_slice(),
    ] {
        assert!(matches!(
            codec::inspect(data, Default::default()),
            Err(ImageError::Unsupported(_))
        ));
        assert!(matches!(
            codec::decode(data, Default::default()),
            Err(ImageError::Unsupported(_))
        ));
    }
    let mut bytes = Vec::new();
    codec::encode(
        &Canvas::new(8, 8, Color::WHITE).unwrap(),
        EncodeOptions::Png,
        &mut bytes,
    )
    .unwrap();
    for limits in [
        ImageLimits {
            max_input_bytes: bytes.len() - 1,
            ..Default::default()
        },
        ImageLimits {
            max_dimension: 7,
            ..Default::default()
        },
        ImageLimits {
            max_pixels: 63,
            ..Default::default()
        },
        ImageLimits {
            max_buffer_bytes: 300,
            ..Default::default()
        },
    ] {
        assert!(matches!(
            codec::decode(bytes.as_slice(), limits),
            Err(ImageError::Limit(_))
        ));
    }
}

#[test]
fn preview_uses_exact_blocks_region_origin_and_partial_edges() {
    let mut image = Canvas::new(6, 4, Color::BLACK).unwrap();
    for (x, y) in [(0, 0), (1, 1), (2, 1), (3, 1), (4, 2), (5, 3)] {
        image.set_pixel(x, y, Color::WHITE).unwrap();
    }
    let view = |n| {
        preview::render(
            &image,
            &PreviewOptions {
                region: Some(Rect::new(1, 1, 5, 3)),
                shrink: n,
                ..Default::default()
            },
        )
        .unwrap()
    };
    assert!(view(1).ends_with("@@@..\n...@.\n....@\n"));
    assert!(view(2).ends_with("++.\n..@\n"));
    assert!(view(3).ends_with("==\n"));
    assert!(matches!(
        preview::render(
            &image,
            &PreviewOptions {
                shrink: 0,
                ..Default::default()
            }
        ),
        Err(ImageError::Invalid(_))
    ));
    for opts in [
        PreviewOptions {
            max_columns: 4,
            ..Default::default()
        },
        PreviewOptions {
            max_rows: 3,
            ..Default::default()
        },
        PreviewOptions {
            max_bytes: 20,
            ..Default::default()
        },
    ] {
        let error = preview::render(&image, &opts).unwrap_err();
        assert!(error.to_string().contains("increase --shrink"));
    }
}

#[test]
fn transparent_blocks_use_markers_and_samples_keep_straight_rgba() {
    let mut image = Canvas::new(2, 2, Color([123, 10, 155, 0])).unwrap();
    image.set_pixel(1, 1, Color::BLACK).unwrap();
    let opts = PreviewOptions {
        coverage: true,
        colors: 1,
        samples: vec![(0, 0)],
        ..Default::default()
    };
    let text = preview::render(&image, &opts).unwrap();
    assert!(text.contains("??\n?.\n"));
    assert!(text.contains("Alpha coverage: 25.00%"));
    assert!(text.contains("Color: [0, 0, 0, 0] × 3"));
    assert!(text.contains("Pixel (0, 0): [123, 10, 155, 0]"));
    assert!(
        preview::render(&image, &PreviewOptions { shrink: 2, ..opts })
            .unwrap()
            .contains("\n#\n")
    );
}
