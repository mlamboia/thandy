# Thandy app icons

The master application icon is `thandy-icon-1024.png`. The generated icon art uses the Thandy mark and the deep violet tile from the supplied project references.

- `thandy.ico`: Windows multi-resolution icon (256, 128, 64, 48, 32, and 16 px)
- `thandy.icns`: macOS icon bundle
- `thandy-icon-{size}.png`: Linux and general PNG sizes
- `thandy-icon-512.rgba`: embedded window icon pixels for Iced
- `thandy-icon-48.rgba`: embedded header mark pixels for Iced

The `.rgba` files are raw 8-bit RGBA pixels, row-major, with the dimensions given by their filename. Regenerate them from the PNGs when changing the artwork.
