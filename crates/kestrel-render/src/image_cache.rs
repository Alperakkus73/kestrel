//! Budgeted pure-Rust image decoder and byte-capped LRU cache (`ImageCache`).
//!
//! Decodes PNG, JPEG, WebP, GIF, ICO, and BMP payloads into premultiplied
//! RGBA8888 `ImageData`, automatically downscaling oversized images to the
//! mobile viewport width and enforcing a strict decoded-pixel RAM budget
//! (default 24 MiB) via LRU eviction.

use std::io::Cursor;

use ahash::RandomState;
use image::imageops::FilterType;
use image::{ImageReader, Limits};
use kestrel_types::{ImageData, KestrelError, KestrelResult};
use lru::LruCache;
use tracing::trace;

/// Default decoded-image RAM budget for standard devices (24 MiB).
pub const DEFAULT_IMAGE_CACHE_MAX_BYTES: usize = 24 * 1024 * 1024;

/// Low-RAM mobile decoded-image budget (8 MiB).
pub const MOBILE_IMAGE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Hard decode safety limits to guard mobile RAM against decompression bombs.
const MAX_DECODE_DIMENSION: u32 = 16_384;
const MAX_DECODE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

/// Telemetry statistics for [`ImageCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImageCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub decoded_count: u64,
    pub downscaled_count: u64,
    pub entry_count: usize,
    pub current_bytes: usize,
    pub max_bytes: usize,
}

/// Byte-budgeted LRU cache and pure-Rust decoder for web images.
pub struct ImageCache {
    entries: Option<LruCache<String, ImageData, RandomState>>,
    current_bytes: usize,
    max_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
    decoded_count: u64,
    downscaled_count: u64,
}

