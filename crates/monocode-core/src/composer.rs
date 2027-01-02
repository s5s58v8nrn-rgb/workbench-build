//! Composer tokens and turn preparation, independent of the UI.
use crate::{files::ProjectFile, skills::DiscoveredSkill};
use std::{
    io::Read,
    ops::Range,
    path::{Path, PathBuf},
};

pub const MAX_ATTACHMENTS: usize = 20;
pub const MAX_EMBED_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum encoded file size accepted by bounded image decoders.
pub const MAX_IMAGE_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum source dimension allowed before decoding starts.
pub const MAX_SOURCE_SIDE: u32 = 32_768;
/// Maximum source pixels allowed (64 MP; covers 48 MP photos for thumbnail
/// downsampling while rejecting 100 MP decompression bombs).
pub const MAX_SOURCE_PIXELS: u64 = 64_000_000;
/// Maximum GPU texture side.
pub const MAX_OUTPUT_SIDE: u32 = 16_384;
/// Maximum simultaneous image decodes across all preview/cache entry points.
pub const MAX_CONCURRENT_DECODES: usize = 4;

struct DecodePool {
    tx: async_channel::Sender<()>,
    rx: async_channel::Receiver<()>,
}

fn decode_pool() -> &'static DecodePool {
    static POOL: std::sync::OnceLock<DecodePool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let (tx, rx) = async_channel::bounded(MAX_CONCURRENT_DECODES);
        for _ in 0..MAX_CONCURRENT_DECODES {
            let _ = tx.try_send(());
        }
        DecodePool { tx, rx }
    })
}

/// RAII permit capping simultaneous image decodes across the process.
pub struct DecodePermit {
    _private: (),
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        let _ = decode_pool().tx.try_send(());
    }
}

/// Acquire a decode slot asynchronously without blocking an executor thread.
pub async fn acquire_decode_permit() -> DecodePermit {
    let _ = decode_pool().rx.recv().await;
    DecodePermit { _private: () }
}

/// Acquire a decode slot synchronously on a worker thread.
pub fn acquire_decode_permit_blocking() -> DecodePermit {
    let _ = decode_pool().rx.recv_blocking();
    DecodePermit { _private: () }
}

/// Read an image file up to [`MAX_IMAGE_FILE_BYTES`], rejecting larger files
/// before allocating their full contents.
pub fn read_image_file_bounded(path: &Path) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX_IMAGE_FILE_BYTES + 1).read_to_end(&mut data))
        .map_err(|error| error.to_string())?;
    if data.len() as u64 > MAX_IMAGE_FILE_BYTES {
        return Err("Image is larger than 32 MB.".into());
    }
    Ok(data)
}

fn validate_dimensions(width: u32, height: u32) -> Result<(u32, u32), String> {
    if width == 0 || height == 0 {
        return Err("Image has zero dimensions.".into());
    }
    if width > MAX_SOURCE_SIDE || height > MAX_SOURCE_SIDE {
        return Err(format!(
            "Image dimensions {width}x{height} exceed maximum side {MAX_SOURCE_SIDE}."
        ));
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > MAX_SOURCE_PIXELS {
        return Err(format!(
            "Image pixel count {pixels} exceeds maximum {MAX_SOURCE_PIXELS}."
        ));
    }
    Ok((width, height))
}

/// Read and validate an image's oriented display dimensions from its header
/// without decoding pixel data.
pub fn probe_image_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    #[cfg(target_os = "macos")]
    if let Some((width, height)) = imageio::probe_dimensions(bytes) {
        return validate_dimensions(width, height);
    }
    use image::ImageDecoder as _;
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    let (width, height) = decoder.dimensions();
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let (width, height) = match orientation {
        image::metadata::Orientation::Rotate90
        | image::metadata::Orientation::Rotate270
        | image::metadata::Orientation::Rotate90FlipH
        | image::metadata::Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    };
    validate_dimensions(width, height)
}

/// Whether `bytes` is a multi-frame animated GIF or WebP.
pub fn is_animated_image(bytes: &[u8]) -> bool {
    match image::guess_format(bytes) {
        Ok(image::ImageFormat::WebP) => {
            image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes))
                .map(|decoder| decoder.has_animation())
                .unwrap_or(false)
        }
        Ok(image::ImageFormat::Gif) => {
            #[cfg(target_os = "macos")]
            if let Some(count) = imageio::frame_count(bytes) {
                return count > 1;
            }
            use image::AnimationDecoder as _;
            image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))
                .map(|decoder| decoder.into_frames().take(2).count() > 1)
                .unwrap_or(false)
        }
        _ => false,
    }
}

/// The inverse of [`append_selection_quote`] for display: a message that opens
/// with a `> ` quote block followed by the user's own words, split into the
/// quoted text (markers removed) and those words. `None` when the message has
/// no leading quote or nothing besides it, so it is shown as written.
pub fn split_leading_quote(message: &str) -> Option<(String, String)> {
    let normalized = message.replace("\r\n", "\n");
    let mut quote = Vec::new();
    let mut rest = None;
    let mut offset = 0;
    for line in normalized.split_inclusive('\n') {
        let bare = line.trim_end_matches('\n');
        if let Some(body) = bare.strip_prefix('>') {
            quote.push(body.strip_prefix(' ').unwrap_or(body).trim_end());
            offset += line.len();
        } else {
            rest = Some(&normalized[offset..]);
            break;
        }
    }
    let rest = rest?.trim();
    let quote = quote.join("\n").trim().to_owned();
    (!quote.is_empty() && !rest.is_empty()).then(|| (quote, rest.to_owned()))
}

