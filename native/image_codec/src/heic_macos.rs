use image::RgbImage;
use std::ffi::c_void;
use std::ptr;

type AppleRef = *const c_void;

const CF_NUMBER_SINT64: isize = 4;
const CG_ALPHA_NONE_SKIP_LAST: u32 = 5;
const CG_BYTE_ORDER_32_BIG: u32 = 4 << 12;

#[repr(C)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
struct CGSize {
    width: f64,
    height: f64,
}

// CGFloat is f64 on both Rust macOS targets.
#[repr(C)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanFalse: AppleRef;
    static kCFBooleanTrue: AppleRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFDataCreate(allocator: AppleRef, bytes: *const u8, length: isize) -> AppleRef;
    fn CFDictionaryCreate(
        allocator: AppleRef,
        keys: *const AppleRef,
        values: *const AppleRef,
        count: isize,
        key_callbacks: AppleRef,
        value_callbacks: AppleRef,
    ) -> AppleRef;
    fn CFDictionaryGetValue(dictionary: AppleRef, key: AppleRef) -> AppleRef;
    fn CFGetTypeID(value: AppleRef) -> usize;
    fn CFNumberCreate(allocator: AppleRef, kind: isize, value: *const i64) -> AppleRef;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: AppleRef, kind: isize, value: *mut i64) -> u8;
    fn CFRelease(value: AppleRef);
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    static kCGImagePropertyOrientation: AppleRef;
    static kCGImagePropertyPixelHeight: AppleRef;
    static kCGImagePropertyPixelWidth: AppleRef;
    static kCGImageSourceCreateThumbnailFromImageAlways: AppleRef;
    static kCGImageSourceCreateThumbnailWithTransform: AppleRef;
    static kCGImageSourceShouldCache: AppleRef;
    static kCGImageSourceSubsampleFactor: AppleRef;
    static kCGImageSourceThumbnailMaxPixelSize: AppleRef;

    fn CGImageSourceCreateWithData(data: AppleRef, options: AppleRef) -> AppleRef;
    fn CGImageSourceGetPrimaryImageIndex(source: AppleRef) -> usize;
    fn CGImageSourceCopyPropertiesAtIndex(
        source: AppleRef,
        index: usize,
        options: AppleRef,
    ) -> AppleRef;
    fn CGImageSourceCreateThumbnailAtIndex(
        source: AppleRef,
        index: usize,
        options: AppleRef,
    ) -> AppleRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGColorSpaceSRGB: AppleRef;

    fn CGColorSpaceCreateWithName(name: AppleRef) -> AppleRef;
    fn CGImageGetWidth(image: AppleRef) -> usize;
    fn CGImageGetHeight(image: AppleRef) -> usize;
    fn CGBitmapContextCreate(
        data: *mut u8,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        color_space: AppleRef,
        bitmap_info: u32,
    ) -> AppleRef;
    fn CGContextDrawImage(context: AppleRef, rect: CGRect, image: AppleRef);
}

// Core Graphics documents CFRelease as equivalent to its Release functions
// for the image, color space, and context created here.
struct Owned(AppleRef);

impl Owned {
    fn new(value: AppleRef, failure: &str) -> Result<Self, String> {
        if value.is_null() {
            return Err(failure.to_owned());
        }
        Ok(Self(value))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

fn number_property(properties: &Owned, key: AppleRef) -> Option<i64> {
    let mut value = 0;
    unsafe {
        // The dictionary retains the borrowed property while we read it.
        let number = CFDictionaryGetValue(properties.0, key);
        if number.is_null() || CFGetTypeID(number) != CFNumberGetTypeID() {
            return None;
        }
        (CFNumberGetValue(number, CF_NUMBER_SINT64, &mut value) != 0).then_some(value)
    }
}

fn preview_long_edge(width: u32, height: u32, target: (u32, u32), width_cap: u32) -> u32 {
    let long = width.max(height);
    let short = width.min(height);
    // Keep about two samples for each final pixel in both axes when possible.
    let scale =
        (f64::from(target.0) / f64::from(width)).max(f64::from(target.1) / f64::from(height));
    let edge = (2.0 * scale * f64::from(long)).ceil() as u32;
    let scratch_edge = (u64::from(width_cap) * u64::from(long) / u64::from(width))
        .clamp(1, u64::from(long)) as u32;
    let mut edge = edge.clamp(1, scratch_edge);
    while u64::from(edge) * (u64::from(edge) * u64::from(short)).div_ceil(u64::from(long))
        > super::MAX_PIXELS
    {
        edge -= 1;
    }
    edge
}

fn make_thumbnail(
    source: &Owned,
    index: usize,
    edge: u32,
    subsample: Option<u32>,
) -> Result<Owned, String> {
    let edge = i64::from(edge);
    unsafe {
        let max_size = Owned::new(
            CFNumberCreate(ptr::null(), CF_NUMBER_SINT64, &edge),
            "could not set HEIC thumbnail size",
        )?;
        let keys = [
            kCGImageSourceThumbnailMaxPixelSize,
            kCGImageSourceCreateThumbnailFromImageAlways,
            kCGImageSourceCreateThumbnailWithTransform,
            kCGImageSourceShouldCache,
            kCGImageSourceSubsampleFactor,
        ];
        let mut values = [
            max_size.0,
            kCFBooleanTrue,
            kCFBooleanTrue,
            kCFBooleanFalse,
            ptr::null(),
        ];
        let factor = subsample
            .map(|factor| {
                Owned::new(
                    CFNumberCreate(ptr::null(), CF_NUMBER_SINT64, &i64::from(factor)),
                    "could not set HEIC subsampling factor",
                )
            })
            .transpose()?;
        let count = if let Some(factor) = &factor {
            values[4] = factor.0;
            5
        } else {
            4
        };
        let options = Owned::new(
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                count,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            ),
            "could not create HEIC decode options",
        )?;
        Owned::new(
            CGImageSourceCreateThumbnailAtIndex(source.0, index, options.0),
            "could not decode the primary HEIC image",
        )
    }
}

fn render_rgb8(image: &Owned, width: u32, height: u32) -> Result<RgbImage, String> {
    let width_usize = width as usize;
    let height_usize = height as usize;
    let pixel_count = width_usize * height_usize;
    let mut buffer = Vec::new();
    buffer
        .try_reserve_exact(pixel_count * 4)
        .map_err(|_| "could not allocate HEIC pixels".to_owned())?;
    buffer.resize(pixel_count * 4, 0u8);

    unsafe {
        let color_space = Owned::new(
            CGColorSpaceCreateWithName(kCGColorSpaceSRGB),
            "could not create sRGB color space",
        )?;
        let context = Owned::new(
            CGBitmapContextCreate(
                buffer.as_mut_ptr(),
                width_usize,
                height_usize,
                8,
                width_usize * 4,
                color_space.0,
                CG_BYTE_ORDER_32_BIG | CG_ALPHA_NONE_SKIP_LAST,
            ),
            "could not create HEIC pixel buffer",
        )?;
        CGContextDrawImage(
            context.0,
            CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize {
                    width: f64::from(width),
                    height: f64::from(height),
                },
            },
            image.0,
        );
    }

