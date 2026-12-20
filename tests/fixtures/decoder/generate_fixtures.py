"""Generate binary fixtures for the decoder unit tests (tests run without Pillow).

Usage (one-off, when changing fixtures):
    python tests/fixtures/decoder/generate_fixtures.py

Requires Pillow (tested with 12.3.0). The generated binaries are committed to the
repository; `cargo test` only reads them and never invokes Python or Pillow.
"""
from pathlib import Path
import struct
import zlib

from PIL import Image

OUT = Path(__file__).resolve().parent

# --------------------------------------------------------------------------- #
# PNG / BMP helpers
# --------------------------------------------------------------------------- #
def save(img, name, **kw):
    path = OUT / name
    img.save(path, **kw)
    print(f"wrote {name} ({path.stat().st_size} bytes)")


def png_chunk(tag: bytes, data: bytes) -> bytes:
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)


# 3x2 RGB, exact pixels expected in tests.
RGB_PIXELS = [
    (255, 0, 0), (0, 255, 0), (0, 0, 255),
    (255, 255, 0), (0, 255, 255), (255, 0, 255),
]

# 3x2 RGBA, straight alpha (not premultiplied).
RGBA_PIXELS = [
    (200, 100, 50, 128), (10, 20, 30, 0), (255, 255, 255, 255),
    (1, 2, 3, 64), (128, 128, 128, 200), (0, 0, 0, 0),
]

# Lossless WebP 3x2 RGBA (same as RGBA_PIXELS, kept separate to change independently).
WEBP_LOSSLESS_PIXELS = [
    (255, 0, 0, 255), (0, 255, 0, 128), (0, 0, 255, 0),
    (10, 20, 30, 40), (200, 150, 100, 255), (255, 255, 255, 255),
]


def build_pngs():
    # --- exact-pixel RGB PNG ---
    im = Image.new("RGB", (3, 2))
    im.putdata(RGB_PIXELS)
    save(im, "rgb.png", format="PNG", optimize=False)

    # --- RGBA PNG with alpha ---
    im = Image.new("RGBA", (3, 2))
    im.putdata(RGBA_PIXELS)
    save(im, "rgba.png", format="PNG", optimize=False)

    # --- grayscale PNG (L8 -> RGBA expansion) ---
    im = Image.new("L", (3, 1))
    im.putdata([0, 128, 255])
    save(im, "gray.png", format="PNG", optimize=False)

    # --- exactly MAX_IMAGE_DIMENSION wide: left half red, right half blue ---
    im = Image.new("RGB", (32768, 1), (0, 0, 255))
    im.paste(Image.new("RGB", (16384, 1), (255, 0, 0)), (0, 0))
    save(im, "max_width.png", format="PNG", optimize=False)

    # --- one pixel past MAX_IMAGE_DIMENSION ---
    save(Image.new("RGB", (33000, 1), (255, 255, 255)), "too_wide.png", format="PNG", optimize=False)

    # --- valid 16-bit RGBA PNG whose *decoder output* exceeds the 2 GiB decode
    # budget cap (MAX_DECODE_BUDGET_BYTES) ---
    # 16400 x 16400 x 8 bytes (RGBA16) = 2_151_680_000 > 2 GiB, while the final
    # RGBA8 buffer would only be 1_075_840_000 bytes. Built by streaming zero rows
    # so that generation itself stays cheap.
    width = height = 16400
    row = b"\x00" + b"\x00" * (width * 8)  # filter byte + RGBA16 pixels
    comp = zlib.compressobj(9)
    idat = bytearray()
    for _ in range(height):
        idat += comp.compress(row)
    idat += comp.flush()
    path = OUT / "over_alloc_16bit.png"
    with open(path, "wb") as f:
        f.write(b"\x89PNG\r\n\x1a\n")
        f.write(png_chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 16, 6, 0, 0, 0)))
        f.write(png_chunk(b"IDAT", bytes(idat)))
        f.write(png_chunk(b"IEND", b""))
    print(f"wrote over_alloc_16bit.png ({path.stat().st_size} bytes)")


