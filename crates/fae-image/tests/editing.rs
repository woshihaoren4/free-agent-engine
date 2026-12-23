use fae_image::{
    Canvas, Color, ImageError, ImageLimits, Mask, Point, Rect,
    composite::{self, BlendMode, Layer, OverlayOptions},
    draw::{
        self, Alignment, BrushStroke, Cap, DrawOptions, Join, Paint, Shape, ShapeStyle,
        StrokeStyle, TextOptions,
    },
    edit::{self, Adjustment, Interpolation, Matrix, ResizeFilter, ResizeMode, TransformOptions},
    filter::{self, BorderMode},
    selection::{FillRule, PathCommand},
};

#[test]
fn resize_blur_and_transform_keep_hidden_color_out_of_edges() {
    let hidden_blue = Color([0, 0, 255, 0]);
    let red = Color([255, 0, 0, 255]);
    let mut image = Canvas::new(2, 1, hidden_blue).unwrap();
    image.set_pixel(0, 0, red).unwrap();
    for filter in [
        ResizeFilter::Triangle,
        ResizeFilter::CatmullRom,
        ResizeFilter::Gaussian,
        ResizeFilter::Lanczos3,
    ] {
        let scaled = edit::resize(&image, 3, 3, ResizeMode::Fit, filter).unwrap();
        assert_eq!((scaled.width(), scaled.height()), (3, 2));
        assert_eq!(scaled.get_pixel(1, 0).unwrap(), Color([255, 0, 0, 128]));
    }
    let blurred = filter::gaussian_blur(&image, 1., BorderMode::Clamp, None).unwrap();
    let Color([r, g, b, a]) = blurred.get_pixel(1, 0).unwrap();
    assert_eq!([r, g, b], [255, 0, 0]);
    assert!((1..255).contains(&a));

    let options = TransformOptions {
        size: (2, 1),
        interpolation: Interpolation::Bilinear,
        fill: Color::TRANSPARENT,
    };
    let translated =
        edit::transform(&image, Matrix::Affine([1., 0., 0.5, 0., 1., 0.]), options).unwrap();
    assert_eq!(translated.get_pixel(1, 0).unwrap(), Color([255, 0, 0, 128]));
    assert_eq!(translated.get_pixel(0, 0).unwrap(), Color([255, 0, 0, 128]));
    let identity = Matrix::Projective([2., 0., 0., 0., 2., 0., 0., 0., 2.]);
    let nearest = TransformOptions {
        interpolation: Interpolation::Nearest,
        ..options
    };
    assert_eq!(
        edit::transform(&image, identity, nearest)
            .unwrap()
            .as_rgba(),
        image.as_rgba()
    );
    assert!(matches!(
        edit::transform(&image, Matrix::Projective([0.; 9]), nearest),
        Err(ImageError::Invalid(_))
    ));
    let mut wide = Canvas::new(4, 1, Color::WHITE).unwrap();
    wide.set_pixel(2, 0, red).unwrap();
    let perspective = edit::transform(
        &wide,
        Matrix::Projective([1., 0., 0., 0., 1., 0., 0.25, 0., 1.]),
        TransformOptions {
            size: (3, 1),
            ..nearest
        },
    )
    .unwrap();
    assert_eq!(perspective.get_pixel(1, 0).unwrap(), red);
    assert_eq!(perspective.get_pixel(2, 0).unwrap(), Color::TRANSPARENT);
    let rotated = edit::rotate_quarter(&image, 1);
    assert_eq!((rotated.width(), rotated.height()), (1, 2));
    assert_eq!(rotated.get_pixel(0, 1).unwrap(), hidden_blue);
    assert!(matches!(
        edit::crop(&image, Rect::new(1, 0, 2, 1)),
        Err(ImageError::Bounds)
    ));
}