/// quoteDraft.ts: append selected rendered text without replacing a live draft.
pub fn append_selection_quote(draft: &str, text: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = normalized.trim();
    if text.is_empty() {
        return draft.into();
    }
    let quote = text
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let separator = if draft.is_empty() || draft.ends_with("\n\n") {
        ""
    } else if draft.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    format!("{draft}{separator}{quote}\n\n")
}

#[cfg(test)]
mod quote_tests {
    use super::*;
    #[test]
    fn quote_preserves_existing_draft_blank_lines_and_unicode() {
        assert_eq!(
            append_selection_quote("draft", " one\r\n\r\ncafé 🙂 "),
            "draft\n\n> one\n>\n> café 🙂\n\n"
        );
        assert_eq!(append_selection_quote("draft\n", "x"), "draft\n\n> x\n\n");
        assert_eq!(append_selection_quote("draft\n\n", "x"), "draft\n\n> x\n\n");
        assert_eq!(append_selection_quote("unchanged", " \r\n "), "unchanged");
    }
    #[test]
    fn a_quoted_follow_up_splits_into_the_quote_and_the_users_words() {
        let sent = append_selection_quote("", "我已经并行启动了两个子代理\n\n请稍等") + "结果呢";
        assert_eq!(
            split_leading_quote(&sent),
            Some((
                "我已经并行启动了两个子代理\n\n请稍等".into(),
                "结果呢".into()
            ))
        );
        assert_eq!(
            split_leading_quote("> a\r\n> b\r\n\r\nreply"),
            Some(("a\nb".into(), "reply".into()))
        );
    }
    #[test]
    fn messages_without_a_leading_quote_or_words_are_left_alone() {
        assert_eq!(split_leading_quote("结果呢"), None);
        assert_eq!(split_leading_quote("see\n> later quote"), None);
        assert_eq!(split_leading_quote("> only a quote\n"), None);
        assert_eq!(split_leading_quote(">\n\nwords"), None);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Skill,
    Mention,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub trigger: Trigger,
    pub range: Range<usize>,
    pub query: String,
}

/// Byte offsets match the native editor. A trigger must start on a word boundary;
/// paths, URLs, emails, selections and IME marked text never become commands.
pub fn token_at(text: &str, cursor: usize) -> Option<Token> {
    if !text.is_char_boundary(cursor) {
        return None;
    }
    let start = text[..cursor]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(i, c)| i + c.len_utf8());
    let fragment = &text[start..cursor];
    let trigger = match fragment.chars().next()? {
        '/' => Trigger::Skill,
        '@' => Trigger::Mention,
        _ => return None,
    };
    let query = &fragment[1..];
    if query.contains(['@', '\n', '\r'])
        || (trigger == Trigger::Skill && query.contains(['/', '.', '\\']))
    {
        return None;
    }
    if text[..start]
        .lines()
        .last()
        .is_some_and(|line| line.trim_start().starts_with('>'))
    {
        return None;
    }
    let end = text[cursor..]
        .find(char::is_whitespace)
        .map_or(text.len(), |i| cursor + i);
    Some(Token {
        trigger,
        range: start..end,
        query: query.to_owned(),
    })
}

pub fn consume_command<'a>(text: &'a str, command: &str) -> Option<&'a str> {
    let text = text.trim_start();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    text[..end]
        .eq_ignore_ascii_case(&format!("/{command}"))
        .then(|| text[end..].trim_start())
}