def build_bmps():
    im = Image.new("RGB", (3, 2))
    im.putdata(RGB_PIXELS)
    save(im, "rgb.bmp", format="BMP")  # 24-bit uncompressed

    # Boundary: 32769 px wide (> 32768), 1 px tall.
    save(Image.new("RGB", (32769, 1), (255, 255, 255)), "too_wide.bmp", format="BMP")
    # Boundary: 1 px wide, 33000 px tall (> 32768).
    save(Image.new("RGB", (1, 33000), (255, 255, 255)), "too_tall.bmp", format="BMP")

    # Header-only 24-bit BMP claiming 24000 x 24000 px. RGB would be
    # 1_728_000_000 bytes (under the 2 GiB cap) but the RGBA output is
    # 2_304_000_000 bytes (> 2 GiB), so the decoder must reject on size without
    # ever touching pixel data (none exists, which is the point: rejection has
    # to happen before decoding).
    w = h = 24000
    file_header = struct.pack("<2sIHHI", b"BM", 54, 0, 0, 54)
    info_header = struct.pack("<IiiHHIIiiII", 40, w, h, 1, 24, 0, 0, 0, 0, 0, 0)
    path = OUT / "over_alloc_rgba.bmp"
    path.write_bytes(file_header + info_header)
    print(f"wrote over_alloc_rgba.bmp ({path.stat().st_size} bytes)")


# --------------------------------------------------------------------------- #
# JPEG fixtures
# --------------------------------------------------------------------------- #
def quadrant_image():
    """16x8 JPEG base: TL red, TR green, BL blue, BR white (8x4 blocks)."""
    im = Image.new("RGB", (16, 8))
    px = im.load()
    for y in range(8):
        for x in range(16):
            if y < 4:
                px[x, y] = (255, 0, 0) if x < 8 else (0, 255, 0)
            else:
                px[x, y] = (0, 0, 255) if x < 8 else (255, 255, 255)
    return im


def build_jpegs():
    base = quadrant_image()
    for orientation in range(1, 9):
        exif = Image.Exif()
        exif[0x0112] = orientation
        name = f"orient{orientation}.jpg"
        save(base, name, format="JPEG", quality=100, subsampling=0, optimize=True, exif=exif)

    # Typical lossy JPEG (4:2:0 chroma subsampling) without EXIF: left 8 cols red,
    # right 8 cols blue.
    im = Image.new("RGB", (16, 8), (0, 0, 255))
    im.paste(Image.new("RGB", (8, 8), (255, 0, 0)), (0, 0))
    save(im, "photo.jpg", format="JPEG", quality=85)

    # --- 320x160 JPEG quadrants for the reduced-IDCT thumbnail path (M5c) ---
    # With a 128 px target, 1/2 scale (160x80) is the smallest reduced scale
    # that still reaches 128 px on the longest side.
    def quadrants(width, height):
        im = Image.new("RGB", (width, height))
        px = im.load()
        for y in range(height):
            for x in range(width):
                if y < height // 2:
                    px[x, y] = (255, 0, 0) if x < width // 2 else (0, 255, 0)
                else:
                    px[x, y] = (0, 0, 255) if x < width // 2 else (255, 255, 255)
        return im

    save(quadrants(320, 160), "thumb_quadrants.jpg", format="JPEG", quality=95, subsampling=0)
    exif = Image.Exif()
    exif[0x0112] = 6
    save(quadrants(320, 160), "thumb_orient6.jpg", format="JPEG", quality=95,
         subsampling=0, exif=exif)
    p3 = (OUT.parent / "color" / "display_p3.icc").read_bytes()
    # Same P3 test colours as tests/fixtures/color/icc_p3.*: TL (200,100,50),
    # TR (180,120,60), BL (128,128,128), BR (30,200,90).
    p3_im = Image.new("RGB", (320, 160))
    p3_im.paste(Image.new("RGB", (160, 80), (200, 100, 50)), (0, 0))
    p3_im.paste(Image.new("RGB", (160, 80), (180, 120, 60)), (160, 0))
    p3_im.paste(Image.new("RGB", (160, 80), (128, 128, 128)), (0, 80))
    p3_im.paste(Image.new("RGB", (160, 80), (30, 200, 90)), (160, 80))
    save(p3_im, "thumb_p3.jpg", format="JPEG", quality=95,
         subsampling=0, icc_profile=p3)

