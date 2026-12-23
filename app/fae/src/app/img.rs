use std::{
    fs::File,
    io::{self, Write},
};

use anyhow::Context;
use fae_image::{
    ImageError, Rect, codec,
    preview::{self, PreviewOptions},
};

use super::args::ImgArgs;

const MAX_PREVIEW_CELLS: u64 = 12_800;

pub(super) fn parse_region(value: &str) -> Result<Rect, &'static str> {
    let invalid = "expected X,Y,WIDTH,HEIGHT as unsigned integers with positive WIDTH and HEIGHT";
    let mut parts = value.split(',');
    let mut next = || {
        parts
            .next()
            .and_then(|p| p.parse::<u32>().ok())
            .ok_or(invalid)
    };
    let (x, y, w, h) = (next()?, next()?, next()?, next()?);
    if parts.next().is_some() || w == 0 || h == 0 {
        return Err(invalid);
    }
    Ok(Rect::new(x, y, w, h))
}

pub(super) fn run(args: ImgArgs) -> anyhow::Result<()> {
    let file = File::open(&args.path).with_context(|| format!("open {}", args.path.display()))?;
    let image = codec::decode(file, Default::default())
        .with_context(|| format!("decode {}", args.path.display()))?;
    let region = args
        .region
        .unwrap_or(Rect::new(0, 0, image.width(), image.height()));
    if u64::from(region.x) + u64::from(region.width) > u64::from(image.width())
        || u64::from(region.y) + u64::from(region.height) > u64::from(image.height())
    {
        return Err(ImageError::Bounds.into());
    }
    let cells = |n| u64::from(region.width.div_ceil(n)) * u64::from(region.height.div_ceil(n));
    let shrink = if let Some(n) = args.shrink {
        if cells(n) > MAX_PREVIEW_CELLS {
            return Err(ImageError::Limit(
                "preview output; increase --shrink or select a smaller --region",
            )
            .into());
        }
        n
    } else {
        // Use the same block size on both axes and keep as much detail as the budget allows.
        let mut n = 1;
        while cells(n) > MAX_PREVIEW_CELLS {
            n += 1;
        }
        n
    };
    let text = preview::render(
        &image,
        &PreviewOptions {
            region: Some(region),
            shrink,
            max_columns: region.width,
            max_rows: region.height,
            ..Default::default()
        },
    )?;
    io::stdout().lock().write_all(text.as_bytes())?;
    Ok(())
}
