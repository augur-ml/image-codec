use image::imageops::{self, FilterType};
use image::{
    DynamicImage, GenericImageView, ImageBuffer, ImageDecoder, ImageError, ImageFormat,
    ImageReader, Limits, Rgb, RgbImage,
};
use std::fs::OpenOptions;
use std::io::{Cursor, Read};
use std::panic::{catch_unwind, UnwindSafe};
use std::slice;

#[cfg(target_os = "macos")]
#[path = "heic_macos.rs"]
mod heic;
#[cfg(target_os = "linux")]
#[path = "heic_linux.rs"]
mod heic;

const MAX_ENCODED_BYTES: usize = 64 * 1024 * 1024;
const MAX_SIDE: u32 = 16_384;
const MAX_PIXELS: u64 = 16_777_216;
// Fits the 8064 × 6048 primary image produced by iPhone HEIF Max.
const MAX_LARGE_PHOTO_PIXELS: u64 = 50_331_648;

fn checked_dimensions(width: i64, height: i64) -> Result<(u32, u32), String> {
    checked_source_dimensions(width, height, MAX_PIXELS)
}

fn checked_source_dimensions(
    width: i64,
    height: i64,
    max_pixels: u64,
) -> Result<(u32, u32), String> {
    if width < 1 || height < 1 || width > i64::from(MAX_SIDE) || height > i64::from(MAX_SIDE) {
        return Err(format!("image dimensions must be between 1 and {MAX_SIDE}"));
    }
    if width as u64 * height as u64 > max_pixels {
        return Err(format!("image dimensions exceed {max_pixels} pixels"));
    }
    Ok((width as u32, height as u32))
}

fn has_heic_brand(data: &[u8]) -> bool {
    let Some(header) = data.get(..16) else {
        return false;
    };
    if &header[4..8] != b"ftyp" {
        return false;
    }
    let size = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let Some(compatible) = data.get(16..size) else {
        return false;
    };
    std::iter::once(&header[8..12])
        .chain(compatible.chunks_exact(4))
        .any(|brand| {
            matches!(
                brand,
                b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"hevm" | b"hevs"
            )
        })
}

fn decode_heic(
    data: &[u8],
    target: Option<(u32, u32)>,
    max_source_pixels: u64,
) -> Result<RgbImage, String> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        heic::decode(data, target, max_source_pixels)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (data, target, max_source_pixels);
        Err("HEIC decoding is available on macOS and Linux".to_owned())
    }
}

fn decode(data: &[u8], target: Option<(u32, u32)>) -> Result<RgbImage, String> {
    if data.len() > MAX_ENCODED_BYTES {
        return Err("encoded image exceeds 64 MiB".to_owned());
    }
    let image = if has_heic_brand(data) {
        let max_source_pixels = if target.is_some() {
            MAX_LARGE_PHOTO_PIXELS
        } else {
            MAX_PIXELS
        };
        decode_heic(data, target, max_source_pixels)?
    } else {
        decode_standard(data, target.is_some())?
    };
    match target {
        Some((width, height)) if image.dimensions() != (width, height) => {
            resize_to(&image, width, height)
        }
        _ => Ok(image),
    }
}

fn decode_standard(data: &[u8], resize_requested: bool) -> Result<RgbImage, String> {
    let format = match image::guess_format(data) {
        Ok(
            format @ (ImageFormat::Jpeg
            | ImageFormat::Png
            | ImageFormat::WebP
            | ImageFormat::Gif
            | ImageFormat::Tiff
            | ImageFormat::Bmp),
        ) => format,
        _ => return Err("expected a JPEG, PNG, WebP, GIF, TIFF, BMP, or HEIC image".to_owned()),
    };

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    let mut reader = ImageReader::with_format(Cursor::new(data), format);
    reader.limits(limits);
    let decoder = reader.into_decoder().map_err(decode_error)?;
    let (width, height) = decoder.dimensions();
    // Bound the decoder's tiled or high-bit-depth output before allocating it.
    let max_source_pixels = if resize_requested && format == ImageFormat::Jpeg {
        MAX_LARGE_PHOTO_PIXELS
    } else {
        MAX_PIXELS
    };
    checked_source_dimensions(i64::from(width), i64::from(height), max_source_pixels)?;
    DynamicImage::from_decoder(decoder)
        .map(DynamicImage::into_rgb8)
        .map_err(decode_error)
}

fn decode_error(error: ImageError) -> String {
    match error {
        ImageError::Limits(_) => {
            format!("image dimensions or decoder allocation exceed limits: {error}")
        }
        _ => format!("could not decode image: {error}"),
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    // Reject a named pipe without waiting for another process to open it.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|error| error.to_string())?;
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("expected a regular file".to_owned());
    }
    if metadata.len() > MAX_ENCODED_BYTES as u64 {
        return Err("encoded image exceeds 64 MiB".to_owned());
    }
    let mut data = Vec::new();
    // Keep the read bounded even if the opened file grows.
    file.take(MAX_ENCODED_BYTES as u64 + 1)
        .read_to_end(&mut data)
        .map_err(|error| error.to_string())?;
    Ok(data)
}

