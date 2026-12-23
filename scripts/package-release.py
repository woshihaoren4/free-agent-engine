#!/usr/bin/env python3
"""Package the CLI and its bundled resources for GitHub Release."""

import argparse
import hashlib
from pathlib import Path, PurePosixPath
import zipfile


TARGETS = {
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=sorted(TARGETS))
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    name = "fae.exe" if args.target.endswith("windows-msvc") else "fae"
    binary = root / "target" / args.target / "release" / name
    if not binary.is_file():
        parser.error(f"binary not found: {binary}")
    args.output.mkdir(parents=True, exist_ok=True)
    archive = args.output / f"fae-{args.target}.zip"
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as package:
        package.write(binary, name)
        package.write(root / "LICENSE", "LICENSE")
        package.write(root / "docs/agents/fae_prompt.txt", "agents/fae_prompt.txt")
        package.write(root / "docs/bin/install.sh", "install.sh")
        package.write(root / "docs/bin/install.ps1", "install.ps1")
        for skill in ("fae-agent", "fae-image", "fae-workflow", "weather"):
            directory = root / "docs/skills" / skill
            if not (directory / "SKILL.md").is_file():
                parser.error(f"missing skill: {directory}")
            for path in sorted(directory.rglob("*")):
                if path.is_file():
                    package.write(path, path.relative_to(root / "docs").as_posix())
        with zipfile.ZipFile(root / "docs/skills/drawio-skill.zip") as drawio:
            for entry in drawio.infolist():
                path = PurePosixPath(entry.filename)
                if not path.parts or path.parts[0] != "drawio-skill":
                    continue
                if path.is_absolute() or ".." in path.parts:
                    parser.error(f"invalid drawio archive path: {entry.filename}")
                if entry.is_dir():
                    continue
                entry.filename = f"skills/{path.as_posix()}"
                package.writestr(entry, drawio.read(path.as_posix()))
        if "skills/drawio-skill/SKILL.md" not in package.namelist():
            parser.error("drawio archive does not contain SKILL.md")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    Path(str(archive) + ".sha256").write_text(
        f"{digest}  {archive.name}\n", encoding="utf-8"
    )
    print(archive)


if __name__ == "__main__":
    main()
