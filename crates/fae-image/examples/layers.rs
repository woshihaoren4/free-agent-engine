use std::{env, fs, io};

use fae_image::{
    Canvas, Color, Mask, Point, Rect,
    analysis::{self, LineOptions},
    codec::{self, EncodeOptions},
    composite::{self, Layer},
    draw::{self, Alignment, BrushStroke, Cap, DrawOptions, Join, Paint, TextOptions},
    edit::{self, Adjustment, ResizeFilter, ResizeMode},
    filter::{self, BorderMode},
    selection::{FillRule, PathCommand},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    let [font_path, output, background @ ..] = args.as_slice() else {
        return Err(io::Error::other("usage: layers FONT OUTPUT.png [BACKGROUND_IMAGE]").into());
    };
    if background.len() > 1 {
        return Err(io::Error::other("expected at most one background image").into());
    }
    let font = fs::read(font_path)?;
    let (width, height) = (120, 72);
    let mut background = if let [path] = background {
        let source = codec::decode(fs::File::open(path)?, Default::default())?;
        let resized = edit::resize(
            &source,
            width + 8,
            height + 8,
            ResizeMode::Stretch,
            ResizeFilter::Lanczos3,
        )?;
        edit::crop(&resized, Rect::new(4, 4, width, height))?
    } else {
        Canvas::new(width, height, Color([232, 245, 252, 255]))?
    };
    edit::adjust(&mut background, Adjustment::Brightness(-10), None)?;

    let limits = background.limits();
    let mut ink = Canvas::new(width, height, Color::TRANSPARENT)?;
    let start = Point::new(12., 47.);
    let end = Point::new(111., 37.);
    draw::draw_stroke(
        &mut ink,
        BrushStroke::Variable {
            points: &[(start, 3.), (Point::new(46., 50.), 11.), (end, 18.)],
            cap: Cap::Round,
            join: Join::Round,
        },
        Paint::Linear {
            start,
            end,
            colors: [Color([20, 45, 235, 255]), Color([200, 30, 80, 255])],
        },
        Default::default(),
    )?;

    let mut title = Canvas::new(width, height, Color::TRANSPARENT)?;
    let text = "AV 中文";
    let layout = TextOptions {
        size: 21.,
        max_width: Some(width as f32),
        alignment: Alignment::Center,
        ..Default::default()
    };
    let measured = draw::measure_text(text, &font, layout, limits)?;
    draw::draw_text(
        &mut title,
        (0, 8),
        text,
        &font,
        layout,
        Color::BLACK,
        Default::default(),
    )?;
    eprintln!(
        "Text baselines: {:?}; ink: {:?}",
        measured.baselines, measured.ink
    );

    let compose = |ink: &Canvas| {
        composite::compose_layers(
            width,
            height,
            &[
                Layer {
                    canvas: &background,
                    options: Default::default(),
                },
                Layer {
                    canvas: ink,
                    options: Default::default(),
                },
                Layer {
                    canvas: &title,
                    options: Default::default(),
                },
            ],
            limits,
        )
    };
    let before = compose(&ink)?;
    let selection = Mask::path(
        width,
        height,
        &[
            PathCommand::MoveTo(Point::new(54.5, 34.)),
            PathCommand::LineTo(Point::new(76., 39.)),
            PathCommand::LineTo(Point::new(68., 65.)),
            PathCommand::LineTo(Point::new(54., 60.)),
            PathCommand::Close,
        ],
        FillRule::EvenOdd,
        limits,
    )?;
    let scratch_from = Point::new(54., 39.);
    let scratch_to = Point::new(69., 58.);
    draw::erase_stroke(
        &mut ink,
        BrushStroke::Polyline(
            &[scratch_from, scratch_to],
            draw::StrokeStyle {
                width: 13.,
                ..Default::default()
            },
        ),
        DrawOptions {
            mask: Some(&selection),
            ..Default::default()
        },
    )?;
    let final_image = compose(&ink)?;
    assert_ne!(before.as_rgba(), final_image.as_rgba());
    let edges = filter::canny(&Mask::from_luma(&final_image)?, 40., 80., BorderMode::Clamp)?;
    let lines = analysis::hough_lines(
        &edges,
        LineOptions {
            max_results: 3,
            ..Default::default()
        },
    )?;
    eprintln!("Line candidates: {lines:?}");
    codec::encode(&final_image, EncodeOptions::Png, fs::File::create(output)?)?;
    Ok(())
}
