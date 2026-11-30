use super::{checked_source_dimensions, resize_to, MAX_PIXELS, MAX_SIDE};
use image::{GenericImageView, Rgb, RgbImage};
use std::ffi::{c_char, c_int, c_void, CStr};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::OnceLock;

// Constants and opaque types from libheif's public C ABI.
const COLORSPACE_RGB: c_int = 1;
const CHROMA_INTERLEAVED_RGB: c_int = 10;
const CHANNEL_INTERLEAVED: c_int = 10;
const UNSUPPORTED_CODEC: c_int = 3000;

enum HeifContext {}
enum HeifImageHandle {}
enum HeifImage {}

// The public security limits struct is versioned. These fields are its v1 prefix.
#[repr(C)]
struct HeifSecurityLimits {
    version: u8,
    max_image_size_pixels: u64,
}

type GetSecurityLimits = unsafe extern "C" fn(*const HeifContext) -> *mut HeifSecurityLimits;

#[repr(C)]
struct HeifError {
    code: c_int,
    subcode: c_int,
    message: *const c_char,
}

impl HeifError {
    fn check(self, action: &str) -> Result<(), String> {
        if self.code == 0 {
            return Ok(());
        }
        // libheif owns the error string. Read it before calling it again or freeing its owner.
        let detail = if self.message.is_null() {
            format!("libheif error {} ({})", self.code, self.subcode)
        } else {
            unsafe { CStr::from_ptr(self.message) }
                .to_string_lossy()
                .into_owned()
        };
        let hint = if self.subcode == UNSUPPORTED_CODEC {
            ". Install a libheif HEVC decoder such as libheif-plugin-libde265 on Ubuntu"
        } else if detail.contains("Too many auxiliary image references")
            || detail.contains("Non-existing aux image referenced")
        {
            ". Recent iPhone HEIC files with gain maps may require libheif 1.18 or newer"
        } else {
            ""
        };
        Err(format!("could not {action}: {detail}{hint}"))
    }
}

struct Library(NonNull<c_void>);

impl Library {
    fn open() -> Result<Self, String> {
        let handle = unsafe { libc::dlopen(c"libheif.so.1".as_ptr(), libc::RTLD_NOW) };
        NonNull::new(handle).map(Self).ok_or_else(|| {
            "HEIC decoding on Linux requires libheif.so.1 (install your distribution's libheif package)"
                .to_owned()
        })
    }

    fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        let address = unsafe { libc::dlsym(self.0.as_ptr(), name.as_ptr()) };
        if address.is_null() {
            Err(format!(
                "installed libheif is missing {}",
                name.to_string_lossy()
            ))
        } else {
            Ok(address)
        }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

macro_rules! heif_api {
    ($($symbol:ident: $function:ty),+ $(,)?) => {
        struct HeifApi {
            get_security_limits: Option<GetSecurityLimits>,
            $($symbol: $function),+
        }

        impl HeifApi {
            fn load() -> Result<Self, String> {
                let library = Library::open()?;
                let api = Self {
                    get_security_limits: library.symbol(c"heif_context_get_security_limits")
                        .ok()
                        .map(|address| unsafe { std::mem::transmute::<*mut c_void, GetSecurityLimits>(address) }),
                    $($symbol: {
                        let name = CStr::from_bytes_with_nul(
                            concat!("heif_", stringify!($symbol), "\0").as_bytes(),
                        ).unwrap();
                        let address = library.symbol(name)?;
                        // POSIX dlsym can return a function address. Each type below
                        // matches the signature of its libheif symbol.
                        unsafe { std::mem::transmute::<*mut c_void, $function>(address) }
                    }),+
                };
                // Initialization loads dynamically packaged HEVC plugins.
                unsafe { (api.init)(ptr::null_mut()) }.check("initialize libheif")?;
                // Keep the library and its plugins loaded for the lifetime of the process.
                std::mem::forget(library);
                Ok(api)
            }
        }
    };
}

heif_api! {
    init: unsafe extern "C" fn(*mut c_void) -> HeifError,
    context_alloc: unsafe extern "C" fn() -> *mut HeifContext,
    context_free: unsafe extern "C" fn(*mut HeifContext),
    context_set_maximum_image_size_limit: unsafe extern "C" fn(*mut HeifContext, c_int),
    context_set_max_decoding_threads: unsafe extern "C" fn(*mut HeifContext, c_int),
    context_read_from_memory_without_copy:
        unsafe extern "C" fn(*mut HeifContext, *const c_void, usize, *const c_void) -> HeifError,
    context_get_primary_image_handle:
        unsafe extern "C" fn(*mut HeifContext, *mut *mut HeifImageHandle) -> HeifError,
    image_handle_release: unsafe extern "C" fn(*const HeifImageHandle),
    image_handle_get_width: unsafe extern "C" fn(*const HeifImageHandle) -> c_int,
    image_handle_get_height: unsafe extern "C" fn(*const HeifImageHandle) -> c_int,
    image_handle_get_ispe_width: unsafe extern "C" fn(*const HeifImageHandle) -> c_int,
    image_handle_get_ispe_height: unsafe extern "C" fn(*const HeifImageHandle) -> c_int,
    decode_image: unsafe extern "C" fn(
        *const HeifImageHandle, *mut *mut HeifImage, c_int, c_int, *const c_void,
    ) -> HeifError,
    image_release: unsafe extern "C" fn(*const HeifImage),
    image_get_width: unsafe extern "C" fn(*const HeifImage, c_int) -> c_int,
    image_get_height: unsafe extern "C" fn(*const HeifImage, c_int) -> c_int,
    image_get_plane_readonly: unsafe extern "C" fn(*const HeifImage, c_int, *mut c_int) -> *const u8,
    image_scale_image: unsafe extern "C" fn(
        *const HeifImage, *mut *mut HeifImage, c_int, c_int, *const c_void,
    ) -> HeifError,
}

struct Owned<P: Copy> {
    ptr: P,
    release: unsafe extern "C" fn(P),
}

impl<P: Copy> Drop for Owned<P> {
    fn drop(&mut self) {
        // The pointer was returned by libheif and this guard owns its release.
        unsafe { (self.release)(self.ptr) };
    }
}

impl HeifApi {
    fn set_source_limit(&self, context: &Owned<*mut HeifContext>, max_pixels: u64) {
        if let Some(get_limits) = self.get_security_limits {
            unsafe {
                // The context owns this struct and the decoder has exclusive access to it here.
                let limits = get_limits(context.ptr);
                if !limits.is_null() && (*limits).version >= 1 {
                    let limit = &mut (*limits).max_image_size_pixels;
                    if *limit == 0 || *limit > max_pixels {
                        *limit = max_pixels;
                    }
                    return;
                }
            }
        }
        unsafe {
            // Older versions only support a side limit, exclusive for grid sizes.
            (self.context_set_maximum_image_size_limit)(context.ptr, MAX_SIDE as c_int + 1);
        }
    }