#[test]
fn layers_preserve_sources_and_use_source_local_mask() {
    let mut top = Canvas::new(2, 1, Color([255, 0, 0, 128])).unwrap();
    let mut bottom = Canvas::new(2, 1, Color::WHITE).unwrap();
    bottom.set_pixel(1, 0, Color::BLACK).unwrap();
    let mask = Mask::from_gray(2, 1, vec![0, 255], Default::default()).unwrap();
    let options = OverlayOptions {
        offset: (-1, 0),
        mask: Some(&mask),
        ..Default::default()
    };
    let compose = |top: &Canvas| {
        composite::compose_layers(
            2,
            1,
            &[
                Layer {
                    canvas: &bottom,
                    options: Default::default(),
                },
                Layer {
                    canvas: top,
                    options,
                },
            ],
            Default::default(),
        )
        .unwrap()
    };
    let composed = compose(&top);
    assert_eq!(
        composed.get_pixel(0, 0).unwrap(),
        Color([255, 127, 127, 255])
    );
    assert_eq!(composed.get_pixel(1, 0).unwrap(), Color::BLACK);
    assert_eq!(top.get_pixel(1, 0).unwrap(), Color([255, 0, 0, 128]));
    assert_eq!(bottom.get_pixel(0, 0).unwrap(), Color::WHITE);
    edit::adjust(&mut top, Adjustment::Hue(120.), Some(&mask)).unwrap();
    let updated = compose(&top);
    assert_eq!(
        updated.get_pixel(0, 0).unwrap(),
        Color([127, 255, 127, 255])
    );

    let src = Canvas::new(1, 1, Color([128, 192, 64, 255])).unwrap();
    let mut dst = Canvas::new(1, 1, Color([128, 64, 192, 255])).unwrap();
    composite::overlay(
        &mut dst,
        &src,
        OverlayOptions {
            blend: BlendMode::Multiply,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(dst.get_pixel(0, 0).unwrap(), Color([64, 48, 48, 255]));
}

fn rect_path(x0: f32, y0: f32, x1: f32, y1: f32) -> [PathCommand; 5] {
    [
        PathCommand::MoveTo(Point::new(x0, y0)),
        PathCommand::LineTo(Point::new(x1, y0)),
        PathCommand::LineTo(Point::new(x1, y1)),
        PathCommand::LineTo(Point::new(x0, y1)),
        PathCommand::Close,
    ]
}

#[test]
fn erase_respects_antialiasing_and_hole_fill_rules() {
    let path = [rect_path(1.5, 1.5, 11.5, 11.5), rect_path(4., 4., 9., 9.)].concat();
    let mut image = Canvas::new(13, 13, Color::WHITE).unwrap();
    let hole = Mask::path(13, 13, &path, FillRule::EvenOdd, image.limits()).unwrap();
    let filled = Mask::path(13, 13, &path, FillRule::NonZero, image.limits()).unwrap();
    assert_eq!(hole.get(6, 6).unwrap(), 0);
    assert_eq!(filled.get(6, 6).unwrap(), 255);
    let coverage = hole.get(1, 3).unwrap();
    assert!((1..255).contains(&coverage));
    let brush = BrushStroke::Polyline(
        &[Point::new(0., 6.5), Point::new(13., 6.5)],
        StrokeStyle {
            width: 13.,
            ..Default::default()
        },
    );
    draw::erase_stroke(
        &mut image,
        brush,
        DrawOptions {
            mask: Some(&hole),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(image.get_pixel(6, 6).unwrap(), Color::WHITE);
    assert_eq!(image.get_pixel(3, 3).unwrap(), Color::TRANSPARENT);
    assert_eq!(
        image.get_pixel(1, 3).unwrap(),
        Color([255, 255, 255, 255 - coverage])
    );
    assert_eq!(image.get_pixel(0, 0).unwrap(), Color::WHITE);

    let soft = Mask::rectangle(13, 13, Rect::new(4, 4, 5, 5), image.limits())
        .unwrap()
        .feather(1.)
        .unwrap();
    assert!((1..255).contains(&soft.get(3, 6).unwrap()));
    assert_eq!(soft.get(0, 0).unwrap(), 0);
}

#[test]
fn variable_width_and_premultiplied_gradient_draw_without_seams() {
    let mut image = Canvas::new(48, 32, Color::TRANSPARENT).unwrap();
    let start = Point::new(4., 16.);
    let end = Point::new(44., 16.);
    draw::draw_stroke(
        &mut image,
        BrushStroke::Variable {
            points: &[(start, 2.), (end, 16.)],
            cap: Cap::Round,
            join: Join::Round,
        },
        Paint::Linear {
            start,
            end,
            colors: [Color([0, 0, 255, 0]), Color([255, 0, 0, 255])],
        },
        Default::default(),
    )
    .unwrap();
    assert_eq!(image.get_pixel(8, 10).unwrap(), Color::TRANSPARENT);
    assert!(image.get_pixel(40, 10).unwrap().0[3] > 200);
    for x in 8..44 {
        let [r, g, b, a] = image.get_pixel(x, 16).unwrap().0;
        assert_eq!([r, g, b], [255, 0, 0]);
        let expected = ((x as f32 + 0.5 - 4.) * 255. / 40.).round() as u8;
        assert!(a.abs_diff(expected) <= 1, "pixel {x}: {a} vs {expected}");
    }
    let before = image.as_rgba().to_vec();
    let error = draw::draw_shape(
        &mut image,
        Shape::Circle(Point::new(8., 8.), 8.),
        ShapeStyle {
            fill: Some(Paint::Solid(Color::WHITE)),
            stroke: Some((
                StrokeStyle {
                    width: f32::NAN,
                    ..Default::default()
                },
                Paint::Solid(Color::BLACK),
            )),
        },
        Default::default(),
    );
    assert!(matches!(error, Err(ImageError::Invalid(_))));
    assert_eq!(image.as_rgba(), before);
}

#[test]
fn measured_bilingual_ink_matches_drawn_pixel_bounds_and_wraps() {
    let font = include_bytes!("fixtures/layout.ttf");
    let options = TextOptions {
        max_width: Some(80.),
        alignment: Alignment::Center,
        size: 25.,
        ..Default::default()
    };
    let mut image = Canvas::new(100, 120, Color::TRANSPARENT).unwrap();
    let text = "AV\r\n中文";
    let measured = draw::measure_text(text, font, options, image.limits()).unwrap();
    let (ox, oy) = (10, 7);
    let drawn = draw::draw_text(
        &mut image,
        (ox, oy),
        text,
        font,
        options,
        Color::WHITE,
        Default::default(),
    )
    .unwrap();
    assert_eq!(drawn.ink, measured.ink);
    assert_eq!(drawn.baselines, measured.baselines);
    assert_eq!(measured.baselines.len(), 2);
    let ink = measured.ink.unwrap();
    let (mut left, mut top, mut right, mut bottom) = (i32::MAX, i32::MAX, 0, 0);
    image.map_pixels(|x, y, pixel| {
        if pixel.0[3] > 0 {
            left = left.min(x as i32);
            top = top.min(y as i32);
            right = right.max(x as i32 + 1);
            bottom = bottom.max(y as i32 + 1);
        }
        pixel
    });
    assert_eq!(
        (left - ox, top - oy, right - ox, bottom - oy),
        (ink.left, ink.top, ink.right, ink.bottom)
    );
    assert!(ink.left > 20 && ink.right < 60);
    let wrap = TextOptions {
        max_width: Some(16.),
        ..options
    };
    assert_eq!(
        draw::measure_text("中文AV", font, wrap, image.limits())
            .unwrap()
            .baselines
            .len(),
        4
    );
    let wrap = TextOptions {
        max_width: Some(32.),
        ..options
    };
    let automatic = draw::measure_text("AV AV", font, wrap, image.limits()).unwrap();
    let explicit = draw::measure_text("AV\nAV", font, wrap, image.limits()).unwrap();
    assert_eq!(automatic.baselines, explicit.baselines);
    assert_eq!(automatic.ink, explicit.ink);
    assert!(matches!(
        draw::measure_text("X", font, options, image.limits()),
        Err(ImageError::Invalid(_))
    ));
}

#[test]
fn budgets_and_bounds_are_checked_before_allocating_or_editing() {
    let limits = ImageLimits {
        max_pixels: 16,
        max_buffer_bytes: 64,
        ..Default::default()
    };
    let mut image = Canvas::with_limits(4, 4, Color::BLACK, limits).unwrap();
    assert!(matches!(
        Canvas::with_limits(5, 5, Color::BLACK, limits),
        Err(ImageError::Limit(_))
    ));
    assert!(matches!(
        image.set_pixel(4, 0, Color::WHITE),
        Err(ImageError::Bounds)
    ));
    let incompatible = Mask::from_gray(1, 1, vec![255], Default::default()).unwrap();
    assert!(matches!(
        edit::adjust(&mut image, Adjustment::Brightness(20), Some(&incompatible)),
        Err(ImageError::Dimensions)
    ));
    assert_eq!(image.get_pixel(0, 0).unwrap(), Color::BLACK);
    assert!(matches!(
        filter::gaussian_blur(&image, 2., BorderMode::Clamp, None),
        Err(ImageError::Limit(_))
    ));
}