/// Prefer leaf and consecutive matches, then a compact fuzzy subsequence.
pub fn score(query: &str, value: &str) -> Option<i64> {
    let query = query.to_lowercase();
    let value = value.to_lowercase();
    if query.is_empty() {
        return Some(0);
    }
    if value == query {
        return Some(10_000);
    }
    let leaf = value.rsplit('/').next().unwrap_or(&value);
    if leaf.starts_with(&query) {
        return Some(5_000 - value.len() as i64);
    }
    if let Some(at) = value.find(&query) {
        return Some(3_000 - at as i64 - value.len() as i64);
    }
    let mut rest = value.as_str();
    let mut gaps = 0;
    for ch in query.chars() {
        let at = rest.find(ch)?;
        gaps += at;
        rest = &rest[at + ch.len_utf8()..];
    }
    Some(1_000 - gaps as i64 - value.len() as i64)
}
pub fn rank_files<'a>(files: &'a [ProjectFile], query: &str, limit: usize) -> Vec<&'a ProjectFile> {
    let mut matches: Vec<_> = files
        .iter()
        .filter_map(|f| score(query, &f.relative).map(|s| (s, f)))
        .collect();
    matches.sort_unstable_by(|(a, x), (b, y)| b.cmp(a).then_with(|| x.relative.cmp(&y.relative)));
    matches.truncate(limit);
    matches.into_iter().map(|(_, file)| file).collect()
}
/// Folders cannot travel as attachments (they have no single body to embed),
/// so drops and pastes split them out and the composer cites them by path.
///
/// This stats every path, which can block for seconds on a network volume or
/// an iCloud placeholder: call it (or [`classify_drop`]) off the UI thread.
pub fn split_folders(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    paths.into_iter().partition(|path| !path.is_dir())
}
/// A drop or paste sorted off the UI thread: folders to cite by path, and
/// the new files once they pass validation alongside the existing ones.
#[derive(Debug, PartialEq)]
pub struct ClassifiedDrop {
    pub folders: Vec<PathBuf>,
    pub files: Result<Vec<PathBuf>, String>,
}
/// Splits `incoming` into folders and files and validates the new files with
/// `existing`. Every path is stat'ed, so run it on a background executor.
pub fn classify_drop(existing: &[PathBuf], incoming: Vec<PathBuf>) -> ClassifiedDrop {
    let (candidates, folders) = split_folders(incoming);
    let mut files: Vec<PathBuf> = Vec::new();
    for path in candidates {
        if !existing.contains(&path) && !files.contains(&path) {
            files.push(path);
        }
    }
    let files = if files.is_empty() {
        Ok(files)
    } else {
        let mut all = existing.to_vec();
        all.extend(files.iter().cloned());
        validate_attachments(&all).map(|_| files)
    };
    ClassifiedDrop { folders, files }
}
/// The composer text that cites a dropped folder, quoted when it has spaces.
pub fn folder_reference(path: &Path) -> String {
    mention_text(&path.to_string_lossy())
}
/// The count limit alone, without touching the file system.
pub fn check_attachment_count(count: usize) -> Result<(), String> {
    if count > MAX_ATTACHMENTS {
        return Err(format!("Attach up to {MAX_ATTACHMENTS} files at a time."));
    }
    Ok(())
}
pub fn validate_attachments(paths: &[PathBuf]) -> Result<(), String> {
    check_attachment_count(paths.len())?;
    let mut total = 0;
    for path in paths {
        let meta = path
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a file.", path.display()));
        }
        total += meta.len();
        if total > MAX_EMBED_BYTES {
            return Err("Attachments must total 20 MB or less.".into());
        }
    }
    Ok(())
}
pub fn image_mime(path: &Path) -> Option<&'static str> {
    match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}
