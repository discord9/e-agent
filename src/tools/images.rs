//! Image decoding/processing shared by `read_image` (crop + downscale) and
//! `compare_images` (pixel diff).
//!
//! Boundaries this module keeps on purpose:
//! - Decoding is bounded twice: a 10 MiB *input* file is not a promise about
//!   the decoded size (a PNG/WebP/GIF decompression bomb is a few KiB), so
//!   every decode is checked against [`MAX_DECODE_SIDE`] /
//!   [`MAX_DECODE_PIXELS`] from the header and given a hard
//!   `image::Limits` allocation budget as well.
//! - GIF and WebP are FIRST-FRAME only: later frames are never composited,
//!   and nothing here animates.
//! - EXIF orientation is NOT applied and no color profile is converted:
//!   pixels are processed exactly as the decoder yields them (PNG/JPEG only
//!   carry such metadata; the crate does not auto-rotate).
//! - Only the session's global, content-addressed image cache is written
//!   (`crate::agent::store_image_bytes`): the workspace and every input file
//!   stay untouched, and no temporary workspace file is created.
//! - An `image` source reads ONE [`crate::agent::ImagePart`] out of the fixed
//!   slice of the request that produced the call (1 = the last one). The
//!   cache path is built from that already-validated 64-char lowercase hex
//!   hash and never from a model-supplied name or hash.

use super::*;

use std::io::Cursor;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use image::{ExtendedColorType, ImageEncoder, ImageFormat, Rgba, RgbaImage};

/// Largest accepted side length, in pixels.
const MAX_DECODE_SIDE: u32 = 12_000;
/// Largest accepted decoded pixel count (RGBA8: 64 MiB of pixels).
const MAX_DECODE_PIXELS: u64 = 16_000_000;
/// Decoder allocation budget (`image::Limits::max_alloc`): the pixel buffer
/// above plus decoder working memory. Decoders that support the limit fail
/// instead of allocating; the header dimension check above is the
/// format-independent gate.
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;

/// Opaque pure black: "unchanged" in a diff image.
const DIFF_UNCHANGED: Rgba<u8> = Rgba([0, 0, 0, 255]);
/// Opaque bright red: "changed" in a diff image.
const DIFF_CHANGED: Rgba<u8> = Rgba([255, 0, 0, 255]);

/// Read one image through the workspace capability with the same extension
/// whitelist and 10 MiB input cap as `read_image`. Returns the MIME type
/// implied by the extension plus the original bytes (never decoded here).
pub(super) fn read_image_file(
    workspace: &Workspace,
    path: &str,
) -> Result<(&'static str, Vec<u8>), String> {
    let mime = crate::agent::image_mime_from_extension(path).ok_or_else(|| {
        format!("unsupported image type for {path}: expected .png, .jpeg/.jpg, .webp, or .gif")
    })?;
    let bytes = workspace.read(path)?;
    if bytes.len() > crate::agent::IMAGE_MAX_BYTES {
        return Err(format!(
            "image {path} is {} bytes, exceeding the {} MiB limit",
            bytes.len(),
            crate::agent::IMAGE_MAX_BYTES / (1024 * 1024)
        ));
    }
    Ok((mime, bytes))
}

/// Store original image bytes unchanged and return the attachment. Used by
/// the path-only `read_image` call: no decode, no re-encode, so the hash is
/// the file's own hash.
pub(super) fn store_bytes(
    store: Option<&Path>,
    bytes: &[u8],
    mime: &str,
) -> Result<crate::agent::ImagePart, String> {
    let store = store.ok_or("no image store: XDG_STATE_HOME or HOME is not set")?;
    let hash = crate::agent::store_image_bytes(store, bytes)?;
    Ok(crate::agent::ImagePart {
        hash,
        mime: mime.into(),
    })
}

/// Store a processed PNG (always `image/png`) and return the attachment.
pub(super) fn store_png(
    store: Option<&Path>,
    png: &[u8],
) -> Result<crate::agent::ImagePart, String> {
    store_bytes(store, png, "image/png")
}

/// An original-pixel crop rectangle with a zero origin. Parsed from the raw
/// JSON as `u64`, so "strictly non-negative" is a real check instead of a
/// silent cast, and bounds-checked against the decoded size before any pixel
/// is touched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Crop {
    pub(super) x: u64,
    pub(super) y: u64,
    pub(super) width: u64,
    pub(super) height: u64,
}

