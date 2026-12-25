use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::error::KestrelResult;

/// Logical and physical viewport geometry for a browser tab.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    /// Logical width in CSS pixels.
    pub width: u32,
    /// Logical height in CSS pixels.
    pub height: u32,
    /// Device pixel ratio (e.g., 1.0 desktop, 2.0-3.0 mobile HiDPI).
    pub dpr: f32,
}

impl Viewport {
    /// Creates a new viewport with clamped non-zero dimensions and positive DPR.
    pub fn new(width: u32, height: u32, dpr: f32) -> Self {
        Self {
            width: width.max(1),
            height: height.max(1),
            dpr: if dpr.is_finite() && dpr > 0.0 {
                dpr.clamp(0.5, 4.0)
            } else {
                1.0
            },
        }
    }

    /// Physical framebuffer width in device pixels.
    #[inline]
    pub fn physical_width(&self) -> u32 {
        ((self.width as f32) * self.dpr).round().max(1.0) as u32
    }

    /// Physical framebuffer height in device pixels.
    #[inline]
    pub fn physical_height(&self) -> u32 {
        ((self.height as f32) * self.dpr).round().max(1.0) as u32
    }

    /// Logical viewport rectangle anchored at `(0, 0)`.
    #[inline]
    pub fn logical_rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width as f32, self.height as f32)
    }
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            width: 390,
            height: 844,
            dpr: 2.0,
        }
    }
}

/// Straight (non-premultiplied) 8-bit sRGB + Alpha color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Color {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Color {
    pub const TRANSPARENT: Self = Self::rgba(0, 0, 0, 0);
    pub const BLACK: Self = Self::rgb(0, 0, 0);
    pub const WHITE: Self = Self::rgb(255, 255, 255);
    pub const LINK_BLUE: Self = Self::rgb(26, 115, 232);
    pub const SURFACE_LIGHT: Self = Self::rgb(248, 249, 250);
    pub const TEXT_PRIMARY: Self = Self::rgb(32, 33, 36);
    pub const TEXT_SECONDARY: Self = Self::rgb(95, 99, 104);

    #[inline]
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    #[inline]
    pub const fn rgba(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parses `#RGB`, `#RGBA`, `#RRGGBB`, or `#RRGGBBAA` hex color strings.
    pub fn from_hex(hex: &str) -> Option<Self> {
        let s = hex.strip_prefix('#').unwrap_or(hex).trim();
        match s.len() {
            3 => {
                let r = u8::from_str_radix(&s[0..1], 16).ok()?;
                let g = u8::from_str_radix(&s[1..2], 16).ok()?;
                let b = u8::from_str_radix(&s[2..3], 16).ok()?;
                Some(Self::rgb(r * 17, g * 17, b * 17))
            }
            4 => {
                let r = u8::from_str_radix(&s[0..1], 16).ok()?;
                let g = u8::from_str_radix(&s[1..2], 16).ok()?;
                let b = u8::from_str_radix(&s[2..3], 16).ok()?;
                let a = u8::from_str_radix(&s[3..4], 16).ok()?;
                Some(Self::rgba(r * 17, g * 17, b * 17, a * 17))
            }
            6 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok()?;
                let g = u8::from_str_radix(&s[2..4], 16).ok()?;
                let b = u8::from_str_radix(&s[4..6], 16).ok()?;
                Some(Self::rgb(r, g, b))
            }
            8 => {
                let r = u8::from_str_radix(&s[0..2], 16).ok()?;
                let g = u8::from_str_radix(&s[2..4], 16).ok()?;
                let b = u8::from_str_radix(&s[4..6], 16).ok()?;
                let a = u8::from_str_radix(&s[6..8], 16).ok()?;
                Some(Self::rgba(r, g, b, a))
            }
            _ => None,
        }
    }

    #[inline]
    pub const fn to_rgba_bytes(self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    #[inline]
    pub fn to_f32_rgba(self) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            self.a as f32 / 255.0,
        ]
    }

    #[inline]
    pub const fn is_transparent(self) -> bool {
        self.a == 0
    }
}

impl Default for Color {
    fn default() -> Self {
        Self::BLACK
    }
}