# --------------------------------------------------------------------------- #
# WebP fixtures
# --------------------------------------------------------------------------- #
def build_webps():
    # Lossless with alpha: exact RGBA expected.
    im = Image.new("RGBA", (3, 2))
    im.putdata(WEBP_LOSSLESS_PIXELS)
    im.save(OUT / "lossless.webp", format="WEBP", lossless=True, quality=100)
    print(f"wrote lossless.webp ({(OUT / 'lossless.webp').stat().st_size} bytes)")

    # Lossy without alpha: left 8 cols red, right 8 cols blue, 4:2:0-ish.
    im = Image.new("RGB", (16, 8), (0, 0, 255))
    im.paste(Image.new("RGB", (8, 8), (255, 0, 0)), (0, 0))
    im.save(OUT / "lossy.webp", format="WEBP", quality=85)
    print(f"wrote lossy.webp ({(OUT / 'lossy.webp').stat().st_size} bytes)")

    # Two-frame animation: frame 0 is a 4x3 pattern, frame 1 is solid green.
    f0 = Image.new("RGBA", (4, 3))
    f0.putdata([
        (255, 0, 0, 255), (0, 255, 0, 255), (0, 0, 255, 255), (255, 255, 255, 255),
        (255, 255, 0, 255), (0, 255, 255, 255), (255, 0, 255, 255), (0, 0, 0, 255),
        (255, 0, 0, 255), (255, 0, 0, 255), (255, 0, 0, 255), (255, 0, 0, 255),
    ])
    f1 = Image.new("RGBA", (4, 3), (0, 255, 0, 255))
    f0.save(OUT / "anim.webp", format="WEBP", save_all=True, append_images=[f1],
            duration=100, loop=0, lossless=True, quality=100)
    print(f"wrote anim.webp ({(OUT / 'anim.webp').stat().st_size} bytes)")


# --------------------------------------------------------------------------- #
# GIF fixtures (indexed palette, exact colors)
# --------------------------------------------------------------------------- #
GIF_PALETTE = [
    (255, 0, 0), (0, 255, 0), (0, 0, 255), (255, 255, 0),
    (0, 255, 255), (255, 0, 255), (255, 255, 255), (10, 20, 30),
]


def palette_image(size, indices):
    pal = [c for rgb in GIF_PALETTE for c in rgb]
    pal += [0] * (256 * 3 - len(pal))
    im = Image.new("P", size)
    im.putpalette(pal)
    im.putdata(indices)
    return im


def build_gifs():
    # 4x2: row0 = red green blue yellow, row1 = cyan magenta white (10,20,30)
    still = palette_image((4, 2), [0, 1, 2, 3, 4, 5, 6, 7])
    still.save(OUT / "still.gif", format="GIF", optimize=False)
    print(f"wrote still.gif ({(OUT / 'still.gif').stat().st_size} bytes)")

    # Two frames (4x2): the first frame uses indices [0,1,2,3, 4,5,6,7]; the second
    # one is all index 1 (green). Decoder must return the first frame.
    f0 = palette_image((4, 2), [0, 1, 2, 3, 4, 5, 6, 7])
    f1 = palette_image((4, 2), [1, 1, 1, 1, 1, 1, 1, 1])
    f0.save(OUT / "anim.gif", format="GIF", save_all=True, append_images=[f1],
            duration=120, loop=0, optimize=False, disposal=2)
    print(f"wrote anim.gif ({(OUT / 'anim.gif').stat().st_size} bytes)")