    // Drop the unused fourth channel in place after Core Graphics releases
    // its borrow of the buffer.
    for pixel in 0..pixel_count {
        let start = pixel * 4;
        buffer.copy_within(start..start + 3, pixel * 3);
    }
    buffer.truncate(pixel_count * 3);
    RgbImage::from_raw(width, height, buffer).ok_or_else(|| "could not pack HEIC pixels".to_owned())
}

pub(super) fn decode(
    data: &[u8],
    target: Option<(u32, u32)>,
    max_source_pixels: u64,
) -> Result<RgbImage, String> {
    let (source, index, width, height) = unsafe {
        let data = Owned::new(
            CFDataCreate(ptr::null(), data.as_ptr(), data.len() as isize),
            "could not load HEIC input",
        )?;
        let source = Owned::new(
            CGImageSourceCreateWithData(data.0, ptr::null()),
            "could not open HEIC image",
        )?;
        let index = CGImageSourceGetPrimaryImageIndex(source.0);
        let properties = Owned::new(
            CGImageSourceCopyPropertiesAtIndex(source.0, index, ptr::null()),
            "could not read primary HEIC image dimensions",
        )?;
        let width = number_property(&properties, kCGImagePropertyPixelWidth).unwrap_or(0);
        let height = number_property(&properties, kCGImagePropertyPixelHeight).unwrap_or(0);
        let (width, height) = super::checked_source_dimensions(width, height, max_source_pixels)?;
        let orientation = number_property(&properties, kCGImagePropertyOrientation);
        // Only dimension selection uses the orientation here. Image I/O
        // applies the actual transform when it creates the thumbnail.
        let (width, height) = if matches!(orientation, Some(5..=8)) {
            (height, width)
        } else {
            (width, height)
        };
        (source, index, width, height)
    };

    let long = width.max(height);
    let short = width.min(height);
    // Triangle's vertical pass allocates preview width × output height.
    let width_cap = target.map_or(u32::MAX, |(_, height)| {
        (super::MAX_PIXELS / u64::from(height.max(1))) as u32
    });
    let edge = target.map_or(long, |target| {
        preview_long_edge(width, height, target, width_cap)
    });
    // Image I/O can fail when a scaled axis is a few pixels wide. Decode a
    // slightly larger thumbnail in that case and scale it in the sRGB draw.
    let thumbnail_edge = edge.max((4 * long).div_ceil(short).min(long));
    // Request the largest supported factor that still leaves enough pixels
    // for the Image I/O thumbnail to be generated without upsampling.
    let subsample = [8, 4, 2]
        .into_iter()
        .find(|&factor| short >= factor && long / factor >= thumbnail_edge);
    let image = make_thumbnail(&source, index, thumbnail_edge, subsample).or_else(|error| {
        if subsample.is_some() {
            make_thumbnail(&source, index, thumbnail_edge, None)
        } else {
            Err(error)
        }
    })?;
    let (image_width, image_height) = unsafe {
        (
            CGImageGetWidth(image.0) as i64,
            CGImageGetHeight(image.0) as i64,
        )
    };
    let (image_width, image_height) =
        super::checked_source_dimensions(image_width, image_height, max_source_pixels)?;
    if target.is_some()
        && (thumbnail_edge > edge
            || image_width > width_cap
            || u64::from(image_width) * u64::from(image_height) > super::MAX_PIXELS)
    {
        let scale = |axis: u32| ((axis * edge + long / 2) / long).max(1);
        return render_rgb8(&image, scale(width), scale(height));
    }
    render_rgb8(&image, image_width, image_height)
}