impl ImageCache {
    /// Creates a new `ImageCache` with the given maximum decoded RGBA byte budget.
    /// Allocates **0 heap bytes** until the first image is inserted.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: None,
            current_bytes: 0,
            max_bytes,
            hits: 0,
            misses: 0,
            evictions: 0,
            decoded_count: 0,
            downscaled_count: 0,
        }
    }

    #[inline]
    fn entries_mut(&mut self) -> &mut LruCache<String, ImageData, RandomState> {
        self.entries
            .get_or_insert_with(|| LruCache::unbounded_with_hasher(RandomState::default()))
    }

    /// Decodes encoded PNG, JPEG, WebP, GIF, ICO, or BMP bytes into premultiplied
    /// RGBA8888 [`ImageData`], optionally downscaling oversized images whose width
    /// exceeds `max_width` while preserving aspect ratio.
    pub fn decode_bytes(bytes: &[u8], max_width: Option<u32>) -> KestrelResult<ImageData> {
        let (img, _was_downscaled) = Self::decode_bytes_internal(bytes, max_width)?;
        Ok(img)
    }

    /// Decodes an inline `data:image/...;base64,<payload>` URI (up to 512 KiB encoded)
    /// into premultiplied RGBA8888 [`ImageData`].
    pub fn decode_data_url(data_url: &str, max_width: Option<u32>) -> Option<ImageData> {
        const MAX_DATA_URL_BYTES: usize = 512 * 1024;
        let trimmed = data_url.trim();
        let rest = trimmed
            .strip_prefix("data:")
            .or_else(|| trimmed.strip_prefix("DATA:"))?;
        let (meta, payload) = rest.split_once(',')?;
        let meta_lower = meta.to_ascii_lowercase();
        if !meta_lower.starts_with("image/") || !meta_lower.contains(";base64") {
            return None;
        }
        if meta_lower.contains("svg") || payload.len() > MAX_DATA_URL_BYTES {
            return None;
        }
        let decoded = decode_base64_inline(payload)?;
        Self::decode_bytes(&decoded, max_width).ok()
    }

    fn decode_bytes_internal(
        bytes: &[u8],
        max_width: Option<u32>,
    ) -> KestrelResult<(ImageData, bool)> {
        if bytes.is_empty() {
            return Err(KestrelError::Render("cannot decode empty image buffer".into()));
        }

        let mut reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| KestrelError::Render(format!("image format detection failed: {e}")))?;

        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_DECODE_DIMENSION);
        limits.max_image_height = Some(MAX_DECODE_DIMENSION);
        limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
        reader.limits(limits);

        let decoded = reader
            .decode()
            .map_err(|e| KestrelError::Render(format!("image decode failed: {e}")))?;

        let mut rgba_img = decoded.to_rgba8();
        let mut was_downscaled = false;

        if let Some(limit_w) = max_width.filter(|&w| w > 0) {
            let (orig_w, orig_h) = rgba_img.dimensions();
            if orig_w > limit_w {
                let target_w = limit_w;
                let target_h = (((orig_h as f64) * (target_w as f64)) / (orig_w as f64))
                    .round()
                    .max(1.0) as u32;
                rgba_img = image::imageops::resize(
                    &rgba_img,
                    target_w,
                    target_h,
                    FilterType::Triangle,
                );
                was_downscaled = true;
                trace!(
                    orig_w,
                    orig_h,
                    target_w,
                    target_h,
                    "downscaled oversized image to viewport width"
                );
            }
        }

        let (width, height) = rgba_img.dimensions();
        let mut rgba = rgba_img.into_raw();
        premultiply_rgba_in_place(&mut rgba);

        Ok((
            ImageData {
                width,
                height,
                rgba,
            },
            was_downscaled,
        ))
    }

    /// Decodes encoded image bytes, stores the premultiplied result in the LRU cache
    /// (if it fits within `max_bytes`), and returns a clone of the decoded [`ImageData`].
    pub fn decode_and_insert(
        &mut self,
        key: impl Into<String>,
        bytes: &[u8],
        max_width: Option<u32>,
    ) -> KestrelResult<ImageData> {
        let key_str = key.into();
        if let Some(existing) = self.entries.as_mut().and_then(|e| e.get(&key_str)) {
            self.hits += 1;
            return Ok(existing.clone());
        }
        self.misses += 1;
        let (img, downscaled) = Self::decode_bytes_internal(bytes, max_width)?;
        self.decoded_count += 1;
        if downscaled {
            self.downscaled_count += 1;
        }
        self.insert(key_str, img.clone());
        Ok(img)
    }

    /// Looks up `key` in the cache, or decodes `bytes` and caches the premultiplied
    /// [`ImageData`] on miss.
    ///
    /// Returns an error if the single decoded image alone exceeds `self.max_bytes`.
    pub fn get_or_decode(
        &mut self,
        key: &str,
        bytes: &[u8],
        max_width: Option<u32>,
    ) -> KestrelResult<&ImageData> {
        if self.entries.as_ref().is_some_and(|e| e.contains(key)) {
            self.hits += 1;
            return Ok(self
                .entries
                .as_mut()
                .expect("checked is_some above")
                .get(key)
                .expect("checked contains above"));
        }
        self.misses += 1;
        let (img, downscaled) = Self::decode_bytes_internal(bytes, max_width)?;
        self.decoded_count += 1;
        if downscaled {
            self.downscaled_count += 1;
        }
        let img_bytes = img.rgba.len();
        if img_bytes > self.max_bytes {
            return Err(KestrelError::Render(format!(
                "decoded image `{key}` ({img_bytes} bytes) exceeds cache budget ({} bytes)",
                self.max_bytes
            )));
        }
        self.insert(key.to_string(), img);
        Ok(self
            .entries
            .as_mut()
            .expect("inserted above")
            .get(key)
            .expect("just inserted into cache"))
    }

    /// Inserts an already-decoded [`ImageData`] into the cache, evicting least-recently-used
    /// entries as needed to strictly maintain `current_bytes() <= max_bytes()`.
    ///
    /// Returns `true` if stored, or `false` if the single image alone exceeds `max_bytes()`.
    pub fn insert(&mut self, key: impl Into<String>, image: ImageData) -> bool {
        let key = key.into();
        let entry_bytes = image.rgba.len();

        // Remove any prior entry for the same key before checking budget.
        if let Some(prev) = self.entries.as_mut().and_then(|e| e.pop(&key)) {
            self.current_bytes = self.current_bytes.saturating_sub(prev.rgba.len());
        }

        if entry_bytes > self.max_bytes {
            trace!(
                key = %key,
                entry_bytes,
                max_bytes = self.max_bytes,
                "skipping cache insert because single image exceeds RAM budget"
            );
            return false;
        }

        let max_bytes = self.max_bytes;
        let mut cur_bytes = self.current_bytes;
        let mut evictions = self.evictions;
        let entries = self.entries_mut();

        while cur_bytes + entry_bytes > max_bytes {
            if let Some((_evicted_key, evicted_img)) = entries.pop_lru() {
                cur_bytes = cur_bytes.saturating_sub(evicted_img.rgba.len());
                evictions += 1;
            } else {
                break;
            }
        }

        entries.put(key, image);
        self.current_bytes = cur_bytes + entry_bytes;
        self.evictions = evictions;
        true
    }

    /// Looks up a cached image by key, promoting it to most-recently-used.
    pub fn get(&mut self, key: &str) -> Option<&ImageData> {
        match self.entries.as_mut().and_then(|e| e.get(key)) {
            Some(img) => {
                self.hits += 1;
                Some(img)
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// Looks up a cached image without mutating LRU recency or hit/miss stats.
    pub fn peek(&self, key: &str) -> Option<&ImageData> {
        self.entries.as_ref()?.peek(key)
    }

    /// Returns `true` if `key` is currently resident in the cache.
    pub fn contains(&self, key: &str) -> bool {
        self.entries.as_ref().is_some_and(|e| e.contains(key))
    }

    /// Removes an entry by key and frees its pixel memory from the budget.
    pub fn remove(&mut self, key: &str) -> Option<ImageData> {
        let removed = self.entries.as_mut()?.pop(key)?;
        self.current_bytes = self.current_bytes.saturating_sub(removed.rgba.len());
        Some(removed)
    }

    /// Clears and deallocates all cached decoded images and backing LRU storage,
    /// resetting resident bytes to 0.
    pub fn clear(&mut self) {
        self.entries = None;
        self.current_bytes = 0;
    }

    /// Updates the maximum decoded-image RAM budget and immediately evicts
    /// least-recently-used entries until `current_bytes() <= max_bytes`.
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        if let Some(entries) = self.entries.as_mut() {
            while self.current_bytes > self.max_bytes {
                if let Some((_k, evicted)) = entries.pop_lru() {
                    self.current_bytes = self.current_bytes.saturating_sub(evicted.rgba.len());
                    self.evictions += 1;
                } else {
                    break;
                }
            }
            if entries.is_empty() {
                self.entries = None;
            }
        }
    }

    #[inline]
    pub fn current_bytes(&self) -> usize {
        self.current_bytes
    }

    #[inline]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.entries.as_ref().map_or(0, LruCache::len)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn stats(&self) -> ImageCacheStats {
        ImageCacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            decoded_count: self.decoded_count,
            downscaled_count: self.downscaled_count,
            entry_count: self.len(),
            current_bytes: self.current_bytes,
            max_bytes: self.max_bytes,
        }
    }
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new(DEFAULT_IMAGE_CACHE_MAX_BYTES)
    }
}

/// Converts straight RGBA8888 pixels into premultiplied RGBA8888 in-place.
#[inline]
pub fn premultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            continue;
        }
        let a32 = a as u32;
        px[0] = ((px[0] as u32 * a32 + 127) / 255) as u8;
        px[1] = ((px[1] as u32 * a32 + 127) / 255) as u8;
        px[2] = ((px[2] as u32 * a32 + 127) / 255) as u8;
    }
}

/// Converts premultiplied RGBA8888 pixels into straight RGBA8888 in-place.
#[inline]
pub fn unpremultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3];
        if a == 255 || a == 0 {
            continue;
        }
        let a32 = a as u32;
        px[0] = (((px[0] as u32 * 255) + (a32 / 2)) / a32).min(255) as u8;
        px[1] = (((px[1] as u32 * 255) + (a32 / 2)) / a32).min(255) as u8;
        px[2] = (((px[2] as u32 * 255) + (a32 / 2)) / a32).min(255) as u8;
    }
}

fn decode_base64_inline(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}