# --------------------------------------------------------------------------- #
# M2 animation fixtures (loop counts, delays, frame limit, EXIF orientation)
# --------------------------------------------------------------------------- #
def build_animation_fixtures():
    cols = [(255, 0, 0), (0, 255, 0), (0, 0, 255)]

    # 3-frame GIF, 4x3: red/green/blue, delays 80/0/150 ms (0 -> 100 ms fallback),
    # NETSCAPE loop=2 (two extra passes after the first).
    frames = [Image.new("RGB", (4, 3), c) for c in cols]
    frames[0].save(OUT / "anim_3f.gif", format="GIF", save_all=True, append_images=frames[1:],
                   duration=[80, 0, 150], loop=2, optimize=False, disposal=2)
    print(f"wrote anim_3f.gif ({(OUT / 'anim_3f.gif').stat().st_size} bytes)")

    # Same frames as animated WebP. The WebP loop field is the *total* number of
    # cycles, so loop=2 means one extra pass after the first -> Finite(1).
    frames = [Image.new("RGBA", (4, 3), c + (255,)) for c in cols]
    frames[0].save(OUT / "anim_3f.webp", format="WEBP", save_all=True, append_images=frames[1:],
                   duration=[80, 0, 150], loop=2, lossless=True, quality=100)
    print(f"wrote anim_3f.webp ({(OUT / 'anim_3f.webp').stat().st_size} bytes)")

    # WebP loop=1 -> plays exactly once -> Finite(0).
    frames[0].save(OUT / "anim_once.webp", format="WEBP", save_all=True, append_images=frames[1:],
                   duration=[80, 0, 150], loop=1, lossless=True, quality=100)
    print(f"wrote anim_once.webp ({(OUT / 'anim_once.webp').stat().st_size} bytes)")

    # 601-frame GIF (2x2) exercises MAX_ANIMATION_FRAMES without huge files.
    fr = [Image.new("RGB", (2, 2), (i % 3 * 100, 0, 0)) for i in range(601)]
    fr[0].save(OUT / "anim_601.gif", format="GIF", save_all=True, append_images=fr[1:],
               duration=20, loop=0, optimize=False, disposal=1)
    print(f"wrote anim_601.gif ({(OUT / 'anim_601.gif').stat().st_size} bytes)")

    # Finite GIF: 2 frames, NETSCAPE loop=3 (three extra passes).
    fr = [Image.new("RGB", (4, 3), c) for c in cols[:2]]
    fr[0].save(OUT / "anim_loop3.gif", format="GIF", save_all=True, append_images=fr[1:],
               duration=100, loop=3, optimize=False, disposal=2)
    print(f"wrote anim_loop3.gif ({(OUT / 'anim_loop3.gif').stat().st_size} bytes)")

    # Two-frame GIF with no NETSCAPE/ANIMEXTS application extension at all:
    # WinPic plays it once (Finite(0)), unlike the image crate which reports it
    # as infinite.
    fr = [Image.new("RGB", (4, 3), c) for c in cols[:2]]
    fr[0].save(OUT / "anim_noloop.gif", format="GIF", save_all=True, append_images=fr[1:],
               duration=100, optimize=False, disposal=2)
    print(f"wrote anim_noloop.gif ({(OUT / 'anim_noloop.gif').stat().st_size} bytes)")

    # Animated WebP with EXIF orientation 6: 4x2 source becomes 2x4 on screen.
    # Frame 0 is left-half red / right-half blue, frame 1 is solid green.
    f0 = Image.new("RGBA", (4, 2), (0, 0, 255, 255))
    for x in range(2):
        for y in range(2):
            f0.putpixel((x, y), (255, 0, 0, 255))
    f1 = Image.new("RGBA", (4, 2), (0, 255, 0, 255))
    exif = Image.Exif()
    exif[0x0112] = 6
    f0.save(OUT / "anim_orient6.webp", format="WEBP", save_all=True, append_images=[f1],
            duration=[100, 100], loop=0, lossless=True, quality=100, exif=exif.tobytes())
    print(f"wrote anim_orient6.webp ({(OUT / 'anim_orient6.webp').stat().st_size} bytes)")


def main():
    OUT.mkdir(parents=True, exist_ok=True)
    build_pngs()
    build_bmps()
    build_jpegs()
    build_webps()
    build_gifs()
    build_animation_fixtures()


if __name__ == "__main__":
    main()
