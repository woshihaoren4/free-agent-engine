---
name: fae-image
description: Edits and analyzes local images using the fae-image Rust crate. Use for image conversion, drawing, masks, layers, pixel analysis, or text previews. Do not use for OCR or image generation.
---

# FAE Image

## 查看图片
用 `fae img` 查看图片布局，命令只读取本地文件，不启动 FAE 服务。不需要注册工具或改 Agent 配置。

```sh
fae img ./input.png
fae img ./input.png --region 16,20,120,72 --shrink 2
```

也可以用 `fae-image` 的代码查看.

## 编辑图片

编写普通 Rust 程序调用 `fae-image` 修改或分析图片。


编译示例需要 Agent 所在机器能访问 `fae-image` 源码。在 Rust 项目的 `Cargo.toml` 中把 `path` 指到本机仓库：

```toml
[dependencies]
fae-image = { version = "0.1" }
```

## 查询 Rust API

编写代码前，阅读 `fae-image` crate 的 [API 参考](https://github.com/woshihaoren4/free-agent-engine/blob/v2/crates/fae-image/API.md)。如果 Skill 已安装到仓库之外，请打开当前 Rust 项目实际依赖的 `fae-image` crate 根目录下的 `API.md`，确保文档与所用版本一致。按模块、函数名或类型名搜索，确认签名和行为；查询时无需运行 Cargo。

以下示例按内容读取图片，进行等比缩放、裁剪、灰度调整和合成，并导出 PNG。先确认 `input.png` 存在，输出用新路径。

```rust
use std::fs::File;

use fae_image::{Canvas, Color, Rect, codec::{self, EncodeOptions},
    composite::{self, Layer}, edit::{self, Adjustment, ResizeFilter, ResizeMode},
    preview::{self, PreviewOptions}};

fn main() -> fae_image::Result<()> {
    let src = codec::decode(File::open("input.png")?, Default::default())?;
    let resized = edit::resize(&src, 120, 72, ResizeMode::Fit, ResizeFilter::Lanczos3)?;
    let (w, h) = (resized.width(), resized.height());
    let (x, y) = (u32::from(w > 2), u32::from(h > 2));
    let mut image = edit::crop(&resized, Rect::new(x, y, w - 2*x, h - 2*y))?;
    edit::adjust(&mut image, Adjustment::Grayscale, None)?;
    let background = Canvas::new(image.width(), image.height(), Color::WHITE)?;
    let layers = [
        Layer { canvas: &background, options: Default::default() },
        Layer { canvas: &image, options: Default::default() },
    ];
    let output = composite::compose_layers(image.width(), image.height(), &layers, image.limits())?;
    println!("{}", preview::render(&output, &PreviewOptions {
        shrink: 2, samples: vec![(0, 0)], ..Default::default()
    })?);
    codec::encode(&output, EncodeOptions::Png, File::create("output.png")?)
}
```

分层绘制时，运行或改写仓库中的 [可运行 Rust 示例](../../../crates/fae-image/examples/layers.rs)。它把背景、带渐变的变宽笔触和文字放在独立画布中；以闭合路径限制擦除，测量并居中排字，再合成修改后的图层。它也演示如何读取边缘分析返回的线坐标与票数。字体文件由调用者提供；它须含准备绘制的字形。

```sh
cargo run -p fae-image --example layers -- /path/to/font.ttf ./output.png
fae img ./output.png --shrink 3
fae img ./output.png --region 40,30,40,34
```

编辑前后分别预览，比较布局和局部变化。通常省略 `--shrink`，让 CLI 按整图或选区的比例自动缩略。`--region` 使用原图坐标，从左上 `(0, 0)` 开始；要指定分块大小时，用 `--shrink N` 把相邻的 `N×N` 像素汇成一个字符，保留边缘残块。显式指定后若超限，增大 `N` 或缩小区域。需确认精确的 RGBA 时，在 `PreviewOptions.samples` 指定原图坐标。遇到文字识别或物体识别请求时，使用上层多模态能力。
