use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

use fae_image::{
    Canvas, Color,
    codec::{self, EncodeOptions},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("fae-img-{}", wd_tools::uuid::v4()));
        fs::create_dir(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }

    fn run(&self, args: &[&str]) -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_fae"))
            .current_dir(&self.0)
            .arg("--fae-home")
            .arg(self.0.join("unused-home"))
            .args(args)
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENAI_BASE_URL")
            .output()
            .unwrap();
        assert!(!self.0.join("unused-home").exists());
        output
    }

    fn png(&self, name: &str, canvas: &Canvas) -> Vec<u8> {
        let mut bytes = Vec::new();
        codec::encode(canvas, EncodeOptions::Png, &mut bytes).unwrap();
        fs::write(self.0.join(name), &bytes).unwrap();
        bytes
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn preview_reads_local_file_and_uses_exact_region_and_shrink() {
    let f = Fixture::new();
    let mut canvas = Canvas::new(5, 3, Color::BLACK).unwrap();
    canvas.map_pixels(|x, _, p| if x >= 2 { Color::WHITE } else { p });
    // Its extension deliberately disagrees with the actual content.
    let original = f.png("split.dat", &canvas);
    let output = f.run(&["img", "split.dat"]);
    assert!(output.status.success(), "{:?}", output.stderr);
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(text.contains("Image: 5×3"));
    assert!(text.ends_with("..@@@\n..@@@\n..@@@\n"));
    assert_eq!(
        f.run(&["img", "split.dat", "--shrink", "1"]).stdout,
        output.stdout
    );

    let output = f.run(&["img", "split.dat", "--shrink", "2"]);
    assert!(output.status.success());
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .ends_with(".@@\n.@@\n")
    );
    let output = f.run(&["img", "split.dat", "--shrink", "3"]);
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().ends_with("=@\n"));
    let path = f.0.join("split.dat");
    let output = f.run(&[
        "img",
        path.to_str().unwrap(),
        "--region",
        "2,0,3,3",
        "--shrink",
        "2",
    ]);
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Region: x=2 y=0 width=3 height=3"));
    assert!(stdout.ends_with("@@\n@@\n"));
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn automatic_shrink_uses_the_region_aspect_ratio_and_total_cell_budget() {
    let f = Fixture::new();
    for (name, w, h, grid) in [
        ("wide.png", 600, 15, "Preview: 600×15 | Shrink: 1"),
        ("tall.png", 15, 600, "Preview: 15×600 | Shrink: 1"),
        ("square.png", 401, 401, "Preview: 101×101 | Shrink: 4"),
    ] {
        f.png(name, &Canvas::new(w, h, Color::BLACK).unwrap());
        let output = f.run(&["img", name]);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert!(String::from_utf8(output.stdout).unwrap().contains(grid));
    }
    let output = f.run(&["img", "square.png", "--region", "1,1,400,120"]);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(
        String::from_utf8(output.stdout)
            .unwrap()
            .contains("Preview: 200×60 | Shrink: 2")
    );
}

#[test]
fn preview_cli_reports_errors_to_stderr_and_exits_nonzero() {
    let f = Fixture::new();
    f.png("small.png", &Canvas::new(5, 3, Color::BLACK).unwrap());
    f.png("large.png", &Canvas::new(200, 200, Color::BLACK).unwrap());
    fs::write(f.0.join("unknown.bin"), b"not an image").unwrap();
    for (args, expected) in [
        (
            &["img", "small.png", "--region", "1,2,3"][..],
            "X,Y,WIDTH,HEIGHT",
        ),
        (&["img", "small.png", "--region", "1,2,0,1"][..], "positive"),
        (&["img", "small.png", "--region", "1,2,1,0"][..], "positive"),
        (
            &["img", "small.png", "--region", "3,0,3,1"][..],
            "out of bounds",
        ),
        (&["img", "small.png", "--shrink", "0"][..], "--shrink"),
        (&["img", "small.png", "--shrink", "oops"][..], "--shrink"),
        (&["img", "missing.png"][..], "open missing.png"),
        (&["img", "unknown.bin"][..], "unsupported image format"),
        (
            &["img", "large.png", "--shrink", "1"][..],
            "increase --shrink",
        ),
    ] {
        let output = f.run(args);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            !output.status.success() && output.stdout.is_empty(),
            "{args:?}: {stderr}"
        );
        assert!(stderr.contains(expected), "{args:?}: {stderr}");
    }
}