pub fn image_data(path: &Path) -> Result<String, String> {
    use base64::Engine;
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_EMBED_BYTES + 1).read_to_end(&mut data))
        .map_err(|e| e.to_string())?;
    if data.len() as u64 > MAX_EMBED_BYTES {
        return Err("Image is larger than 20 MB.".into());
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(data))
}
/// Decode a saved desktop image attachment off the UI thread.
pub fn decode_image_data(data: &str) -> Result<Vec<u8>, String> {
    if crate::remote::attachments::is_attachment_source(data) {
        return crate::remote::attachments::read_attachment_source(data);
    }
    use base64::Engine;
    let data = data
        .strip_prefix("data:")
        .and_then(|data| data.split_once(',').map(|(_, data)| data))
        .unwrap_or(data);
    if data.len() as u64 > MAX_EMBED_BYTES.div_ceil(3) * 4 {
        return Err("Image is larger than 20 MB.".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_EMBED_BYTES {
        return Err("Image is larger than 20 MB.".into());
    }
    Ok(bytes)
}
#[derive(Clone, Copy)]
enum ResizeMode {
    /// Shorter side covers `side`, never upscaling.
    Cover(u32),
    /// Longer side fits inside `side`, never upscaling.
    Fit(u32),
}

fn target_dimensions(width: u32, height: u32, mode: ResizeMode) -> (u32, u32) {
    let scale = match mode {
        ResizeMode::Cover(side) => {
            let short = width.min(height).max(1);
            f64::from(side) / f64::from(short)
        }
        ResizeMode::Fit(side) => {
            let long = width.max(height).max(1);
            f64::from(side) / f64::from(long)
        }
    };
    let (mut target_w, mut target_h) = if scale < 1. {
        (
            ((f64::from(width) * scale).round() as u32).max(1),
            ((f64::from(height) * scale).round() as u32).max(1),
        )
    } else {
        (width, height)
    };
    let longest = target_w.max(target_h);
    if longest > MAX_OUTPUT_SIDE {
        let clamp_scale = f64::from(MAX_OUTPUT_SIDE) / f64::from(longest);
        target_w = ((f64::from(target_w) * clamp_scale).round() as u32).clamp(1, MAX_OUTPUT_SIDE);
        target_h = ((f64::from(target_h) * clamp_scale).round() as u32).clamp(1, MAX_OUTPUT_SIDE);
    }
    (target_w, target_h)
}

/// Shrink an attachment until its shorter side just covers `side` pixels, so a
/// chip never holds a full screenshot in memory. BGRA, as GPU sprites expect.
/// Applies EXIF orientation, validates header bounds, and limits concurrency.
pub fn thumbnail_bgra(bytes: &[u8], side: u32) -> Result<image::RgbaImage, String> {
    let permit = acquire_decode_permit_blocking();
    thumbnail_bgra_permitted(bytes, side, &permit)
}

/// Like [`thumbnail_bgra`], for callers already holding a [`DecodePermit`].
pub fn thumbnail_bgra_permitted(
    bytes: &[u8],
    side: u32,
    _permit: &DecodePermit,
) -> Result<image::RgbaImage, String> {
    decode_bgra_bounded(bytes, ResizeMode::Cover(side))
}

/// Shrink an image until its longer side fits `side` pixels, keeping its
/// shape, for photos shown whole rather than cropped into a chip. BGRA.
/// Applies EXIF orientation, validates header bounds, and limits concurrency.
pub fn fit_bgra(bytes: &[u8], side: u32) -> Result<image::RgbaImage, String> {
    let permit = acquire_decode_permit_blocking();
    fit_bgra_permitted(bytes, side, &permit)
}

/// Like [`fit_bgra`], for callers already holding a [`DecodePermit`].
pub fn fit_bgra_permitted(
    bytes: &[u8],
    side: u32,
    _permit: &DecodePermit,
) -> Result<image::RgbaImage, String> {
    decode_bgra_bounded(bytes, ResizeMode::Fit(side))
}

/// Decode an AVIF image on macOS via ImageIO thumbnail downsampling directly
/// into compact PNG bytes, avoiding huge uncompressed TIFF intermediates.
#[cfg(target_os = "macos")]
pub fn decode_avif_to_png(bytes: &[u8], max_side: u32) -> Result<(Vec<u8>, u32, u32), String> {
    let permit = acquire_decode_permit_blocking();
    let mut bgra = fit_bgra_permitted(bytes, max_side, &permit)?;
    let (width, height) = bgra.dimensions();
    for pixel in bgra.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    let mut png = Vec::new();
    bgra.write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|error| error.to_string())?;
    Ok((png, width, height))
}

fn decode_bgra_bounded(bytes: &[u8], mode: ResizeMode) -> Result<image::RgbaImage, String> {
    let (width, height) = probe_image_dimensions(bytes)?;
    let (target_w, target_h) = target_dimensions(width, height, mode);
    #[cfg(target_os = "macos")]
    {
        let max_side = target_w.max(target_h);
        if let Some(image) = imageio::decode_thumbnail_bgra(bytes, max_side) {
            return Ok(if image.dimensions() == (target_w, target_h) {
                image
            } else {
                image::imageops::thumbnail(&image, target_w, target_h)
            });
        }
    }
    decode_software_bgra(bytes, target_w, target_h)
}

fn decode_software_bgra(
    bytes: &[u8],
    target_w: u32,
    target_h: u32,
) -> Result<image::RgbaImage, String> {
    use image::ImageDecoder as _;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(300 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut image =
        image::DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    image.apply_orientation(orientation);
    let mut rgba = if (image.width(), image.height()) != (target_w, target_h) {
        image.thumbnail_exact(target_w, target_h)
    } else {
        image
    }
    .into_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(rgba)
}

#[cfg(target_os = "macos")]
mod imageio {
    use std::ffi::c_void;
    use std::ptr;

    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFDataRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type CFIndex = isize;
    type CFNumberType = isize;
    type CGImageSourceRef = *const c_void;
    type CGImageRef = *const c_void;
    type CGColorSpaceRef = *const c_void;
    type CGContextRef = *mut c_void;

    const K_CF_NUMBER_SINT64_TYPE: CFNumberType = 4;
    const K_CG_IMAGE_ALPHA_PREMULTIPLIED_FIRST: u32 = 2;
    const K_CG_BITMAP_BYTE_ORDER_32_LITTLE: u32 = 2 << 12;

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
    #[repr(C)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CFBooleanRef;
        static kCFBooleanFalse: CFBooleanRef;
        static kCFAllocatorNull: CFAllocatorRef;
        static kCFTypeDictionaryKeyCallBacks: u8;
        static kCFTypeDictionaryValueCallBacks: u8;
        fn CFDataCreateWithBytesNoCopy(
            allocator: CFAllocatorRef,
            bytes: *const u8,
            length: CFIndex,
            bytes_deallocator: CFAllocatorRef,
        ) -> CFDataRef;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: CFIndex,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFDictionaryRef;
        fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
        fn CFNumberCreate(
            allocator: CFAllocatorRef,
            the_type: CFNumberType,
            value_ptr: *const c_void,
        ) -> CFNumberRef;
        fn CFNumberGetValue(
            number: CFNumberRef,
            the_type: CFNumberType,
            value_ptr: *mut c_void,
        ) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "ImageIO", kind = "framework")]
    extern "C" {
        static kCGImageSourceShouldCache: CFStringRef;
        static kCGImageSourceShouldCacheImmediately: CFStringRef;
        static kCGImageSourceCreateThumbnailFromImageAlways: CFStringRef;
        static kCGImageSourceCreateThumbnailWithTransform: CFStringRef;
        static kCGImageSourceThumbnailMaxPixelSize: CFStringRef;
        static kCGImagePropertyPixelWidth: CFStringRef;
        static kCGImagePropertyPixelHeight: CFStringRef;
        static kCGImagePropertyOrientation: CFStringRef;
        fn CGImageSourceCreateWithData(
            data: CFDataRef,
            options: CFDictionaryRef,
        ) -> CGImageSourceRef;
        fn CGImageSourceGetCount(isrc: CGImageSourceRef) -> usize;
        fn CGImageSourceCopyPropertiesAtIndex(
            isrc: CGImageSourceRef,
            index: usize,
            options: CFDictionaryRef,
        ) -> CFDictionaryRef;
        fn CGImageSourceCreateThumbnailAtIndex(
            isrc: CGImageSourceRef,
            index: usize,
            options: CFDictionaryRef,
        ) -> CGImageRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        static kCGColorSpaceSRGB: CFStringRef;
        fn CGImageGetWidth(image: CGImageRef) -> usize;
        fn CGImageGetHeight(image: CGImageRef) -> usize;
        fn CGColorSpaceCreateWithName(name: CFStringRef) -> CGColorSpaceRef;
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGBitmapContextCreate(
            data: *mut c_void,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
        ) -> CGContextRef;
        fn CGContextDrawImage(c: CGContextRef, rect: CGRect, image: CGImageRef);
    }

    struct CfOwned(CFTypeRef);
    impl CfOwned {
        fn new(ptr: CFTypeRef) -> Option<Self> {
            // `then_some` would eagerly build and drop a null owner on a
            // failed ImageIO call. CFRelease(NULL) aborts the process.
            (!ptr.is_null()).then(|| Self(ptr))
        }
        fn as_ptr(&self) -> CFTypeRef {
            self.0
        }
    }
    impl Drop for CfOwned {
        fn drop(&mut self) {
            unsafe { CFRelease(self.0) };
        }
    }

    #[test]
    fn null_imageio_results_are_not_released() {
        assert!(CfOwned::new(ptr::null()).is_none());
        assert!(super::fit_bgra(b"not a valid image", 128).is_err());
    }

    fn cf_dict(keys: &[*const c_void], values: &[*const c_void]) -> Option<CfOwned> {
        debug_assert_eq!(keys.len(), values.len());
        CfOwned::new(unsafe {
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as CFIndex,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks).cast(),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks).cast(),
            )
        })
    }

    fn dict_i64(dict: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
        let value = unsafe { CFDictionaryGetValue(dict, key) };
        if value.is_null() {
            return None;
        }
        let mut out: i64 = 0;
        let ok = unsafe {
            CFNumberGetValue(
                value,
                K_CF_NUMBER_SINT64_TYPE,
                ptr::addr_of_mut!(out).cast(),
            )
        };
        (ok != 0).then_some(out)
    }

    struct ImageSource {
        // Declared before `_data` so `CGImageSource` releases before its backing `CFData`.
        source: CfOwned,
        _data: CfOwned,
    }

    fn create_source(bytes: &[u8]) -> Option<ImageSource> {
        if bytes.is_empty() || bytes.len() > isize::MAX as usize {
            return None;
        }
        let data = CfOwned::new(unsafe {
            CFDataCreateWithBytesNoCopy(
                ptr::null(),
                bytes.as_ptr(),
                bytes.len() as CFIndex,
                kCFAllocatorNull,
            )
        })?;
        let source =
            CfOwned::new(unsafe { CGImageSourceCreateWithData(data.as_ptr(), ptr::null()) })?;
        Some(ImageSource {
            source,
            _data: data,
        })
    }

    pub(super) fn frame_count(bytes: &[u8]) -> Option<usize> {
        let image_source = create_source(bytes)?;
        let count = unsafe { CGImageSourceGetCount(image_source.source.as_ptr()) };
        (count > 0).then_some(count)
    }

    pub(super) fn probe_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
        let image_source = create_source(bytes)?;
        if unsafe { CGImageSourceGetCount(image_source.source.as_ptr()) } == 0 {
            return None;
        }
        let opts = unsafe { cf_dict(&[kCGImageSourceShouldCache], &[kCFBooleanFalse]) }?;
        let props = CfOwned::new(unsafe {
            CGImageSourceCopyPropertiesAtIndex(image_source.source.as_ptr(), 0, opts.as_ptr())
        })?;
        let width = u32::try_from(dict_i64(props.as_ptr(), unsafe {
            kCGImagePropertyPixelWidth
        })?)
        .ok()?;
        let height = u32::try_from(dict_i64(props.as_ptr(), unsafe {
            kCGImagePropertyPixelHeight
        })?)
        .ok()?;
        let orientation =
            dict_i64(props.as_ptr(), unsafe { kCGImagePropertyOrientation }).unwrap_or(1);
        Some(if (5..=8).contains(&orientation) {
            (height, width)
        } else {
            (width, height)
        })
    }

    pub(super) fn decode_thumbnail_bgra(bytes: &[u8], max_side: u32) -> Option<image::RgbaImage> {
        let image_source = create_source(bytes)?;
        if unsafe { CGImageSourceGetCount(image_source.source.as_ptr()) } == 0 {
            return None;
        }
        let max_side_i64 = i64::from(max_side.max(1));
        let max_num = CfOwned::new(unsafe {
            CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT64_TYPE,
                ptr::addr_of!(max_side_i64).cast(),
            )
        })?;
        let opts = unsafe {
            cf_dict(
                &[
                    kCGImageSourceCreateThumbnailFromImageAlways,
                    kCGImageSourceCreateThumbnailWithTransform,
                    kCGImageSourceThumbnailMaxPixelSize,
                    kCGImageSourceShouldCache,
                    kCGImageSourceShouldCacheImmediately,
                ],
                &[
                    kCFBooleanTrue,
                    kCFBooleanTrue,
                    max_num.as_ptr(),
                    kCFBooleanFalse,
                    kCFBooleanTrue,
                ],
            )
        }?;
        let cg_image = CfOwned::new(unsafe {
            CGImageSourceCreateThumbnailAtIndex(image_source.source.as_ptr(), 0, opts.as_ptr())
        })?;
        let width = unsafe { CGImageGetWidth(cg_image.as_ptr()) };
        let height = unsafe { CGImageGetHeight(cg_image.as_ptr()) };
        if width == 0
            || height == 0
            || width > super::MAX_OUTPUT_SIDE as usize
            || height > super::MAX_OUTPUT_SIDE as usize
        {
            return None;
        }
        let bytes_per_row = width.checked_mul(4)?;
        let total_bytes = bytes_per_row.checked_mul(height)?;
        let mut buf = vec![0u8; total_bytes];
        let colorspace = CfOwned::new(unsafe {
            let srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
            if srgb.is_null() {
                CGColorSpaceCreateDeviceRGB()
            } else {
                srgb
            }
        })?;
        let ctx = CfOwned::new(unsafe {
            CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                width,
                height,
                8,
                bytes_per_row,
                colorspace.as_ptr(),
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_FIRST | K_CG_BITMAP_BYTE_ORDER_32_LITTLE,
            )
            .cast()
        })?;
        unsafe {
            CGContextDrawImage(
                ctx.as_ptr().cast_mut(),
                CGRect {
                    origin: CGPoint { x: 0., y: 0. },
                    size: CGSize {
                        width: width as f64,
                        height: height as f64,
                    },
                },
                cg_image.as_ptr(),
            );
        }
        drop(ctx);
        // Unpremultiply semi-transparent pixels back to straight BGRA8 for GPUI.
        for px in buf.chunks_exact_mut(4) {
            let a = px[3];
            if a > 0 && a < 255 {
                let a32 = u32::from(a);
                px[0] = ((u32::from(px[0]) * 255 + a32 / 2) / a32).min(255) as u8;
                px[1] = ((u32::from(px[1]) * 255 + a32 / 2) / a32).min(255) as u8;
                px[2] = ((u32::from(px[2]) * 255 + a32 / 2) / a32).min(255) as u8;
            }
        }
        image::RgbaImage::from_raw(width as u32, height as u32, buf)
    }
}
/// Resolve only exact, boundary-delimited known skill invocations. The original
/// draft remains the visible user message; these instructions travel on the wire.
pub fn prepare_prompt(text: &str, cwd: &str, attachments: &[PathBuf]) -> Result<String, String> {
    validate_attachments(attachments)?;
    let mut blocks = Vec::new();
    let mut context_bytes = 0;
    if text.split_whitespace().any(|word| word.starts_with('/')) {
        for skill in crate::skills::list_skills(cwd.to_owned(), None)? {
            if invoked(text, &skill) {
                let body = read_text(Path::new(&skill.path), 256 * 1024)?;
                context_bytes += body.len();
                if context_bytes > 512 * 1024 {
                    return Err(
                        "Selected skills and attachments exceed the 512 KB text context limit."
                            .into(),
                    );
                }
                blocks.push(format!("## /{}\nSkill location: {}\nFollow this skill's instructions; resolve its relative resources from its directory.\n\n{body}", skill.name, skill.path));
            }
        }
    }
    // Mentions use full project-relative paths, including quoted paths with spaces.
    let mentions = mentions(text);
    for relative in mentions {
        let path = Path::new(cwd).join(&relative);
        if let Ok(path) = path.canonicalize() {
            if Path::new(cwd)
                .canonicalize()
                .is_ok_and(|root| path.starts_with(&root))
                && path.is_file()
            {
                blocks.push(format!("Referenced project file: {}", path.display()));
            } else if Path::new(&relative).is_absolute() && path.is_dir() {
                // Dropped folders are cited by absolute path, not embedded.
                blocks.push(format!("Referenced folder: {}", path.display()));
            }
        }
    }
    for path in attachments {
        let mut block = format!("Attached file: {}", path.display());
        if image_mime(path).is_none() {
            if let Ok(body) = read_text(path, 128 * 1024) {
                if !body.contains('\0') {
                    context_bytes += body.len();
                    if context_bytes > 512 * 1024 {
                        return Err(
                            "Selected skills and attachments exceed the 512 KB text context limit."
                                .into(),
                        );
                    }
                    block.push_str(&format!("\n<attached_file>\n{body}\n</attached_file>"));
                }
            }
        }
        blocks.push(block);
    }
    let text = if text.trim().is_empty() && !attachments.is_empty() {
        "The user attached these files. Use the conversation to determine what to do with them; ask if the intent is unclear."
    } else {
        text
    };
    if blocks.is_empty() {
        Ok(text.to_owned())
    } else {
        Ok(format!("{}\n\n---\n\n{text}", blocks.join("\n\n")))
    }
}
fn invoked(text: &str, skill: &DiscoveredSkill) -> bool {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .any(|line| {
            line.split_whitespace().any(|word| {
                word.strip_prefix('/').is_some_and(|name| {
                    name.trim_end_matches([',', '.', ';', '!', '?']) == skill.name
                })
            })
        })
}
fn read_text(path: &Path, max: usize) -> Result<String, String> {
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(max as u64 + 1).read_to_end(&mut data))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if data.len() > max {
        return Err(format!(
            "{} exceeds the text attachment limit ({max} bytes).",
            path.display()
        ));
    }
    String::from_utf8(data).map_err(|e| e.to_string())
}
pub fn mention_text(relative: &str) -> String {
    if relative.chars().any(char::is_whitespace) {
        format!("@\"{}\"", relative.replace('"', "\\\""))
    } else {
        format!("@{relative}")
    }
}
pub fn highlight_ranges(
    text: &str,
    known: &std::collections::HashSet<String>,
) -> Vec<Range<usize>> {
    highlight_ranges_by(text, |token| known.contains(token))
}
/// Like [`highlight_ranges`], for names kept in more than one place.
pub fn highlight_ranges_by(text: &str, known: impl Fn(&str) -> bool) -> Vec<Range<usize>> {
    static TOKENS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = TOKENS.get_or_init(|| {
        regex::Regex::new(r#"(?m)(?:^|\s)(/[a-z0-9][a-z0-9:-]*|@"(?:\\.|[^"\r\n])*"|@[^\s]+)"#)
            .expect("composer token pattern")
    });
    pattern
        .captures_iter(text)
        .filter_map(|capture| {
            let token = capture.get(1)?;
            if !known(token.as_str()) {
                return None;
            }
            let line_start = text[..token.start()].rfind('\n').map_or(0, |i| i + 1);
            (!text[line_start..token.start()]
                .trim_start()
                .starts_with('>'))
            .then(|| token.range())
        })
        .collect()
}
fn mentions(text: &str) -> Vec<String> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .flat_map(mentions_in_line)
        .collect()
}
fn mentions_in_line(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut chars = text.chars().peekable();
    let mut boundary = true;
    while let Some(c) = chars.next() {
        if c == '@' && boundary {
            let quoted = chars.peek() == Some(&'"');
            if quoted {
                chars.next();
            }
            let mut path = String::new();
            while let Some(&next) = chars.peek() {
                if (quoted && next == '"') || (!quoted && next.is_whitespace()) {
                    break;
                }
                path.push(next);
                chars.next();
            }
            if quoted {
                chars.next();
            }
            result.push(path);
        }
        boundary = c.is_whitespace();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drop_is_classified_and_validated_in_one_off_thread_pass() {
        let root = std::env::temp_dir().join(format!("composer-classify-{}", std::process::id()));
        let folder = root.join("docs");
        std::fs::create_dir_all(&folder).unwrap();
        let old = root.join("old.txt");
        let new = root.join("new.txt");
        std::fs::write(&old, "old").unwrap();
        std::fs::write(&new, "new").unwrap();

        let drop = classify_drop(
            std::slice::from_ref(&old),
            vec![folder.clone(), old.clone(), new.clone(), new.clone()],
        );
        assert_eq!(drop.folders, vec![folder.clone()]);
        assert_eq!(
            drop.files,
            Ok(vec![new.clone()]),
            "known and repeated files are skipped"
        );

        // Only folders: nothing to validate, so nothing can fail.
        let drop = classify_drop(&[PathBuf::from("/missing/old.txt")], vec![folder.clone()]);
        assert_eq!(drop.files, Ok(Vec::new()));

        // A missing file fails validation but its folders are still cited.
        let missing = root.join("missing.txt");
        let drop = classify_drop(&[], vec![folder.clone(), missing.clone()]);
        assert_eq!(drop.folders, vec![folder]);
        assert!(drop.files.unwrap_err().contains("missing.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dropped_folders_become_path_references_not_attachments() {
        let root = std::env::temp_dir().join(format!("composer-folder-{}", std::process::id()));
        let folder = root.join("sample folder");
        std::fs::create_dir_all(&folder).unwrap();
        let file = root.join("note.txt");
        std::fs::write(&file, "hello").unwrap();

        let (files, folders) = split_folders(vec![file.clone(), folder.clone()]);
        assert_eq!(files, vec![file.clone()]);
        assert_eq!(folders, vec![folder.clone()]);
        assert!(validate_attachments(&files).is_ok());
        assert!(validate_attachments(&folders).unwrap_err().contains("is not a file"));

        let reference = folder_reference(&folder);
        assert_eq!(reference, format!("@\"{}\"", folder.display()));
        let prompt = prepare_prompt(
            &format!("Look at {reference}"),
            root.to_str().unwrap(),
            &[],
        )
        .unwrap();
        assert!(prompt.contains(&format!("Referenced folder: {}", folder.canonicalize().unwrap().display())));
        assert!(prompt.ends_with(&format!("Look at {reference}")));
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn thumbnails_cover_the_chip_and_swap_to_bgra() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2738, 1864, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let thumb = thumbnail_bgra(&png, 108).unwrap();
        assert_eq!(thumb.dimensions(), (159, 108));
        assert_eq!(thumb.get_pixel(0, 0).0, [30, 20, 10, 255]);
        let small = thumbnail_bgra(&png, 4000).unwrap();
        assert_eq!(small.dimensions(), (2738, 1864));
        assert!(thumbnail_bgra(b"not an image", 108).is_err());
    }

    #[test]
    fn oversized_image_header_is_rejected_before_decoding() {
        // Minimal valid PNG header claiming 20_000 x 10_000 (200 MP > 64 MP).
        let mut png = Vec::new();
        png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]); // PNG signature
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&20_000u32.to_be_bytes());
        ihdr.extend_from_slice(&10_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
        let crc = crc32_ieee(&ihdr);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc.to_be_bytes());
        // Empty IEND
        let iend_crc = crc32_ieee(b"IEND");
        png.extend_from_slice(&0u32.to_be_bytes());
        png.extend_from_slice(b"IEND");
        png.extend_from_slice(&iend_crc.to_be_bytes());

        assert!(probe_image_dimensions(&png).is_err());
        assert!(thumbnail_bgra(&png, 108).is_err());
        assert!(fit_bgra(&png, 480).is_err());
    }

    #[test]
    fn thumbnails_apply_exif_orientation_consistently() {
        // Build a 40x20 landscape image (top half red, bottom half blue),
        // encode as JPEG, and attach EXIF Orientation = 6 (Rotate 90 CW).
        let mut img = image::RgbImage::new(40, 20);
        for y in 0..20 {
            let color = if y < 10 {
                image::Rgb([240, 20, 20])
            } else {
                image::Rgb([20, 20, 240])
            };
            for x in 0..40 {
                img.put_pixel(x, y, color);
            }
        }
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut jpeg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        let mut oriented = Vec::with_capacity(jpeg.len() + 40);
        oriented.extend_from_slice(&jpeg[..2]);
        // EXIF APP1 payload: "Exif\0\0" + LE TIFF header + 1 IFD entry (Orientation=6).
        let mut app1 = Vec::new();
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(b"II"); // little-endian
        app1.extend_from_slice(&42u16.to_le_bytes());
        app1.extend_from_slice(&8u32.to_le_bytes()); // IFD0 offset
        app1.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
        app1.extend_from_slice(&0x0112u16.to_le_bytes()); // Orientation tag
        app1.extend_from_slice(&3u16.to_le_bytes()); // SHORT
        app1.extend_from_slice(&1u32.to_le_bytes()); // count = 1
        app1.extend_from_slice(&6u16.to_le_bytes()); // value = 6 (90 CW)
        app1.extend_from_slice(&0u16.to_le_bytes()); // padding
        app1.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0
        oriented.extend_from_slice(&[0xFF, 0xE1]);
        oriented.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
        oriented.extend_from_slice(&app1);
        oriented.extend_from_slice(&jpeg[2..]);

        assert_eq!(probe_image_dimensions(&oriented).unwrap(), (20, 40));
        let fitted = fit_bgra(&oriented, 40).unwrap();
        assert_eq!(fitted.dimensions(), (20, 40));
        // After 90 CW rotation, the old top (red) is on the right side (BGRA: high R in [2]),
        // and the old bottom (blue) is on the left side (BGRA: high B in [0]).
        let left = fitted.get_pixel(2, 20).0;
        let right = fitted.get_pixel(17, 20).0;
        assert!(
            left[0] > 180 && left[2] < 80,
            "left should be blue: {left:?}"
        );
        assert!(
            right[2] > 180 && right[0] < 80,
            "right should be red: {right:?}"
        );

        // Software path must agree on orientation too.
        let sw = decode_software_bgra(&oriented, 20, 40).unwrap();
        assert_eq!(sw.dimensions(), (20, 40));
        let sw_right = sw.get_pixel(17, 20).0;
        assert!(
            sw_right[2] > 180 && sw_right[0] < 80,
            "software right should be red: {sw_right:?}"
        );
    }

    #[test]
    fn decode_permit_limits_concurrency_to_max() {
        let mut held = Vec::new();
        for _ in 0..MAX_CONCURRENT_DECODES {
            held.push(acquire_decode_permit_blocking());
        }
        assert!(decode_pool().rx.try_recv().is_err());
        held.pop();
        let next = acquire_decode_permit_blocking();
        drop(next);
        drop(held);
    }

    fn crc32_ieee(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    #[test]
    fn token_boundaries_and_unicode() {
        let text = "漢字 /rev tail";
        assert_eq!(token_at(text, 11).unwrap().range, 7..11);
        assert!(token_at("https://host", 12).is_none());
        assert!(token_at("me@host", 7).is_none());
        assert!(token_at("> /review", 9).is_none());
        assert!(token_at("/tmp/file", 9).is_none());
        assert_eq!(token_at("@src/ma", 7).unwrap().trigger, Trigger::Mention);
    }
    #[test]
    fn replacement_and_commands_have_exact_boundaries() {
        assert_eq!(consume_command(" /PLAN fix this", "plan"), Some("fix this"));
        assert_eq!(consume_command("/plan-extra", "plan"), None);
        assert_eq!(
            mentions("Use @\"src/my file.rs\" and @src/lib.rs"),
            vec!["src/my file.rs", "src/lib.rs"]
        );
        assert_eq!(
            mentions("> @quoted.rs\n  > @also-quoted.rs\nUse @actual.rs"),
            vec!["actual.rs"]
        );
        assert!(score("cpr", "src/composer.rs").is_some());
        assert!(score("xyz", "src/composer.rs").is_none());
    }
    #[test]
    fn skills_and_text_attachments_reach_the_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join(".agents/skills/native-test-skill")).unwrap();
        std::fs::write(
            root.join(".agents/skills/native-test-skill/SKILL.md"),
            "---\nname: native-test-skill\n---\nInspect before edits.",
        )
        .unwrap();
        let file = root.join("context.txt");
        std::fs::write(&file, "useful context").unwrap();
        let prompt =
            prepare_prompt("/native-test-skill do it", root.to_str().unwrap(), &[file]).unwrap();
        assert!(prompt.contains("Inspect before edits."));
        assert!(prompt.contains("useful context"));
        assert!(prompt.ends_with("/native-test-skill do it"));
    }
}