/// Axis-aligned rectangle in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    #[inline]
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    #[inline]
    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    #[inline]
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }

    #[inline]
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    #[inline]
    pub fn intersects(&self, other: &Rect) -> bool {
        !self.is_empty()
            && !other.is_empty()
            && self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }

    #[inline]
    pub fn translate(&self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
            width: self.width,
            height: self.height,
        }
    }
}

/// Decoded RGBA8888 bitmap asset referenced by `DisplayCommand::DrawImage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageData {
    pub width: u32,
    pub height: u32,
    /// Straight RGBA8888 pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Keyed decoded-image store passed alongside a `DisplayList` into the renderer.
pub type ImageStore = HashMap<String, ImageData>;

/// Flat paint/hit-test command emitted by `kestrel-engine` and rasterized by `kestrel-render`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DisplayCommand {
    /// Solid axis-aligned rectangle fill.
    FillRect { rect: Rect, color: Color },

    /// Axis-aligned rectangle border stroke.
    StrokeRect {
        rect: Rect,
        color: Color,
        width: f32,
    },

    /// Rounded rectangle with per-corner radii `[top_left, top_right, bottom_right, bottom_left]`.
    BorderRadius {
        rect: Rect,
        radii: [f32; 4],
        fill: Option<Color>,
        stroke: Option<(Color, f32)>,
    },

    /// Styled text run laid out inside `rect`.
    DrawText {
        rect: Rect,
        text: String,
        color: Color,
        font_size: f32,
        /// CSS font weight (400 = normal, 700 = bold).
        font_weight: u16,
        italic: bool,
        underline: bool,
        monospace: bool,
        /// Optional explicit line height in CSS pixels (`0.0` means default `1.35 * font_size`).
        line_height: f32,
    },

    /// Decoded image draw command referencing a key in `ImageStore` (or falling back to `alt`).
    DrawImage {
        rect: Rect,
        image_key: String,
        alt: String,
        natural_width: u32,
        natural_height: u32,
    },

    /// Push a clip rectangle onto the renderer clip stack.
    PushClip { rect: Rect },

    /// Pop the most recent clip rectangle from the renderer clip stack.
    PopClip,

    /// Interactive hyperlink hit region (does not paint pixels; used for tap hit-testing).
    LinkHitbox {
        rect: Rect,
        href: String,
        title: Option<String>,
    },
}

impl DisplayCommand {
    /// Returns the bounding box of the command if it is spatially bounded.
    pub fn bounds(&self) -> Option<Rect> {
        match self {
            Self::FillRect { rect, .. }
            | Self::StrokeRect { rect, .. }
            | Self::BorderRadius { rect, .. }
            | Self::DrawText { rect, .. }
            | Self::DrawImage { rect, .. }
            | Self::PushClip { rect }
            | Self::LinkHitbox { rect, .. } => Some(*rect),
            Self::PopClip => None,
        }
    }
}

/// Complete display list for a laid-out web document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayList {
    pub background: Color,
    pub content_width: f32,
    pub content_height: f32,
    pub viewport: Viewport,
    pub commands: Vec<DisplayCommand>,
}

impl DisplayList {
    pub fn new(viewport: Viewport, background: Color) -> Self {
        Self {
            background,
            content_width: viewport.width as f32,
            content_height: viewport.height as f32,
            viewport,
            commands: Vec::new(),
        }
    }

    #[inline]
    pub fn push(&mut self, cmd: DisplayCommand) {
        self.commands.push(cmd);
    }

    /// Returns the topmost hyperlink href at the given document-space `(content_x, content_y)`.
    pub fn hit_test_link(&self, content_x: f32, content_y: f32) -> Option<&str> {
        for cmd in self.commands.iter().rev() {
            if let DisplayCommand::LinkHitbox { rect, href, .. } = cmd {
                if rect.contains(content_x, content_y) {
                    return Some(href.as_str());
                }
            }
        }
        None
    }