impl Crop {
    /// Convert to decoder coordinates, rejecting anything that is not fully
    /// inside the image (including an overflowing `x + width`).
    fn fit(self, (image_width, image_height): (u32, u32)) -> Result<(u32, u32, u32, u32), String> {
        let inside = self
            .x
            .checked_add(self.width)
            .zip(self.y.checked_add(self.height))
            .is_some_and(|(right, bottom)| {
                right <= u64::from(image_width) && bottom <= u64::from(image_height)
            });
        if !inside {
            return Err(format!(
                "`crop` {{x: {}, y: {}, width: {}, height: {}}} is out of bounds for a {image_width}x{image_height} image (zero-origin original pixels; x + width and y + height must stay inside, with width and height >= 1)",
                self.x, self.y, self.width, self.height
            ));
        }
        // Every field is <= its image dimension, so the casts cannot truncate.
        Ok((
            self.x as u32,
            self.y as u32,
            self.width as u32,
            self.height as u32,
        ))
    }
}

/// Parse the optional `crop` argument. Absent means "no crop"; present must
/// be an object with exactly `x`, `y`, `width`, `height` as non-negative
/// integers and a positive size (unknown fields are rejected so a typo is
/// visible instead of silently ignored).
pub(super) fn parse_crop(arguments: &Value) -> Result<Option<Crop>, String> {
    let Some(value) = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get("crop")
    else {
        return Ok(None);
    };
    let object = value
        .as_object()
        .ok_or("`crop` must be an object with x, y, width, height")?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "x" | "y" | "width" | "height"))
    {
        return Err(format!(
            "`crop` has unknown field `{unknown}`; expected exactly x, y, width, height"
        ));
    }
    let field = |name: &str| -> Result<u64, String> {
        match object.get(name) {
            Some(value) => value
                .as_u64()
                .ok_or_else(|| format!("`crop.{name}` must be a non-negative integer")),
            None => Err(format!("`crop` is missing `{name}`")),
        }
    };
    let crop = Crop {
        x: field("x")?,
        y: field("y")?,
        width: field("width")?,
        height: field("height")?,
    };
    if crop.width == 0 || crop.height == 0 {
        return Err("`crop.width` and `crop.height` must be >= 1".into());
    }
    Ok(Some(crop))
}

/// Parse the optional `max_width` argument: a positive integer, never zero.
pub(super) fn parse_max_width(arguments: &Value) -> Result<Option<u32>, String> {
    let Some(value) = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get("max_width")
    else {
        return Ok(None);
    };
    let value = value
        .as_u64()
        .ok_or("`max_width` must be a positive integer")?;
    if value == 0 {
        return Err("`max_width` must be >= 1".into());
    }
    u32::try_from(value)
        .map(Some)
        .map_err(|_| format!("`max_width` must be <= {}", u32::MAX))
}

/// One side of an image tool's input: a workspace path, or a 1-based
/// reference into the image slice of the request that produced this call
/// (1 = the LAST image of that request).
pub(super) enum Source {
    Path(String),
    Reference { key: &'static str, index: usize },
}

/// The verified input of one image tool call.
pub(super) struct Loaded {
    /// What the result text calls this side: the path, or `image #N`.
    pub(super) label: String,
    /// The referenced attachment for an `image` source: the pass-through case
    /// re-attaches exactly this part without writing the cache.
    pub(super) part: Option<crate::agent::ImagePart>,
    pub(super) mime: String,
    pub(super) bytes: Vec<u8>,
}

impl Source {
    /// Parse `path` XOR `image` (or `before`/`before_image`, …): exactly one
    /// source must be given.
    pub(super) fn parse(
        arguments: &Value,
        path_key: &'static str,
        image_key: &'static str,
    ) -> Result<Self, String> {
        let path = optional_str(arguments, path_key)?;
        let index = parse_image_index(arguments, image_key)?;
        match (path, index) {
            (Some(path), None) => Ok(Self::Path(path.to_owned())),
            (None, Some(index)) => Ok(Self::Reference {
                key: image_key,
                index,
            }),
            (Some(_), Some(_)) => Err(format!(
                "pass exactly one of `{path_key}` or `{image_key}`, not both"
            )),
            (None, None) => Err(format!(
                "pass one of `{path_key}` (a file path) or `{image_key}` (a 1-based reference to an image of this request); neither was given"
            )),
        }
    }

