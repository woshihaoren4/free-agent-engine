use fae_image::{
    ImageError, Mask, Rect,
    analysis::{
        self, CircleOptions, Connectivity, ContourKind, HarrisOptions, LineOptions, MatchMethod,
        Morphology, StructureElement,
    },
    filter::{self, BorderMode},
};

fn grid(w: u32, h: u32, f: impl Fn(u32, u32) -> u8) -> Mask {
    Mask::from_gray(
        w,
        h,
        (0..w * h).map(|i| f(i % w, i / w)).collect(),
        Default::default(),
    )
    .unwrap()
}

#[test]
fn grayscale_filters_respect_signed_values_and_neighborhood_modes() {
    let gray = grid(3, 1, |x, _| [10, 20, 30][x as usize]);
    let coefficients = [1., 0., -1.];
    assert_eq!(
        filter::convolve(&gray, 3, 1, &coefficients, BorderMode::Constant(0))
            .unwrap()
            .values,
        [20., 20., -20.]
    );
    assert_eq!(
        filter::convolve(&gray, 3, 1, &coefficients, BorderMode::Wrap)
            .unwrap()
            .values,
        [-10., 20., -10.]
    );
    assert_eq!(
        filter::convolve(&gray, 3, 1, &coefficients, BorderMode::Reflect)
            .unwrap()
            .values,
        [0., 20., 0.]
    );
    let gradient = filter::sobel(&gray, BorderMode::Clamp).unwrap();
    assert_eq!(gradient.x.values, [40, 80, 40]);
    assert_eq!(gradient.y.values, [0, 0, 0]);
    assert_eq!(gradient.magnitude.values, [40., 80., 40.]);
    let noisy = grid(3, 1, |x, _| if x == 1 { 255 } else { 7 });
    assert_eq!(
        filter::median(&noisy, 1, 0, BorderMode::Clamp)
            .unwrap()
            .as_bytes(),
        &[7; 3]
    );
    let step = grid(16, 16, |x, _| if x >= 8 { 255 } else { 0 });
    let edges = filter::canny(&step, 40., 100., BorderMode::Clamp).unwrap();
    assert!(edges.get(7, 8).unwrap() == 255 || edges.get(8, 8).unwrap() == 255);
    assert_eq!(edges.get(3, 3).unwrap(), 0);
}

#[test]
fn segments_measures_and_uses_arbitrary_morphology_elements() {
    let gray = grid(3, 2, |x, y| (x * 20 + y * 40) as u8);
    assert_eq!(
        analysis::integral(&gray)
            .unwrap()
            .sum(Rect::new(1, 0, 2, 2))
            .unwrap(),
        200
    );
    let (_, threshold) = analysis::otsu(&grid(4, 1, |x, _| if x < 2 { 10 } else { 220 })).unwrap();
    assert_eq!(threshold.as_bytes(), &[0, 0, 255, 255]);
    assert_eq!(
        analysis::adaptive_mean(&gray, 1).unwrap().as_bytes(),
        &[0, 0, 0, 255, 255, 255]
    );

    let a = grid(3, 3, |x, y| match (x, y) {
        (0, 0) => 255,
        (1, 1) => 1,
        _ => 0,
    });
    let four = analysis::connected_components(&a, Connectivity::Four, 2).unwrap();
    assert_eq!(four.labels.values, [1, 0, 0, 0, 2, 0, 0, 0, 0]);
    assert!(matches!(
        analysis::connected_components(&a, Connectivity::Four, 1),
        Err(ImageError::Limit(_))
    ));
    let eight = analysis::connected_components(&a, Connectivity::Eight, 2).unwrap();
    assert_eq!(eight.components.len(), 1);
    assert_eq!(eight.components[0].area, 2);
    assert_eq!(eight.components[0].bounds, Rect::new(0, 0, 2, 2));
    let d = analysis::euclidean_distance(&a).unwrap();
    assert!((d.values[8] - std::f64::consts::SQRT_2).abs() < 1e-10);
    assert!(
        analysis::euclidean_distance(&grid(1, 1, |_, _| 0))
            .unwrap()
            .values[0]
            .is_infinite()
    );

    let st = StructureElement::from_mask(
        &grid(3, 3, |x, y| if x == 1 || y == 1 { 1 } else { 0 }),
        (1, 1),
    )
    .unwrap();
    let impulse = grid(3, 3, |x, y| if (x, y) == (1, 1) { 255 } else { 0 });
    assert_eq!(
        analysis::morphology(&impulse, Morphology::Dilate, &st)
            .unwrap()
            .as_bytes(),
        &[0, 255, 0, 255, 255, 255, 0, 255, 0]
    );
    assert_eq!(
        analysis::morphology(&impulse, Morphology::Open, &st)
            .unwrap()
            .as_bytes(),
        &[0; 9]
    );
    let row = grid(5, 1, |x, _| if x == 2 { 255 } else { 0 });
    let asymmetric = StructureElement::from_mask(&grid(2, 1, |_, _| 255), (0, 0)).unwrap();
    assert_eq!(
        analysis::morphology(&row, Morphology::Dilate, &asymmetric)
            .unwrap()
            .as_bytes(),
        &[0, 0, 255, 255, 0]
    );
}