    /// Returns an iterator over commands visible in the given scrolled viewport window.
    /// Clip stack commands (`PushClip`/`PopClip`) are always preserved so clip nesting stays valid.
    pub fn visible_commands(
        &self,
        scroll_x: f32,
        scroll_y: f32,
        overscan: f32,
    ) -> impl Iterator<Item = &DisplayCommand> {
        let visible = Rect::new(
            scroll_x - overscan,
            scroll_y - overscan,
            self.viewport.width as f32 + overscan * 2.0,
            self.viewport.height as f32 + overscan * 2.0,
        );
        self.commands.iter().filter(move |cmd| match cmd {
            DisplayCommand::PushClip { .. } | DisplayCommand::PopClip => true,
            DisplayCommand::LinkHitbox { .. } => false,
            other => other.bounds().is_none_or(|r| r.intersects(&visible)),
        })
    }
}

impl Default for DisplayList {
    fn default() -> Self {
        Self::new(Viewport::default(), Color::WHITE)
    }
}

/// User interaction events forwarded from Android / CLI into the browser session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    Tap { x: f32, y: f32 },
    Scroll { delta_x: f32, delta_y: f32 },
    TextInput { text: String },
    Back,
    Forward,
    Reload,
    Navigate { input: String },
}

/// High-resolution per-stage performance and memory telemetry for a page load / render.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct PageMetrics {
    pub fetch_ms: f64,
    pub parse_ms: f64,
    pub style_ms: f64,
    pub layout_ms: f64,
    pub paint_ms: f64,
    pub js_ms: f64,
    pub blocked_requests: u32,
    pub dom_nodes: u32,
    pub estimated_memory_bytes: u64,
}

impl PageMetrics {
    /// Total end-to-end pipeline duration in milliseconds.
    #[inline]
    pub fn total_ms(&self) -> f64 {
        self.fetch_ms + self.parse_ms + self.style_ms + self.layout_ms + self.paint_ms + self.js_ms
    }

    /// Estimated memory footprint in megabytes (MiB).
    #[inline]
    pub fn estimated_memory_mb(&self) -> f64 {
        self.estimated_memory_bytes as f64 / (1024.0 * 1024.0)
    }
}

/// Result of classifying raw omnibox text input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NavAction {
    /// Navigate directly to the normalized URL (including `kestrel://` internal pages).
    LoadUrl(String),
    /// Execute a query against the Kestrel independent global search engine.
    SearchQuery(String),
}

/// Final rasterized frame ready for presentation on Android (`Bitmap`) or PNG export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    /// Straight RGBA8888 pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
    pub metrics: PageMetrics,
    pub title: String,
    pub final_url: String,
}

/// Lightweight tab metadata serialized across the Android JNI boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabSummary {
    pub id: u32,
    pub title: String,
    pub url: String,
    pub active: bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

/// Structured result of a navigation or reload request (JSON-serializable for JNI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavigationResult {
    pub final_url: String,
    pub title: String,
    pub status_code: u16,
    pub metrics: PageMetrics,
    pub error: Option<String>,
}

/// Structured result of handling a tap gesture (JSON-serializable for JNI).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TapResult {
    pub hit_link: Option<String>,
    pub navigated: bool,
    pub navigation: Option<NavigationResult>,
}

/// Network resource classification used by the zero-alloc ad/tracker shield.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResourceType {
    Document,
    Stylesheet,
    Script,
    Image,
    Font,
    Xhr,
    Media,
    Other,
}

/// Outcome of evaluating a URL against the privacy/ad-blocking shield.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockDecision {
    Allow,
    Block { rule: String },
}

impl BlockDecision {
    #[inline]
    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Block { .. })
    }
}

/// Raw HTTP response payload returned by `kestrel-net`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpResponseData {
    pub url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub fetch_ms: f64,
    pub from_cache: bool,
}

/// Trait implemented by privacy/ad/tracker blockers (e.g., `kestrel-net`).
pub trait RequestFilter: Send + Sync {
    fn check(
        &self,
        url: &str,
        page_host: Option<&str>,
        resource_type: ResourceType,
    ) -> BlockDecision;
}

/// Trait implemented by software/GPU rasterizers (e.g., `kestrel-render`).
pub trait FrameRasterizer {
    fn rasterize(
        &mut self,
        display_list: &DisplayList,
        images: &ImageStore,
        scroll_x: f32,
        scroll_y: f32,
    ) -> KestrelResult<Vec<u8>>;
}