    /// Resolve to the exact bytes to process plus the label for the result.
    /// A path keeps the workspace capability checks; a reference is validated
    /// (hash shape) and verified (cache presence, size cap, hash/content
    /// match) before any decode.
    pub(super) fn load(
        &self,
        workspace: &Workspace,
        store: Option<&Path>,
        images: &[crate::agent::ImagePart],
    ) -> Result<Loaded, String> {
        match self {
            Self::Path(path) => {
                let (mime, bytes) = read_image_file(workspace, path)?;
                Ok(Loaded {
                    label: path.clone(),
                    part: None,
                    mime: mime.to_owned(),
                    bytes,
                })
            }
            Self::Reference { key, index } => {
                let part = select_image(images, *index, key)?;
                let bytes = read_reference(store, part)?;
                Ok(Loaded {
                    label: format!("image #{index}"),
                    mime: part.mime.clone(),
                    part: Some(part.clone()),
                    bytes,
                })
            }
        }
    }
}

/// The `index`-th most recent image of the request (1 = the last one).
fn select_image<'a>(
    images: &'a [crate::agent::ImagePart],
    index: usize,
    key: &str,
) -> Result<&'a crate::agent::ImagePart, String> {
    if images.is_empty() {
        return Err(
            "this request carries no image references: add one in THIS turn (`read_image` or a user attachment) first; numbering covers only the current request"
                .into(),
        );
    }
    if index > images.len() {
        return Err(format!(
            "`{key}` {index} is out of range: this request carries {} image reference(s) and 1 is the last one",
            images.len()
        ));
    }
    Ok(&images[images.len() - index])
}

/// Read a referenced attachment from the global image store through the
/// shared restricted media-cache read (`crate::video::read_media_entry`):
/// the hash must be a 64-char lowercase hex digest (the store's only legal
/// file name), the entry must be a regular file opened with
/// `NOFOLLOW | NONBLOCK` (symlinks, FIFOs, and directories are refused), at
/// most `IMAGE_MAX_BYTES + 1` bytes are read, and the cached bytes must
/// still hash to the hash.
fn read_reference(store: Option<&Path>, part: &crate::agent::ImagePart) -> Result<Vec<u8>, String> {
    let hash = part.hash.as_str();
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(format!(
            "image reference hash `{hash}` is not a 64-character lowercase hex digest"
        ));
    }
    let store = store.ok_or("no image store: XDG_STATE_HOME or HOME is not set")?;
    crate::video::read_media_entry(store, hash, crate::agent::IMAGE_MAX_BYTES)
        .map_err(|error| image_cache_error(hash, error))
}

/// Keep the image-specific cache error wording (missing / oversize / corrupt)
/// while every other refusal from the shared read (symlink, FIFO,
/// non-regular entry, unreadable file) stays an explicit read error.
fn image_cache_error(hash: &str, error: String) -> String {
    if error.contains("missing from the media cache") {
        format!("image {hash} is missing from the image cache: {error}")
    } else if error.contains("is corrupt") {
        format!("image {hash} is corrupt: the cached bytes do not hash to it")
    } else if error.contains("exceeds the") {
        // Never report the truncated byte count (or hash the loaded prefix)
        // for an oversize entry.
        format!(
            "image {hash} exceeds the {} MiB limit",
            crate::agent::IMAGE_MAX_BYTES / (1024 * 1024)
        )
    } else {
        format!("cannot read image {hash} from the image cache: {error}")
    }
}

/// The optional string argument `name`, `None` when absent.
fn optional_str<'a>(arguments: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get(name)
    {
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| format!("`{name}` must be a string")),
        None => Ok(None),
    }
}

/// Parse an `image` reference: a positive integer where 1 is the LAST image
/// of this request and 2 the one before it.
fn parse_image_index(arguments: &Value, name: &str) -> Result<Option<usize>, String> {
    let Some(value) = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?
        .get(name)
    else {
        return Ok(None);
    };
    let value = value.as_u64().ok_or_else(|| {
        format!("`{name}` must be a positive integer (1 = the last image in this request)")
    })?;
    if value == 0 {
        return Err(format!(
            "`{name}` must be >= 1 (1 = the last image in this request)"
        ));
    }
    usize::try_from(value)
        .map(Some)
        .map_err(|_| format!("`{name}` is too large"))
}