    fn rgb_dimensions(
        &self,
        image: &Owned<*const HeifImage>,
        max_pixels: u64,
    ) -> Result<(u32, u32), String> {
        unsafe {
            checked_source_dimensions(
                i64::from((self.image_get_width)(image.ptr, CHANNEL_INTERLEAVED)),
                i64::from((self.image_get_height)(image.ptr, CHANNEL_INTERLEAVED)),
                max_pixels,
            )
        }
    }
}

pub(super) fn decode(
    data: &[u8],
    target: Option<(u32, u32)>,
    max_source_pixels: u64,
) -> Result<RgbImage, String> {
    static API: OnceLock<Result<HeifApi, String>> = OnceLock::new();
    let api = API
        .get_or_init(HeifApi::load)
        .as_ref()
        .map_err(Clone::clone)?;
    let context_ptr = unsafe { (api.context_alloc)() };
    if context_ptr.is_null() {
        return Err("could not allocate HEIC context".to_owned());
    }
    let context = Owned {
        ptr: context_ptr,
        release: api.context_free,
    };
    api.set_source_limit(&context, max_source_pixels);
    unsafe {
        // Decode grid tiles serially to limit concurrent native allocations.
        (api.context_set_max_decoding_threads)(context.ptr, 0);
        // libheif borrows the encoded bytes until the context and its handles are freed.
        (api.context_read_from_memory_without_copy)(
            context.ptr,
            data.as_ptr().cast(),
            data.len(),
            ptr::null(),
        )
    }
    .check("read HEIC")?;

    let mut handle = ptr::null_mut();
    unsafe { (api.context_get_primary_image_handle)(context.ptr, &mut handle) }
        .check("find the primary HEIC image")?;
    if handle.is_null() {
        return Err("could not find the primary HEIC image".to_owned());
    }
    let handle = Owned {
        ptr: handle.cast_const(),
        release: api.image_handle_release,
    };
    unsafe {
        // Check both coded and displayed sizes so a crop cannot hide a large allocation.
        checked_source_dimensions(
            i64::from((api.image_handle_get_ispe_width)(handle.ptr)),
            i64::from((api.image_handle_get_ispe_height)(handle.ptr)),
            max_source_pixels,
        )?;
        checked_source_dimensions(
            i64::from((api.image_handle_get_width)(handle.ptr)),
            i64::from((api.image_handle_get_height)(handle.ptr)),
            max_source_pixels,
        )?;
    }

    let mut decoded = ptr::null_mut();
    unsafe {
        // Default options apply HEIF crop, rotation and mirroring to the primary image.
        (api.decode_image)(
            handle.ptr,
            &mut decoded,
            COLORSPACE_RGB,
            CHROMA_INTERLEAVED_RGB,
            ptr::null(),
        )
    }
    .check("decode the primary HEIC image")?;
    if decoded.is_null() {
        return Err("libheif returned no decoded image".to_owned());
    }
    let mut image = Owned {
        ptr: decoded.cast_const(),
        release: api.image_release,
    };
    let mut dimensions = api.rgb_dimensions(&image, max_source_pixels)?;

    if let Some((width, height)) = target {
        // libheif decodes the full source internally. Resize the borrowed RGB plane to
        // avoid allocating a second source-sized buffer in Rust or March.
        if u64::from(dimensions.0) * u64::from(height) > MAX_PIXELS {
            dimensions = bounded_preview(dimensions, height);
            let mut scaled = ptr::null_mut();
            unsafe {
                (api.image_scale_image)(
                    image.ptr,
                    &mut scaled,
                    dimensions.0 as c_int,
                    dimensions.1 as c_int,
                    ptr::null(),
                )
            }
            .check("scale the HEIC image")?;
            if scaled.is_null() {
                return Err("libheif returned no scaled image".to_owned());
            }
            image = Owned {
                ptr: scaled.cast_const(),
                release: api.image_release,
            };
            dimensions = api.rgb_dimensions(&image, MAX_PIXELS)?;
        }
        let plane = RgbPlane::new(&image, api, dimensions)?;
        if dimensions != (width, height) {
            return resize_to(&plane, width, height);
        }
        return plane.to_image();
    }

    RgbPlane::new(&image, api, dimensions)?.to_image()
}

fn bounded_preview((width, height): (u32, u32), target_height: u32) -> (u32, u32) {
    // Bound the native nearest-neighbor preview and the subsequent Triangle scratch buffer.
    let pixels = u64::from(width) * u64::from(height);
    let scale = (MAX_PIXELS as f64 / pixels as f64).sqrt().min(1.0);
    let width_limit = (MAX_PIXELS / u64::from(target_height)) as u32;
    let preview_width = ((f64::from(width) * scale) as u32).min(width_limit).max(1);
    let preview_height = (u64::from(height) * u64::from(preview_width) / u64::from(width)).max(1);
    (preview_width, preview_height as u32)
}

struct RgbPlane<'a> {
    _image: &'a Owned<*const HeifImage>,
    pixels: *const u8,
    stride: usize,
    width: u32,
    height: u32,
}

impl<'a> RgbPlane<'a> {
    fn new(
        image: &'a Owned<*const HeifImage>,
        api: &HeifApi,
        (width, height): (u32, u32),
    ) -> Result<Self, String> {
        let mut stride = 0;
        let pixels =
            unsafe { (api.image_get_plane_readonly)(image.ptr, CHANNEL_INTERLEAVED, &mut stride) };
        if pixels.is_null() || stride < (width * 3) as c_int {
            return Err("invalid RGB plane returned by libheif".to_owned());
        }
        let stride = stride as usize;
        if stride > (isize::MAX as usize) / height as usize {
            return Err("HEIC RGB plane exceeds addressable size".to_owned());
        }
        Ok(Self {
            _image: image,
            pixels,
            stride,
            width,
            height,
        })
    }

    fn row(&self, y: u32) -> &[u8] {
        assert!(y < self.height);
        // libheif guarantees the stride and visible RGB bytes for the lifetime of the image.
        // Only borrow the initialized part of each row, skipping any alignment padding.
        unsafe {
            slice::from_raw_parts(
                self.pixels.add(y as usize * self.stride),
                self.width as usize * 3,
            )
        }
    }

    fn to_image(&self) -> Result<RgbImage, String> {
        let mut pixels = Vec::with_capacity(self.width as usize * self.height as usize * 3);
        for y in 0..self.height {
            pixels.extend_from_slice(self.row(y));
        }
        RgbImage::from_raw(self.width, self.height, pixels)
            .ok_or_else(|| "invalid packed HEIC RGB image".to_owned())
    }
}

impl GenericImageView for RgbPlane<'_> {
    type Pixel = Rgb<u8>;

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        let start = x as usize * 3;
        let row = self.row(y);
        Rgb([row[start], row[start + 1], row[start + 2]])
    }
}