fn resize(
    pixels: &[u8],
    source_width: i64,
    source_height: i64,
    width: i64,
    height: i64,
) -> Result<RgbImage, String> {
    let (source_width, source_height) = checked_dimensions(source_width, source_height)?;
    let (width, height) = checked_dimensions(width, height)?;
    let expected = (u64::from(source_width) * u64::from(source_height) * 3) as usize;
    if pixels.len() != expected {
        return Err(format!("packed RGB length must be {expected} bytes"));
    }
    let image = ImageBuffer::<Rgb<u8>, _>::from_raw(source_width, source_height, pixels)
        .ok_or_else(|| "invalid packed RGB buffer".to_owned())?;
    resize_to(&image, width, height)
}

fn resize_to(
    image: &impl GenericImageView<Pixel = Rgb<u8>>,
    width: u32,
    height: u32,
) -> Result<RgbImage, String> {
    // imageops::resize performs its vertical pass into an RGBA32F buffer.
    if u64::from(image.width()) * u64::from(height) > MAX_PIXELS {
        return Err("resize intermediate dimensions exceed the pixel limit".to_owned());
    }
    Ok(imageops::resize(image, width, height, FilterType::Triangle))
}

// These declarations mirror the relevant stable ABI in runtime/march_ffi.h.
type MarchValue = i64;

#[repr(C)]
struct MarchSlice {
    ptr: *const u8,
    len: usize,
}

extern "C" {
    fn march_str_borrow(value: MarchValue) -> MarchSlice;
    fn march_str_new(ptr: *const u8, len: usize) -> MarchValue;
    fn march_make_record(
        desc: *const std::ffi::c_char,
        count: i32,
        fields: *const MarchValue,
    ) -> MarchValue;
    fn march_ok(value: MarchValue) -> MarchValue;
    fn march_err(value: MarchValue) -> MarchValue;
}

fn with_octets<T>(value: MarchValue, f: impl FnOnce(&[u8]) -> T) -> T {
    let MarchSlice { ptr, len } = unsafe { march_str_borrow(value) };
    if len == 0 {
        f(&[])
    } else {
        // The FFI borrows the argument for the duration of this call.
        f(unsafe { slice::from_raw_parts(ptr, len) })
    }
}

fn march_string(octets: &[u8]) -> MarchValue {
    unsafe { march_str_new(octets.as_ptr(), octets.len()) }
}

fn march_image(image: RgbImage) -> MarchValue {
    // Native record slots are sorted by field name. Integer slots are raw.
    let fields = [
        i64::from(image.height()),
        march_string(image.as_raw()),
        i64::from(image.width()),
    ];
    unsafe { march_make_record(c"height:i;pixels:p;width:i;".as_ptr(), 3, fields.as_ptr()) }
}

fn ffi_result(f: impl FnOnce() -> Result<MarchValue, String> + UnwindSafe) -> MarchValue {
    match catch_unwind(f) {
        Ok(Ok(value)) => unsafe { march_ok(value) },
        Ok(Err(message)) => unsafe { march_err(march_string(message.as_bytes())) },
        Err(_) => unsafe { march_err(march_string(b"unexpected image codec failure")) },
    }
}

fn decode_file(path: MarchValue, target: Option<(u32, u32)>) -> Result<MarchValue, String> {
    let data = with_octets(path, |bytes| {
        let path = std::str::from_utf8(bytes).map_err(|_| "expected a UTF-8 path".to_owned())?;
        read_file(path)
    })?;
    decode(&data, target).map(march_image)
}

#[no_mangle]
pub extern "C" fn image_codec_decode_file(path: MarchValue) -> MarchValue {
    ffi_result(|| decode_file(path, None))
}

#[no_mangle]
pub extern "C" fn image_codec_decode_bytes(data: MarchValue) -> MarchValue {
    ffi_result(|| with_octets(data, |bytes| decode(bytes, None)).map(march_image))
}

#[no_mangle]
pub extern "C" fn image_codec_decode_resized_file(
    path: MarchValue,
    width: i64,
    height: i64,
) -> MarchValue {
    ffi_result(|| {
        let target = checked_dimensions(width, height)?;
        decode_file(path, Some(target))
    })
}

#[no_mangle]
pub extern "C" fn image_codec_resize_bilinear(
    pixels: MarchValue,
    source_width: i64,
    source_height: i64,
    width: i64,
    height: i64,
) -> MarchValue {
    ffi_result(|| {
        let image = with_octets(pixels, |bytes| {
            resize(bytes, source_width, source_height, width, height)
        })?;
        Ok(march_string(image.as_raw()))
    })
}