/// Reject any argument the tool does not declare: in particular an arbitrary
/// `hash` cannot be smuggled in as an image source.
pub(super) fn reject_unknown(arguments: &Value, allowed: &[&str]) -> Result<(), String> {
    let object = arguments
        .as_object()
        .ok_or("tool arguments must be a JSON object")?;
    match object.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(unknown) => Err(format!(
            "unknown argument `{unknown}`; expected one of {allowed:?}"
        )),
        None => Ok(()),
    }
}

/// A processed `read_image` result: the PNG to store plus the sizes to
/// report. `cropped` / `resized` are `Some` only for a requested step.
pub(super) struct Processed {
    pub(super) png: Vec<u8>,
    pub(super) original: (u32, u32),
    pub(super) cropped: Option<(u32, u32)>,
    pub(super) resized: Option<(u32, u32)>,
}

/// Decode, crop, then downscale. The crop rectangle is in ORIGINAL pixels
/// and is applied FIRST; `max_width` then applies to the cropped image and
/// only shrinks it (aspect ratio preserved). The output is always PNG.
pub(super) fn process(
    bytes: &[u8],
    path: &str,
    crop: Option<Crop>,
    max_width: Option<u32>,
) -> Result<Processed, String> {
    let mut image = decode_rgba8(bytes, path)?;
    let original = image.dimensions();
    let mut cropped = None;
    if let Some(crop) = crop {
        let (x, y, width, height) = crop.fit(original)?;
        image = image::imageops::crop_imm(&image, x, y, width, height).to_image();
        cropped = Some(image.dimensions());
    }
    let mut resized = None;
    if let Some(max_width) = max_width {
        let (width, height) = image.dimensions();
        let (target_width, target_height) = fit_width(width, height, max_width);
        if target_width != width {
            image = image::imageops::resize(
                &image,
                target_width,
                target_height,
                image::imageops::FilterType::Triangle,
            );
        }
        resized = Some((target_width, target_height));
    }
    let png = encode_png(&image, path)?;
    Ok(Processed {
        png,
        original,
        cropped,
        resized,
    })
}

/// Aspect-preserving target for `max_width`: never enlarges, never drops
/// below one pixel of height.
fn fit_width(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if width <= max_width {
        return (width, height);
    }
    // Rounded half-up in u64 so a tall narrow image cannot overflow.
    let scaled =
        (u64::from(height) * u64::from(max_width) + u64::from(width) / 2) / u64::from(width);
    let scaled = scaled.max(1);
    (max_width, u32::try_from(scaled).unwrap_or(u32::MAX))
}

/// Decode the first frame of a supported image to RGBA8, bounded by the
/// header dimension cap and the decoder allocation limit.
fn decode_rgba8(bytes: &[u8], path: &str) -> Result<RgbaImage, String> {
    let (width, height) = reader(bytes, path)?
        .into_dimensions()
        .map_err(|error| format!("cannot read the image header of {path}: {error}"))?;
    let pixels = u64::from(width) * u64::from(height);
    if width > MAX_DECODE_SIDE || height > MAX_DECODE_SIDE || pixels > MAX_DECODE_PIXELS {
        return Err(format!(
            "image {path} is {width}x{height} ({pixels} pixels), exceeding the decode limit of {MAX_DECODE_SIDE} pixels per side and {MAX_DECODE_PIXELS} pixels total (the whole image is decoded before `crop` runs, so a crop cannot make it fit); downscale it outside the agent and read the smaller copy"
        ));
    }
    let mut reader = reader(bytes, path)?;
    reader.limits(decode_limits());
    let image = reader
        .decode()
        .map_err(|error| format!("cannot decode {path}: {error}"))?;
    Ok(image.to_rgba8())
}

/// A reader over the already-read bytes with its format sniffed from the
/// content (the extension was only a whitelist check) and restricted to the
/// four enabled formats.
fn reader<'a>(bytes: &'a [u8], path: &str) -> Result<image::ImageReader<Cursor<&'a [u8]>>, String> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("cannot read the image header of {path}: {error}"))?;
    match reader.format() {
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP) => {
            Ok(reader)
        }
        Some(format) => Err(format!(
            "unsupported image format {format:?} in {path}: expected png, jpeg, gif, or webp"
        )),
        None => Err(format!(
            "cannot determine the image format of {path}: expected png, jpeg, gif, or webp"
        )),
    }
}

fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// Encode RGBA8 pixels as PNG and enforce the 10 MiB attachment cap on the
/// RESULT too (a large downscale can still encode big).
fn encode_png(image: &RgbaImage, path: &str) -> Result<Vec<u8>, String> {
    let (width, height) = image.dimensions();
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(image.as_raw(), width, height, ExtendedColorType::Rgba8)
        .map_err(|error| format!("cannot encode the processed {path} as PNG: {error}"))?;
    if png.len() > crate::agent::IMAGE_MAX_BYTES {
        return Err(format!(
            "the processed {path} is {} bytes as PNG, exceeding the {} MiB limit; crop it or lower `max_width`",
            png.len(),
            crate::agent::IMAGE_MAX_BYTES / (1024 * 1024)
        ));
    }
    Ok(png)
}

/// Result of a same-size pixel comparison.
pub(super) struct Diff {
    pub(super) changed: u64,
    pub(super) total: u64,
    /// Pixel bounds of every changed pixel: x, y, width, height. `None` when
    /// nothing changed.
    pub(super) bbox: Option<(u32, u32, u32, u32)>,
    /// Visualisation: unchanged pixels opaque black, changed pixels opaque
    /// red (alpha is compared but the diff itself is always opaque).
    pub(super) diff: RgbaImage,
}

/// Compare two same-size RGBA8 images, alpha included.
pub(super) fn compare(before: &RgbaImage, after: &RgbaImage) -> Diff {
    let (width, height) = before.dimensions();
    let mut diff = RgbaImage::from_pixel(width, height, DIFF_UNCHANGED);
    let mut changed = 0u64;
    // Inclusive bounds while scanning; converted to width/height at the end.
    let mut bounds: Option<(u32, u32, u32, u32)> = None;
    for y in 0..height {
        for x in 0..width {
            if before.get_pixel(x, y) == after.get_pixel(x, y) {
                continue;
            }
            changed += 1;
            diff.put_pixel(x, y, DIFF_CHANGED);
            bounds = Some(match bounds {
                None => (x, y, x, y),
                Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
            });
        }
    }
    Diff {
        changed,
        total: u64::from(width) * u64::from(height),
        bbox: bounds.map(|(x0, y0, x1, y1)| (x0, y0, x1 - x0 + 1, y1 - y0 + 1)),
        diff,
    }
}

/// `compare_images`: decode two images, compare them pixel by pixel, and
/// return counts plus a PNG diff of the changed region.
pub(super) struct CompareImages {
    pub(super) workspace: Workspace,
    pub(super) store: Option<PathBuf>,
}

impl CompareImages {
    pub(super) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            store: crate::agent::image_store_dir(),
        }
    }

    #[cfg(test)]
    pub(super) fn with_store(workspace: Workspace, store: PathBuf) -> Self {
        Self {
            workspace,
            store: Some(store),
        }
    }
}

/// What one comparison produced: either a size mismatch (reported, never
/// rescaled) or a same-size pixel diff, with the diff PNG already encoded
/// inside the caller's blocking task (`None` when nothing changed, so an
/// all-black image is never attached).
enum Comparison {
    SizeMismatch {
        before: (u32, u32),
        after: (u32, u32),
    },
    Compared {
        size: (u32, u32),
        changed: u64,
        total: u64,
        bbox: Option<(u32, u32, u32, u32)>,
        png: Option<Vec<u8>>,
    },
}