#[test]
fn detects_known_lines_and_circle_with_explicit_search_radius() {
    let lines = grid(80, 60, |x, y| if x == 20 || y == 30 { 255 } else { 0 });
    let detected = analysis::hough_lines(
        &lines,
        LineOptions {
            min_votes: 55,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(detected.windows(2).all(|p| p[0].votes >= p[1].votes));
    assert!(
        detected
            .iter()
            .any(|p| p.rho == 20 && p.angle_degrees == 0 && p.votes == 60),
        "{detected:?}"
    );
    assert!(
        detected
            .iter()
            .any(|p| p.rho == 30 && p.angle_degrees == 90 && p.votes == 80),
        "{detected:?}"
    );

    let disc = grid(96, 96, |x, y| {
        if (x as i32 - 40).pow(2) + (y as i32 - 51).pow(2) <= 20 * 20 {
            230
        } else {
            0
        }
    });
    let options = CircleOptions {
        min_radius: 18,
        max_radius: 22,
        min_votes: 8,
        max_results: 5,
        ..Default::default()
    };
    let circles = analysis::hough_circles(&disc, options).unwrap();
    assert!(
        circles.iter().any(|c| (c.center.x - 40.5).abs() <= 2.
            && (c.center.y - 51.5).abs() <= 2.
            && c.radius.abs_diff(20) <= 2),
        "{circles:?}"
    );
    let fixed = analysis::hough_circles(
        &disc,
        CircleOptions {
            min_radius: 20,
            max_radius: 20,
            ..options
        },
    )
    .unwrap();
    assert!(!fixed.is_empty());
    assert!(fixed.iter().all(|c| c.radius == 20));
    assert!(
        analysis::hough_circles(&grid(16, 16, |_, _| 0), options)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn corners_contours_and_template_scores_have_defined_coordinates() {
    let ring = grid(19, 19, |x, y| {
        if (3..=15).contains(&x)
            && (3..=15).contains(&y)
            && !((6..=12).contains(&x) && (6..=12).contains(&y))
        {
            255
        } else {
            0
        }
    });
    let borders = analysis::contours(&ring, 4).unwrap();
    let outer = borders
        .iter()
        .position(|c| c.kind == ContourKind::Outer)
        .unwrap();
    let hole = borders
        .iter()
        .find(|c| c.kind == ContourKind::Hole)
        .unwrap();
    assert_eq!(hole.parent, Some(outer));
    let corners = analysis::harris(&ring, HarrisOptions::default()).unwrap();
    assert!(
        corners
            .iter()
            .any(|p| p.x.abs_diff(3) <= 1 && p.y.abs_diff(3) <= 1)
    );
    assert!(corners.windows(2).all(|p| p[0].score >= p[1].score));

    let template = grid(2, 1, |x, _| [10, 40][x as usize]);
    let image = grid(6, 1, |x, _| [0, 0, 10, 40, 0, 0][x as usize]);
    for method in [
        MatchMethod::SquaredDifference,
        MatchMethod::NormalizedCorrelation,
    ] {
        let matches = analysis::match_template(&image, &template, method, 10).unwrap();
        assert_eq!((matches[0].x, matches[0].y), (2, 0));
        match method {
            MatchMethod::SquaredDifference => assert_eq!(matches[0].score, 0.),
            MatchMethod::NormalizedCorrelation => {
                assert!((matches[0].score - 1.).abs() < 1e-6);
                assert_eq!(matches.len(), 3);
            }
        }
    }
    assert!(matches!(
        analysis::match_template(
            &image,
            &grid(2, 1, |_, _| 3),
            MatchMethod::NormalizedCorrelation,
            10
        ),
        Err(ImageError::Invalid(_))
    ));
}
