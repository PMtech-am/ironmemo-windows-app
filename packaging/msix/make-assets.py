#!/usr/bin/env python3
"""Generate the MSIX visual assets from the 1024 px app icon (Pillow).

Usage (from the repository root):
    python -I packaging/msix/make-assets.py [--source PNG] [--out DIR] [--check]

The PNGs are committed under packaging/msix/Assets/, so build-msix.ps1 and CI do not need Python or Pillow.
Re-run this script only when packaging/icon-source/ironmemo-recorder-1024.png changes; --check regenerates in
memory and exits 1 if a committed file differs (pixel comparison, so PNG encoder differences do not matter).

File names carry MRT qualifiers (scale-N, targetsize-N, altform-unplated). build-msix.ps1 runs makepri so the
manifest references (for example Assets\\Square44x44Logo.png) resolve to the best file for the display scale.
"""
import argparse
import sys
from pathlib import Path

from PIL import Image, ImageChops

REPO = Path(__file__).resolve().parents[2]
DEFAULT_SOURCE = REPO / "packaging" / "icon-source" / "ironmemo-recorder-1024.png"
DEFAULT_OUT = Path(__file__).resolve().parent / "Assets"

SCALES = (100, 200, 400)
TARGET_SIZES = (16, 24, 32, 48, 256)

# name -> (width, height at scale-100, share of the canvas height taken by the icon)
LOGOS = {
    "Square44x44Logo": (44, 44, 1.0),
    "StoreLogo": (50, 50, 1.0),
    "Square150x150Logo": (150, 150, 0.66),
    "Wide310x150Logo": (310, 150, 0.66),
    "SplashScreen": (620, 300, 0.5),
}


def load_icon(path: Path) -> Image.Image:
    icon = Image.open(path)
    icon.load()
    if icon.size[0] != icon.size[1]:
        raise SystemExit(f"FAIL: source icon must be square, got {icon.size}")
    if icon.size[0] < 512:
        raise SystemExit(f"FAIL: source icon must be at least 512 px, got {icon.size}")
    return icon.convert("RGBA")


def render(icon: Image.Image, width: int, height: int, share: float) -> Image.Image:
    """Transparent canvas with the icon centred; the icon side is share * height (at least 1 px)."""
    side = max(1, round(height * share))
    scaled = icon.resize((side, side), Image.Resampling.LANCZOS, reducing_gap=3.0)
    canvas = Image.new("RGBA", (width, height), (0, 0, 0, 0))
    canvas.alpha_composite(scaled, ((width - side) // 2, (height - side) // 2))
    return canvas


def plan(icon: Image.Image) -> dict:
    files = {}
    for name, (w, h, share) in LOGOS.items():
        for scale in SCALES:
            sw, sh = round(w * scale / 100), round(h * scale / 100)
            files[f"{name}.scale-{scale}.png"] = render(icon, sw, sh, share)
    for size in TARGET_SIZES:
        image = render(icon, size, size, 1.0)
        files[f"Square44x44Logo.targetsize-{size}.png"] = image
        files[f"Square44x44Logo.targetsize-{size}_altform-unplated.png"] = image
    return files


def same_pixels(a: Image.Image, b: Image.Image) -> bool:
    if a.size != b.size:
        return False
    return ImageChops.difference(a.convert("RGBA"), b.convert("RGBA")).getbbox() is None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--source", type=Path, default=DEFAULT_SOURCE)
    ap.add_argument("--out", type=Path, default=DEFAULT_OUT)
    ap.add_argument("--check", action="store_true", help="compare with committed files, write nothing")
    args = ap.parse_args()

    files = plan(load_icon(args.source))
    if args.check:
        bad = []
        for name, image in sorted(files.items()):
            path = args.out / name
            if not path.is_file():
                bad.append(f"missing {name}")
                continue
            with Image.open(path) as committed:
                committed.load()
                if not same_pixels(committed, image):
                    bad.append(f"differs {name}")
        extra = sorted(p.name for p in args.out.glob("*.png") if p.name not in files) if args.out.is_dir() else []
        bad += [f"unexpected {n}" for n in extra]
        if bad:
            print("FAIL: assets are stale:\n - " + "\n - ".join(bad))
            return 1
        print(f"ASSETS UP TO DATE ({len(files)} files in {args.out})")
        return 0

    args.out.mkdir(parents=True, exist_ok=True)
    for name, image in sorted(files.items()):
        image.save(args.out / name, format="PNG", optimize=True)
    total = sum((args.out / n).stat().st_size for n in files)
    print(f"ASSETS WRITTEN ({len(files)} files, {total} bytes, {args.out})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