#[async_trait]
impl Tool for CompareImages {
    fn spec(&self) -> ToolSpec {
        spec(
            "compare_images",
            "Compare two images pixel by pixel (decoded RGBA8, alpha included) and report the changed pixel count, its percentage of all pixels, and the minimum bounding box of the changes (x, y, width, height), plus a PNG diff image: unchanged pixels opaque black #000000, changed pixels opaque red #ff0000. Each side is EITHER a file path (`before`/`after`) OR an `image` reference (`before_image`/`after_image`, a 1-based index where 1 is the LAST image of THIS request — user attachments and image-bearing tool results both count; 2 is the one before it). The two sides may mix a path with a reference. Numbering is fixed only within the current tool batch and request: it can change on the next turn or after a compaction, so never reuse an index across turns. Both images must have the same size; different sizes are reported with both dimensions and are NEVER rescaled. Accepts png, jpeg/jpg, webp and gif (first frame) up to 10 MiB each and 16000000 decoded pixels (12000 per side). EXIF orientation is not applied and color profiles are not converted: both sides are compared exactly as decoded.",
            json!({
                "before": {"type": "string", "description": "workspace-relative or authorized external absolute path to the reference (before) image; XOR with `before_image`"},
                "before_image": {"type": "integer", "description": "1-based reference to the before image within THIS request: 1 is the last image, 2 the one before it; XOR with `before`; not stable across turns"},
                "after": {"type": "string", "description": "workspace-relative or authorized external absolute path to the comparison (after) image; XOR with `after_image`"},
                "after_image": {"type": "integer", "description": "1-based reference to the after image within THIS request: 1 is the last image, 2 the one before it; XOR with `after`; not stable across turns"}
            }),
            &[],
        )
    }

    async fn execute(&self, arguments: Value) -> Result<ToolOutput, String> {
        self.execute_with_images(arguments, &[]).await
    }

    async fn execute_with_images(
        &self,
        arguments: Value,
        request_images: &[crate::agent::ImagePart],
    ) -> Result<ToolOutput, String> {
        reject_unknown(
            &arguments,
            &["before", "before_image", "after", "after_image"],
        )?;
        let before = Source::parse(&arguments, "before", "before_image")?;
        let after = Source::parse(&arguments, "after", "after_image")?;
        let before = before.load(&self.workspace, self.store.as_deref(), request_images)?;
        let after = after.load(&self.workspace, self.store.as_deref(), request_images)?;
        let Loaded {
            label: before_label,
            bytes: before_bytes,
            ..
        } = before;
        let Loaded {
            label: after_label,
            bytes: after_bytes,
            ..
        } = after;
        // Decoding both sides, the full-resolution scan AND the diff PNG
        // encode are CPU-bound: all of them stay inside this one blocking
        // task.
        let (before_topic, after_topic) = (before_label.clone(), after_label.clone());
        let comparison = tokio::task::spawn_blocking(move || {
            compare_files(&before_topic, &before_bytes, &after_topic, &after_bytes)
        })
        .await
        .map_err(|error| format!("image comparison task failed: {error}"))??;
        let topic = format!("[compare_images: {before_label} vs {after_label}]");
        match comparison {
            Comparison::SizeMismatch {
                before: before_size,
                after: after_size,
            } => {
                let (before_width, before_height) = before_size;
                let (after_width, after_height) = after_size;
                Ok(ToolOutput::text(format!(
                    "{topic} sizes differ: {before_width}x{before_height} ({} pixels) vs {after_width}x{after_height} ({} pixels); not compared and not rescaled — crop or downscale one image first (`read_image` can crop)",
                    u64::from(before_width) * u64::from(before_height),
                    u64::from(after_width) * u64::from(after_height),
                )))
            }
            Comparison::Compared {
                size,
                changed,
                total,
                bbox,
                png,
            } => {
                let (width, height) = size;
                let Some(png) = png else {
                    return Ok(ToolOutput::text(format!(
                        "{topic} size {width}x{height}, changed 0 of {total} pixels (0.00%), bbox: none (pixel-identical including alpha); no diff image attached"
                    )));
                };
                let percent = changed as f64 * 100.0 / total.max(1) as f64;
                let image = store_png(self.store.as_deref(), &png)?;
                let (x, y, box_width, box_height) = bbox.unwrap_or((0, 0, 0, 0));
                Ok(ToolOutput {
                    content: format!(
                        "{topic} size {width}x{height}, changed {changed} of {total} pixels ({percent:.2}%), bbox x={x} y={y} width={box_width} height={box_height}; diff image {width}x{height}, hash {}, image/png, {} bytes (unchanged pixels opaque black #000000, changed pixels opaque red #ff0000)",
                        image.hash,
                        png.len(),
                    ),
                    images: vec![image],
                    audios: Vec::new(),
                    background_started: false,
                })
            }
        }
    }
}

