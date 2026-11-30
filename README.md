# image_codec

A March Forge library for decoding JPEG, PNG, WebP, GIF, TIFF, BMP, and HEIC
and resizing 8-bit RGB images.

```march
import ImageCodec

fn thumbnail(path : String) : Result(ImageCodec.RgbImage, String) needs IO.FileRead, IO.Foreign do
  ImageCodec.decode_resized(path, 224, 224)
end
```

`RgbImage` contains `width : Int`, `height : Int`, and `pixels : NativeU8Arr`.
Pixels are packed row-major RGB888, with red, green, then blue and no row padding.
Decoding detects the format from the input bytes. HEIC uses the primary image
and applies its display transform. Other formats use the stored pixel
orientation. On macOS, transparent HEIC is composited against black. Other
decodes discard alpha. For animated GIF and WebP the codec returns the first
frame. For multi-page TIFF it returns the first page. `decode_bytes(data : Bytes)`
accepts data already in memory and needs only `IO.Foreign`.

`decode_resized(path, width, height)` returns exactly the requested RGB
dimensions and keeps the intermediate pixels in the native codec. JPEG and
HEIC sources can have up to 50,331,648 pixels on this path, enough for an
8064 × 6048 iPhone photo. The encoded input limit is 64 MiB and each axis is
limited to 16,384 pixels. Full-resolution decode, other source formats, resize
output, and the Triangle filter's intermediate buffer have a 16,777,216-pixel
limit.

macOS uses Image I/O to request a bounded HEIC preview. Linux loads
`libheif.so.1` with an HEVC decoder such as libde265 and can hold a full
source raster inside the native decoder before resampling. On Ubuntu, install
the current `libheif1` and `libheif-plugin-libde265` packages. Recent libheif
versions apply the area cap inside the native decoder. Older releases apply
their native side cap alongside the codec's primary-image area check. Newer
iPhone gain-map photos need a libheif release or distribution update with the relevant
fixes. [Upstream iPhone compatibility](https://github.com/strukturag/libheif/issues/1190)

A Forge consumer grants the package the capabilities it uses and opts in to its
native bindings. List `image_codec` under `ffi.dependencies` even when it is
resolved through another dependency.

```toml
[deps]
image_codec = { git = "https://github.com/march-language/image_codec.git", tag = "v0.1.0", grant = ["IO.FileRead", "IO.Foreign"] }

[ffi]
dependencies = ["image_codec"]
```

Run the tests with `forge test`. Forge builds the native library with Cargo and
requires Rust 1.88 or later.