/// Decode both sides (first frame), compare and encode the diff when the
/// sizes match. Runs inside the caller's blocking task, never on an async
/// worker: decoding two images, the scan and the PNG encode are all CPU-bound.
fn compare_files(
    before_topic: &str,
    before_bytes: &[u8],
    after_topic: &str,
    after_bytes: &[u8],
) -> Result<Comparison, String> {
    let before = decode_rgba8(before_bytes, before_topic)?;
    let after = decode_rgba8(after_bytes, after_topic)?;
    let (before_size, after_size) = (before.dimensions(), after.dimensions());
    if before_size != after_size {
        return Ok(Comparison::SizeMismatch {
            before: before_size,
            after: after_size,
        });
    }
    let diff = compare(&before, &after);
    let png = if diff.changed == 0 {
        None
    } else {
        Some(encode_png(&diff.diff, "diff")?)
    };
    Ok(Comparison::Compared {
        size: before_size,
        changed: diff.changed,
        total: diff.total,
        bbox: diff.bbox,
        png,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_part(hash: &str) -> crate::agent::ImagePart {
        crate::agent::ImagePart {
            hash: hash.to_owned(),
            mime: "image/png".into(),
        }
    }

    #[test]
    fn read_image_reference_uses_the_shared_restricted_cache_read() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("images");
        std::fs::create_dir_all(&store).unwrap();
        let bytes = b"cached image bytes";
        let hash = crate::agent::image_sha256(bytes);
        std::fs::write(store.join(&hash), bytes).unwrap();
        assert_eq!(
            read_reference(Some(&store), &reference_part(&hash)).unwrap(),
            bytes
        );

        // Existing error semantics stay intact.
        let error = read_reference(Some(&store), &reference_part(&"0".repeat(64))).unwrap_err();
        assert!(error.contains("missing from the image cache"), "{error}");
        let error = read_reference(Some(&store), &reference_part("../../etc/passwd")).unwrap_err();
        assert!(
            error.contains("not a 64-character lowercase hex digest"),
            "{error}"
        );
        let error = read_reference(None, &reference_part(&hash)).unwrap_err();
        assert!(error.contains("no image store"), "{error}");
        std::fs::write(store.join(&hash), b"corrupt bytes").unwrap();
        let error = read_reference(Some(&store), &reference_part(&hash)).unwrap_err();
        assert!(error.contains("is corrupt"), "{error}");
        std::fs::write(store.join(&hash), bytes).unwrap();

        // An oversize entry fails with the size wording only: never the
        // truncated byte count, and never a hash pass over the prefix.
        let big = "c".repeat(64);
        let file = std::fs::File::create(store.join(&big)).unwrap();
        file.set_len(crate::agent::IMAGE_MAX_BYTES as u64 + 1)
            .unwrap();
        drop(file);
        let error = read_reference(Some(&store), &reference_part(&big)).unwrap_err();
        assert!(error.contains("exceeds the 10 MiB limit"), "{error}");
        assert!(!error.contains("is corrupt"), "{error}");
        assert!(
            !error.contains(&(crate::agent::IMAGE_MAX_BYTES + 1).to_string()),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_image_reference_refuses_symlinks_and_fifos() {
        let temp = tempfile::tempdir().unwrap();
        let store = temp.path().join("images");
        std::fs::create_dir_all(&store).unwrap();
        let bytes = b"cached image bytes";
        let hash = crate::agent::image_sha256(bytes);

        // A symlink is refused even when its target would hash correctly,
        // and the link target is never read through it.
        let real = temp.path().join("real-image");
        std::fs::write(&real, bytes).unwrap();
        std::os::unix::fs::symlink(&real, store.join(&hash)).unwrap();
        let error = read_reference(Some(&store), &reference_part(&hash)).unwrap_err();
        assert!(error.contains("symlink"), "{error}");
        assert_eq!(std::fs::read(&real).unwrap(), bytes);
        std::fs::remove_file(store.join(&hash)).unwrap();

        // A FIFO at the content address must never block: it is opened
        // non-blocking and refused by the opened file's metadata.
        let fifo_hash = "d".repeat(64);
        let created = std::process::Command::new("mkfifo")
            .arg(store.join(&fifo_hash))
            .status();
        if created.is_ok_and(|status| status.success()) {
            let error = read_reference(Some(&store), &reference_part(&fifo_hash)).unwrap_err();
            assert!(error.contains("not a regular file"), "{error}");
        }
    }
}
