//! Production Block / Flexbox / CSS Grid layout engine powered by `taffy 0.9`.
//!
//! Maps styled [`ArenaDom`] nodes into a [`taffy::TaffyTree`], uses an injectable
//! [`TextMeasurer`] inside Taffy's `compute_layout_with_measure` callback for accurate
//! wrapped text sizing, and outputs world-space [`Rect`]s plus a flat O(1) lookup table.

use std::sync::Arc;

use kestrel_types::{Rect, Viewport};
use taffy::prelude::{
    auto, flex, fr, length, minmax, percent, repeat, span, zero, AlignItems, AvailableSpace,
    BoxSizing, Dimension, Display, FlexDirection, FlexWrap, GridPlacement, GridTemplateComponent,
    JustifyContent, LengthPercentage, LengthPercentageAuto, Line, MaxTrackSizingFunction,
    MinTrackSizingFunction, NodeId as TaffyNodeId, Position, Rect as TaffyRect, RepetitionCount,
    Size, Style, TaffyTree, TrackSizingFunction,
};
use taffy::{Overflow, Point};

use crate::css::{
    AlignMode, BoxSizingMode, ComputedStyle, CssSize, CssTextAlign, DisplayMode, FlexDir,
    FlexWrapMode, GridTrackDef, JustifyMode, OverflowMode, PositionMode, StyleTree, WhiteSpaceMode,
};
use crate::dom::{ArenaDom, NodeId, NodeKind};

/// Injectable font/text advance-width measurer used by [`LayoutEngine`] and the display-list
/// text wrapper.
///
/// Downstream crates (such as `kestrel-render` backed by `fontdue`) may provide exact glyph
/// metrics; otherwise [`DefaultTextMeasurer`] provides fast, deterministic mobile font metrics.
pub trait TextMeasurer: Send + Sync {
    /// Returns the advance width in CSS pixels of a single line of text (no newlines).
    fn measure_width(&self, text: &str, font_size: f32, font_weight: u16, monospace: bool) -> f32;

    /// Optional estimate of heap bytes held by this measurer (defaults to `0`).
    fn estimated_memory_bytes(&self) -> usize {
        0
    }
}

/// Fast built-in heuristic text measurer calibrated to sans-serif and monospace mobile fonts.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultTextMeasurer;

impl TextMeasurer for DefaultTextMeasurer {
    fn measure_width(&self, text: &str, font_size: f32, font_weight: u16, monospace: bool) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let bold_factor = if font_weight >= 600 { 1.05 } else { 1.0 };
        if monospace {
            return text.chars().count() as f32 * font_size * 0.60 * bold_factor;
        }
        let mut units = 0.0f32;
        for ch in text.chars() {
            let w = match ch {
                ' ' => 0.28,
                'i' | 'l' | 'I' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 0.28,
                'f' | 'j' | 'r' | 't' | '(' | ')' | '[' | ']' | '/' | '\\' | '-' => 0.36,
                'm' | 'w' | 'M' | 'W' | '@' | '%' | '&' => 0.84,
                'A'..='Z' => 0.65,
                '0'..='9' => 0.56,
                c if (c as u32) >= 0x2E80 => 1.0, // CJK / wide symbols / emoji
                _ => 0.53,
            };
            units += w;
        }
        units * font_size * bold_factor
    }
}

/// Deterministic word-wrapper shared between [`LayoutEngine`] and `paint`.
pub fn wrap_text_lines(
    text: &str,
    max_width: f32,
    font_size: f32,
    font_weight: u16,
    monospace: bool,
    white_space: WhiteSpaceMode,
    measurer: &dyn TextMeasurer,
) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if white_space == WhiteSpaceMode::NoWrap || white_space == WhiteSpaceMode::Pre {
        return text.split('\n').map(ToOwned::to_owned).collect();
    }

    let limit = max_width.max(font_size * 1.5);
    let mut lines = Vec::new();

    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            if white_space == WhiteSpaceMode::PreWrap {
                lines.push(String::new());
            }
            continue;
        }
        if measurer.measure_width(paragraph, font_size, font_weight, monospace) <= limit {
            lines.push(paragraph.to_owned());
            continue;
        }

        let mut current = String::new();
        for word in paragraph.split_inclusive(' ') {
            let candidate = if current.is_empty() {
                word.to_owned()
            } else {
                let mut s = current.clone();
                s.push_str(word);
                s
            };
            let cand_trimmed = candidate.trim_end_matches(' ');
            if measurer.measure_width(cand_trimmed, font_size, font_weight, monospace) <= limit {
                current = candidate;
            } else if !current.is_empty() {
                lines.push(current.trim_end_matches(' ').to_owned());
                current.clear();
                let word_trimmed = word.trim_end_matches(' ');
                if measurer.measure_width(word_trimmed, font_size, font_weight, monospace) <= limit
                {
                    current.push_str(word);
                } else {
                    break_long_word(
                        word_trimmed,
                        limit,
                        font_size,
                        font_weight,
                        monospace,
                        measurer,
                        &mut lines,
                        &mut current,
                    );
                }
            } else {
                let word_trimmed = word.trim_end_matches(' ');
                break_long_word(
                    word_trimmed,
                    limit,
                    font_size,
                    font_weight,
                    monospace,
                    measurer,
                    &mut lines,
                    &mut current,
                );
            }
        }
        if !current.trim_end_matches(' ').is_empty() {
            lines.push(current.trim_end_matches(' ').to_owned());
        }
    }

    if lines.is_empty() && !text.is_empty() {
        lines.push(text.to_owned());
    }
    lines
}

#[allow(clippy::too_many_arguments)]
fn break_long_word(
    word: &str,
    limit: f32,
    font_size: f32,
    font_weight: u16,
    monospace: bool,
    measurer: &dyn TextMeasurer,
    lines: &mut Vec<String>,
    current: &mut String,
) {
    let mut chunk = String::new();
    for ch in word.chars() {
        chunk.push(ch);
        if measurer.measure_width(&chunk, font_size, font_weight, monospace) > limit
            && chunk.chars().count() > 1
        {
            chunk.pop();
            lines.push(std::mem::take(&mut chunk));
            chunk.push(ch);
        }
    }
    *current = chunk;
}

/// Normalizes text according to CSS `white-space`.
pub fn normalize_text(raw: &str, white_space: WhiteSpaceMode) -> String {
    match white_space {
        WhiteSpaceMode::Pre | WhiteSpaceMode::PreWrap => raw.to_owned(),
        WhiteSpaceMode::Normal | WhiteSpaceMode::NoWrap => {
            let mut out = String::with_capacity(raw.len());
            let mut prev_ws = false;
            for ch in raw.chars() {
                if ch.is_ascii_whitespace() {
                    if !prev_ws {
                        out.push(' ');
                        prev_ws = true;
                    }
                } else {
                    out.push(ch);
                    prev_ws = false;
                }
            }
            out
        }
    }
}

/// Leaf measurement payload stored inside Taffy's node context slot.
#[derive(Debug, Clone)]
enum LeafContext {
    Text {
        text: String,
        font_size: f32,
        font_weight: u16,
        monospace: bool,
        line_height: f32,
        white_space: WhiteSpaceMode,
    },
    Image {
        natural_width: f32,
        natural_height: f32,
    },
    Input {
        text: String,
        font_size: f32,
        font_weight: u16,
        monospace: bool,
        line_height: f32,
    },
    LineBreak {
        line_height: f32,
    },
}

/// World-space laid-out box emitted by [`LayoutEngine`].
#[derive(Debug, Clone)]
pub struct LayoutBox {
    /// Source DOM node (`None` for anonymous inline-run wrappers).
    pub dom_node: Option<NodeId>,
    /// World-space border-box rectangle in CSS pixels.
    pub rect: Rect,
    /// World-space content-box rectangle (inset by border + padding).
    pub content_rect: Rect,
    /// Normalized text payload for text leaf or form-input boxes.
    pub text: Option<String>,
    /// Child layout boxes in paint order.
    pub children: Vec<LayoutBox>,
}

impl LayoutBox {
    /// Estimates heap bytes owned by this `LayoutBox` subtree (text payloads + child vectors).
    pub fn heap_memory_bytes(&self) -> usize {
        let mut total = self.text.as_ref().map_or(0, String::capacity)
            + self.children.capacity() * std::mem::size_of::<LayoutBox>();
        for child in &self.children {
            total += child.heap_memory_bytes();
        }
        total
    }

    /// Recursively shrinks child vectors and normalized text strings to fit.
    pub fn shrink_to_fit(&mut self) {
        if let Some(ref mut t) = self.text {
            t.shrink_to_fit();
        }
        self.children.shrink_to_fit();
        for child in &mut self.children {
            child.shrink_to_fit();
        }
    }
}

/// Complete layout result for a document at a specific [`Viewport`].
#[derive(Debug, Clone)]
pub struct LayoutResult {
    pub root: Option<LayoutBox>,
    /// Flat O(1) lookup from `NodeId.index()` to world-space border-box [`Rect`].
    pub node_rects: Vec<Option<Rect>>,
    pub content_width: f32,
    pub content_height: f32,
}

impl LayoutResult {
    /// Returns the world-space border-box [`Rect`] for `node`, if laid out and visible.
    #[inline]
    pub fn rect_of(&self, node: NodeId) -> Option<Rect> {
        self.node_rects.get(node.index()).copied().flatten()
    }

    /// Estimates heap + inline RAM usage of this `LayoutResult` in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let mut total = std::mem::size_of::<Self>()
            + self.node_rects.capacity() * std::mem::size_of::<Option<Rect>>();
        if let Some(ref root) = self.root {
            total += root.heap_memory_bytes();
        }
        total
    }

    /// Shrinks the `node_rects` table and recursive `LayoutBox` tree to fit.
    pub fn shrink_to_fit(&mut self) {
        self.node_rects.shrink_to_fit();
        if let Some(ref mut root) = self.root {
            root.shrink_to_fit();
        }
    }
}

/// Taffy-backed Block / Flexbox / CSS Grid layout engine.
pub struct LayoutEngine {
    measurer: Arc<dyn TextMeasurer>,
}

impl Default for LayoutEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl LayoutEngine {
    pub fn new() -> Self {
        Self {
            measurer: Arc::new(DefaultTextMeasurer),
        }
    }

    pub fn with_text_measurer(measurer: Arc<dyn TextMeasurer>) -> Self {
        Self { measurer }
    }

    pub fn measurer(&self) -> &dyn TextMeasurer {
        self.measurer.as_ref()
    }

    /// Lays out `dom` + `styles` inside `viewport`, producing world-space [`Rect`]s.
    pub fn compute_layout(
        &self,
        dom: &ArenaDom,
        styles: &StyleTree,
        viewport: Viewport,
    ) -> LayoutResult {
        let mut taffy: TaffyTree<LeafContext> = TaffyTree::with_capacity(dom.node_count());
        let mut node_map: Vec<BuildMapping> = Vec::with_capacity(dom.node_count());

        let root_dom = dom
            .html_element()
            .or_else(|| dom.body_element())
            .unwrap_or_else(|| dom.document());

        let root_taffy = match build_taffy_node(
            dom,
            styles,
            root_dom,
            &mut taffy,
            &mut node_map,
            true,
            false,
            None,
        ) {
            Some(id) => id,
            None => {
                return LayoutResult {
                    root: None,
                    node_rects: vec![None; dom.node_count()],
                    content_width: viewport.width as f32,
                    content_height: 0.0,
                };
            }
        };

        // Ensure root fills viewport width cleanly while height grows to fit content.
        if let Ok(mut root_style) = taffy.style(root_taffy).cloned() {
            root_style.size.width = Dimension::length(viewport.width as f32);
            root_style.min_size.width = Dimension::length(viewport.width as f32);
            let _ = taffy.set_style(root_taffy, root_style);
        }

        let available = Size {
            width: AvailableSpace::Definite(viewport.width as f32),
            height: AvailableSpace::MaxContent,
        };

        let measurer = self.measurer.as_ref();
        let vp_w = viewport.width as f32;
        let _ = taffy.compute_layout_with_measure(
            root_taffy,
            available,
            |known, avail, _taffy_id, ctx, _style| {
                measure_leaf(known, avail, ctx, measurer, vp_w)
            },
        );

        let mut lookup_map = ahash::AHashMap::with_capacity(node_map.len());
        for m in node_map {
            lookup_map.insert(m.taffy_id, (m.dom_node, m.text));
        }

        let mut node_rects = vec![None; dom.node_count()];
        let mut max_right = viewport.width as f32;
        let mut max_bottom = 0.0f32;

        let root_box = extract_layout_box(
            &taffy,
            root_taffy,
            0.0,
            0.0,
            &lookup_map,
            &mut node_rects,
            &mut max_right,
            &mut max_bottom,
        );

        LayoutResult {
            root: Some(root_box),
            node_rects,
            content_width: max_right.max(viewport.width as f32),
            content_height: max_bottom,
        }
    }
}

struct BuildMapping {
    taffy_id: TaffyNodeId,
    dom_node: Option<NodeId>,
    text: Option<String>,
}

fn is_inline_display(d: DisplayMode) -> bool {
    matches!(d, DisplayMode::Inline | DisplayMode::InlineBlock)
}

fn collect_composed_children(
    dom: &ArenaDom,
    node_id: NodeId,
    active_shadow_host: Option<NodeId>,
) -> Vec<(NodeId, Option<NodeId>)> {
    let (iter_parent, child_host) = if let Some(sr) = dom.shadow_root(node_id) {
        (sr, Some(node_id))
    } else {
        (node_id, active_shadow_host)
    };
    let mut out = Vec::new();
    for c in dom.children(iter_parent) {
        let is_slot = dom
            .node(c)
            .as_element()
            .is_some_and(|el| el.tag_name() == "slot");
        if is_slot {
            if let Some(host) = child_host {
                for slotted in dom.assigned_slot_nodes(host, c) {
                    out.push((slotted, active_shadow_host));
                }
                continue;
            }
        }
        out.push((c, child_host));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_taffy_node(
    dom: &ArenaDom,
    styles: &StyleTree,
    node_id: NodeId,
    taffy: &mut TaffyTree<LeafContext>,
    mappings: &mut Vec<BuildMapping>,
    is_root: bool,
    in_flex_or_grid: bool,
    shadow_host: Option<NodeId>,
) -> Option<TaffyNodeId> {
    let style = styles.get(node_id);
    if style.display == DisplayMode::None {
        return None;
    }

    match &dom.node(node_id).kind {
        NodeKind::Document | NodeKind::DocumentFragment => {
            let mut children = Vec::new();
            for c in dom.children(node_id) {
                if let Some(tid) =
                    build_taffy_node(dom, styles, c, taffy, mappings, false, false, shadow_host)
                {
                    children.push(tid);
                }
            }
            let tid = taffy
                .new_with_children(
                    Style {
                        display: Display::Block,
                        ..Style::DEFAULT
                    },
                    &children,
                )
                .ok()?;
            mappings.push(BuildMapping {
                taffy_id: tid,
                dom_node: Some(node_id),
                text: None,
            });
            Some(tid)
        }
        NodeKind::Text(raw) => {
            let norm = normalize_text(raw, style.white_space);
            if norm.is_empty() {
                return None;
            }
            // Skip pure-whitespace text nodes between block siblings (unless preformatted).
            if norm.trim().is_empty()
                && !matches!(
                    style.white_space,
                    WhiteSpaceMode::Pre | WhiteSpaceMode::PreWrap
                )
            {
                return None;
            }
            let text = if matches!(
                style.white_space,
                WhiteSpaceMode::Pre | WhiteSpaceMode::PreWrap
            ) {
                norm
            } else {
                norm.trim().to_owned()
            };
            if text.is_empty() {
                return None;
            }

            let mut leaf_style = Style::DEFAULT;
            leaf_style.display = Display::Block;
            leaf_style.flex_shrink = 1.0;
            if !in_flex_or_grid
                && matches!(style.text_align, CssTextAlign::Center | CssTextAlign::Right)
            {
                leaf_style.size.width = Dimension::percent(1.0);
            }
            let ctx = LeafContext::Text {
                text: text.clone(),
                font_size: style.font_size,
                font_weight: style.font_weight,
                monospace: style.monospace,
                line_height: style.line_height,
                white_space: style.white_space,
            };
            let tid = taffy.new_leaf_with_context(leaf_style, ctx).ok()?;
            mappings.push(BuildMapping {
                taffy_id: tid,
                dom_node: Some(node_id),
                text: Some(text),
            });
            Some(tid)
        }
        NodeKind::Element(el) => {
            let tag = el.tag_name();

            // Special replaced elements: <img>, <video>, <audio>, <br>, <input>, <textarea>
            if tag == "br" {
                let tid = taffy
                    .new_leaf_with_context(
                        Style {
                            display: Display::Block,
                            ..Style::DEFAULT
                        },
                        LeafContext::LineBreak {
                            line_height: style.line_height,
                        },
                    )
                    .ok()?;
                mappings.push(BuildMapping {
                    taffy_id: tid,
                    dom_node: Some(node_id),
                    text: None,
                });
                return Some(tid);
            }

            if tag == "img" {
                let attr_w = el
                    .get_attr("width")
                    .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok());
                let attr_h = el
                    .get_attr("height")
                    .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok());
                let (nat_w, nat_h) = match (attr_w, attr_h, style.aspect_ratio) {
                    (Some(w), Some(h), _) => (w, h),
                    (Some(w), None, Some(r)) => (w, (w / r).max(1.0)),
                    (None, Some(h), Some(r)) => ((h * r).max(1.0), h),
                    (None, None, Some(r)) => (320.0, (320.0 / r).max(1.0)),
                    (Some(w), None, None) => (w, (w / 1.5).max(1.0)),
                    (None, Some(h), None) => ((h * 1.5).max(1.0), h),
                    (None, None, None) => (120.0, 80.0),
                };
                let mut tstyle = to_taffy_style(style, false);
                tstyle.item_is_replaced = true;
                let tid = taffy
                    .new_leaf_with_context(
                        tstyle,
                        LeafContext::Image {
                            natural_width: nat_w,
                            natural_height: nat_h,
                        },
                    )
                    .ok()?;
                mappings.push(BuildMapping {
                    taffy_id: tid,
                    dom_node: Some(node_id),
                    text: None,
                });
                return Some(tid);
            }

            if tag == "video" || tag == "audio" {
                let attr_w = el
                    .get_attr("width")
                    .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok());
                let attr_h = el
                    .get_attr("height")
                    .and_then(|v| v.trim().trim_end_matches("px").parse::<f32>().ok());
                let (nat_w, nat_h) = if tag == "audio" {
                    (attr_w.unwrap_or(320.0), attr_h.unwrap_or(48.0))
                } else {
                    let ratio = style.aspect_ratio.unwrap_or(16.0 / 9.0);
                    let w = attr_w.unwrap_or(360.0);
                    let h = attr_h.unwrap_or_else(|| (w / ratio).max(1.0));
                    (w, h)
                };
                let mut tstyle = to_taffy_style(style, false);
                tstyle.item_is_replaced = true;
                let tid = taffy
                    .new_leaf_with_context(
                        tstyle,
                        LeafContext::Image {
                            natural_width: nat_w,
                            natural_height: nat_h,
                        },
                    )
                    .ok()?;
                mappings.push(BuildMapping {
                    taffy_id: tid,
                    dom_node: Some(node_id),
                    text: None,
                });
                return Some(tid);
            }

            if tag == "input" || tag == "textarea" {
                let label = el
                    .get_attr("value")
                    .filter(|s| !s.is_empty())
                    .or_else(|| el.get_attr("placeholder"))
                    .unwrap_or("")
                    .to_owned();
                let tstyle = to_taffy_style(style, false);
                let tid = taffy
                    .new_leaf_with_context(
                        tstyle,
                        LeafContext::Input {
                            text: label.clone(),
                            font_size: style.font_size,
                            font_weight: style.font_weight,
                            monospace: style.monospace,
                            line_height: style.line_height,
                        },
                    )
                    .ok()?;
                mappings.push(BuildMapping {
                    taffy_id: tid,
                    dom_node: Some(node_id),
                    text: Some(label),
                });
                return Some(tid);
            }

            let is_container_flex_or_grid =
                matches!(style.display, DisplayMode::Flex | DisplayMode::Grid);

            // Build children (composing ShadowRoot + `<slot>` projections when present).
            // For Block containers that hold multiple consecutive inline/text siblings, wrap each
            // multi-item inline run in an anonymous wrapping flex-row so inline tags flow horizontally!
            let raw_children = collect_composed_children(dom, node_id, shadow_host);
            let mut taffy_children: Vec<TaffyNodeId> = Vec::new();

            if style.display == DisplayMode::Block && !is_root {
                let mut inline_run: Vec<TaffyNodeId> = Vec::new();
                for (c, c_host) in raw_children {
                    let c_style = styles.get(c);
                    if c_style.display == DisplayMode::None {
                        continue;
                    }
                    let c_is_inline = match &dom.node(c).kind {
                        NodeKind::Text(_) => true,
                        NodeKind::Element(cel) => {
                            cel.tag_name() != "br" && is_inline_display(c_style.display)
                        }
                        _ => false,
                    };

                    if let Some(tid) =
                        build_taffy_node(dom, styles, c, taffy, mappings, false, false, c_host)
                    {
                        if c_is_inline {
                            inline_run.push(tid);
                        } else {
                            flush_inline_run(&mut inline_run, &mut taffy_children, taffy, mappings);
                            taffy_children.push(tid);
                        }
                    }
                }
                flush_inline_run(&mut inline_run, &mut taffy_children, taffy, mappings);
            } else {
                for (c, c_host) in raw_children {
                    if let Some(tid) = build_taffy_node(
                        dom,
                        styles,
                        c,
                        taffy,
                        mappings,
                        false,
                        is_container_flex_or_grid,
                        c_host,
                    ) {
                        taffy_children.push(tid);
                    }
                }
            }

            let mut tstyle = to_taffy_style(style, in_flex_or_grid);
            if is_inline_display(style.display) && !in_flex_or_grid {
                // Inline / inline-block elements lay out their children horizontally and wrap.
                tstyle.display = Display::Flex;
                tstyle.flex_direction = FlexDirection::Row;
                tstyle.flex_wrap = FlexWrap::Wrap;
                tstyle.align_items = Some(AlignItems::Baseline);
            }

            let tid = if taffy_children.is_empty() {
                taffy.new_leaf(tstyle).ok()?
            } else {
                taffy.new_with_children(tstyle, &taffy_children).ok()?
            };
            mappings.push(BuildMapping {
                taffy_id: tid,
                dom_node: Some(node_id),
                text: None,
            });
            Some(tid)
        }
        NodeKind::Doctype | NodeKind::Comment(_) => None,
    }
}

fn flush_inline_run(
    inline_run: &mut Vec<TaffyNodeId>,
    out_children: &mut Vec<TaffyNodeId>,
    taffy: &mut TaffyTree<LeafContext>,
    mappings: &mut Vec<BuildMapping>,
) {
    if inline_run.is_empty() {
        return;
    }
    if inline_run.len() == 1 {
        // Single inline/text child in a Block box: let Block layout give it full definite width.
        out_children.push(inline_run.pop().unwrap());
        return;
    }
    let children = std::mem::take(inline_run);
    let anon_style = Style {
        display: Display::Flex,
        flex_direction: FlexDirection::Row,
        flex_wrap: FlexWrap::Wrap,
        align_items: Some(AlignItems::Center),
        gap: Size {
            width: length(4.0_f32),
            height: length(2.0_f32),
        },
        ..Style::DEFAULT
    };
    if let Ok(wrapper) = taffy.new_with_children(anon_style, &children) {
        mappings.push(BuildMapping {
            taffy_id: wrapper,
            dom_node: None,
            text: None,
        });
        out_children.push(wrapper);
    }
}

fn to_taffy_style(s: &ComputedStyle, in_flex_or_grid: bool) -> Style {
    let display = match s.display {
        DisplayMode::None => Display::None,
        DisplayMode::Block => Display::Block,
        DisplayMode::Flex => Display::Flex,
        DisplayMode::Grid => Display::Grid,
        DisplayMode::Inline | DisplayMode::InlineBlock => {
            if in_flex_or_grid {
                Display::Block
            } else {
                Display::Flex
            }
        }
    };

    let flex_direction = match s.flex_direction {
        FlexDir::Row => FlexDirection::Row,
        FlexDir::RowReverse => FlexDirection::RowReverse,
        FlexDir::Column => FlexDirection::Column,
        FlexDir::ColumnReverse => FlexDirection::ColumnReverse,
    };

    let flex_wrap = match s.flex_wrap {
        FlexWrapMode::NoWrap => FlexWrap::NoWrap,
        FlexWrapMode::Wrap => FlexWrap::Wrap,
        FlexWrapMode::WrapReverse => FlexWrap::WrapReverse,
    };

    let justify_content = s
        .justify_content
        .map(|j| match j {
            JustifyMode::Start => JustifyContent::FlexStart,
            JustifyMode::End => JustifyContent::FlexEnd,
            JustifyMode::Center => JustifyContent::Center,
            JustifyMode::SpaceBetween => JustifyContent::SpaceBetween,
            JustifyMode::SpaceAround => JustifyContent::SpaceAround,
            JustifyMode::SpaceEvenly => JustifyContent::SpaceEvenly,
        })
        .or_else(|| {
            if is_inline_display(s.display) && !in_flex_or_grid {
                match s.text_align {
                    CssTextAlign::Center => Some(JustifyContent::Center),
                    CssTextAlign::Right => Some(JustifyContent::FlexEnd),
                    _ => None,
                }
            } else {
                None
            }
        });

    let map_align = |a: AlignMode| match a {
        AlignMode::Start => AlignItems::FlexStart,
        AlignMode::End => AlignItems::FlexEnd,
        AlignMode::Center => AlignItems::Center,
        AlignMode::Stretch => AlignItems::Stretch,
        AlignMode::Baseline => AlignItems::Baseline,
    };

    let map_overflow = |o: OverflowMode| match o {
        OverflowMode::Visible => Overflow::Visible,
        OverflowMode::Hidden => Overflow::Hidden,
        OverflowMode::Scroll | OverflowMode::Auto => Overflow::Scroll,
    };

    let position = match s.position {
        PositionMode::Absolute | PositionMode::Fixed => Position::Absolute,
        PositionMode::Static | PositionMode::Relative => Position::Relative,
    };

    let grid_column = match s.grid_column_span {
        Some(n) => Line {
            start: span(n),
            end: GridPlacement::Auto,
        },
        None => Line::default(),
    };
    let grid_row = match s.grid_row_span {
        Some(n) => Line {
            start: span(n),
            end: GridPlacement::Auto,
        },
        None => Line::default(),
    };

    Style {
        display,
        box_sizing: match s.box_sizing {
            BoxSizingMode::BorderBox => BoxSizing::BorderBox,
            BoxSizingMode::ContentBox => BoxSizing::ContentBox,
        },
        overflow: Point {
            x: map_overflow(s.overflow_x),
            y: map_overflow(s.overflow_y),
        },
        position,
        inset: TaffyRect {
            top: to_lpa(s.inset.top),
            right: to_lpa(s.inset.right),
            bottom: to_lpa(s.inset.bottom),
            left: to_lpa(s.inset.left),
        },
        size: Size {
            width: to_dim(s.width),
            height: to_dim(s.height),
        },
        min_size: Size {
            width: to_dim(s.min_width),
            height: to_dim(s.min_height),
        },
        max_size: Size {
            width: to_dim(s.max_width),
            height: to_dim(s.max_height),
        },
        aspect_ratio: s.aspect_ratio,
        margin: TaffyRect {
            top: to_lpa(s.margin.top),
            right: to_lpa(s.margin.right),
            bottom: to_lpa(s.margin.bottom),
            left: to_lpa(s.margin.left),
        },
        padding: TaffyRect {
            top: to_lp(s.padding.top),
            right: to_lp(s.padding.right),
            bottom: to_lp(s.padding.bottom),
            left: to_lp(s.padding.left),
        },
        border: TaffyRect {
            top: LengthPercentage::length(s.border_width.top),
            right: LengthPercentage::length(s.border_width.right),
            bottom: LengthPercentage::length(s.border_width.bottom),
            left: LengthPercentage::length(s.border_width.left),
        },
        gap: Size {
            width: LengthPercentage::length(s.column_gap),
            height: LengthPercentage::length(s.row_gap),
        },
        flex_direction,
        flex_wrap,
        justify_content,
        align_items: s.align_items.map(map_align),
        align_self: s.align_self.map(map_align),
        flex_grow: s.flex_grow,
        flex_shrink: s.flex_shrink,
        flex_basis: to_dim(s.flex_basis),
        grid_template_columns: s
            .grid_template_columns
            .iter()
            .map(to_grid_template_component)
            .collect(),
        grid_template_rows: s
            .grid_template_rows
            .iter()
            .map(to_grid_template_component)
            .collect(),
        grid_column,
        grid_row,
        ..Style::DEFAULT
    }
}

fn to_dim(sz: CssSize) -> Dimension {
    match sz {
        CssSize::Auto => Dimension::auto(),
        CssSize::Px(v) => Dimension::length(v),
        CssSize::Percent(p) => Dimension::percent(p),
    }
}

fn to_lp(sz: CssSize) -> LengthPercentage {
    match sz {
        CssSize::Auto => LengthPercentage::length(0.0),
        CssSize::Px(v) => LengthPercentage::length(v.max(0.0)),
        CssSize::Percent(p) => LengthPercentage::percent(p.max(0.0)),
    }
}

fn to_lpa(sz: CssSize) -> LengthPercentageAuto {
    match sz {
        CssSize::Auto => LengthPercentageAuto::auto(),
        CssSize::Px(v) => LengthPercentageAuto::length(v),
        CssSize::Percent(p) => LengthPercentageAuto::percent(p),
    }
}

fn to_grid_template_component(def: &GridTrackDef) -> GridTemplateComponent<String> {
    match def {
        GridTrackDef::RepeatCount(count, tracks) => {
            let inner: Vec<TrackSizingFunction> = tracks.iter().map(to_track_fn).collect();
            repeat(RepetitionCount::Count(*count), inner)
        }
        GridTrackDef::RepeatAutoFit(tracks) => {
            let inner: Vec<TrackSizingFunction> = tracks.iter().map(to_track_fn).collect();
            repeat(RepetitionCount::AutoFit, inner)
        }
        GridTrackDef::RepeatAutoFill(tracks) => {
            let inner: Vec<TrackSizingFunction> = tracks.iter().map(to_track_fn).collect();
            repeat(RepetitionCount::AutoFill, inner)
        }
        other => GridTemplateComponent::Single(to_track_fn(other)),
    }
}

fn to_track_fn(def: &GridTrackDef) -> TrackSizingFunction {
    match def {
        GridTrackDef::Px(v) => length(*v),
        GridTrackDef::Percent(p) => percent(*p),
        GridTrackDef::Fr(f) => flex(*f),
        GridTrackDef::Auto => auto(),
        GridTrackDef::MinMax(min_d, max_d) => {
            let min_fn: MinTrackSizingFunction = match min_d.as_ref() {
                GridTrackDef::Px(v) => length(*v),
                GridTrackDef::Percent(p) => percent(*p),
                GridTrackDef::Auto => auto(),
                _ => zero(),
            };
            let max_fn: MaxTrackSizingFunction = match max_d.as_ref() {
                GridTrackDef::Px(v) => length(*v),
                GridTrackDef::Percent(p) => percent(*p),
                GridTrackDef::Fr(f) => fr(*f),
                GridTrackDef::Auto => auto(),
                _ => fr(1.0_f32),
            };
            minmax(min_fn, max_fn)
        }
        _ => flex(1.0_f32),
    }
}

fn measure_leaf(
    known: Size<Option<f32>>,
    avail: Size<AvailableSpace>,
    ctx: Option<&mut LeafContext>,
    measurer: &dyn TextMeasurer,
    viewport_width: f32,
) -> Size<f32> {
    let Some(ctx) = ctx else {
        return Size {
            width: known.width.unwrap_or(0.0),
            height: known.height.unwrap_or(0.0),
        };
    };

    match ctx {
        LeafContext::LineBreak { line_height } => Size {
            width: known.width.unwrap_or(0.0),
            height: known.height.unwrap_or(*line_height),
        },
        LeafContext::Image {
            natural_width,
            natural_height,
        } => {
            let aspect = if *natural_height > 0.0 {
                *natural_width / *natural_height
            } else {
                1.5
            };
            let max_w = match avail.width {
                AvailableSpace::Definite(w) => w,
                AvailableSpace::MinContent => natural_width.min(viewport_width),
                AvailableSpace::MaxContent => *natural_width,
            };
            match (known.width, known.height) {
                (Some(w), Some(h)) => Size {
                    width: w,
                    height: h,
                },
                (Some(w), None) => Size {
                    width: w,
                    height: (w / aspect).max(1.0),
                },
                (None, Some(h)) => Size {
                    width: (h * aspect).min(max_w).max(1.0),
                    height: h,
                },
                (None, None) => {
                    let w = natural_width.min(max_w).max(1.0);
                    let h = if *natural_width > 0.0 {
                        w / aspect
                    } else {
                        *natural_height
                    };
                    Size {
                        width: w,
                        height: h.max(1.0),
                    }
                }
            }
        }
        LeafContext::Input {
            text,
            font_size,
            font_weight,
            monospace,
            line_height,
        } => {
            let text_w = measurer.measure_width(text, *font_size, *font_weight, *monospace);
            let intrinsic_w = text_w.max(160.0).min(viewport_width - 24.0).max(60.0);
            Size {
                width: known.width.unwrap_or(intrinsic_w),
                height: known.height.unwrap_or(line_height.max(*font_size + 12.0)),
            }
        }
        LeafContext::Text {
            text,
            font_size,
            font_weight,
            monospace,
            line_height,
            white_space,
        } => {
            let single_line_w =
                measurer.measure_width(text, *font_size, *font_weight, *monospace);
            let max_w = match known.width {
                Some(w) => w,
                None => match avail.width {
                    AvailableSpace::Definite(w) => w,
                    AvailableSpace::MaxContent => single_line_w,
                    AvailableSpace::MinContent => text
                        .split_ascii_whitespace()
                        .map(|w| measurer.measure_width(w, *font_size, *font_weight, *monospace))
                        .fold(0.0f32, f32::max)
                        .min(viewport_width),
                },
            };

            let lines = wrap_text_lines(
                text,
                max_w.max(*font_size),
                *font_size,
                *font_weight,
                *monospace,
                *white_space,
                measurer,
            );
            let max_line_w = lines
                .iter()
                .map(|l| measurer.measure_width(l, *font_size, *font_weight, *monospace))
                .fold(0.0f32, f32::max);
            let width = known.width.unwrap_or_else(|| match avail.width {
                AvailableSpace::Definite(w) => max_line_w.min(w),
                _ => max_line_w,
            });
            let height = known
                .height
                .unwrap_or_else(|| (lines.len().max(1) as f32) * (*line_height));

            Size {
                width: width.ceil(),
                height: height.ceil(),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_layout_box(
    taffy: &TaffyTree<LeafContext>,
    taffy_id: TaffyNodeId,
    offset_x: f32,
    offset_y: f32,
    lookup: &ahash::AHashMap<TaffyNodeId, (Option<NodeId>, Option<String>)>,
    node_rects: &mut [Option<Rect>],
    max_right: &mut f32,
    max_bottom: &mut f32,
) -> LayoutBox {
    let layout = taffy.layout(taffy_id).copied().unwrap_or_default();
    let x = offset_x + layout.location.x;
    let y = offset_y + layout.location.y;
    let rect = Rect::new(x, y, layout.size.width, layout.size.height);

    let content_x = x + layout.border.left + layout.padding.left;
    let content_y = y + layout.border.top + layout.padding.top;
    let content_w = (layout.size.width
        - layout.border.left
        - layout.border.right
        - layout.padding.left
        - layout.padding.right)
        .max(0.0);
    let content_h = (layout.size.height
        - layout.border.top
        - layout.border.bottom
        - layout.padding.top
        - layout.padding.bottom)
        .max(0.0);
    let content_rect = Rect::new(content_x, content_y, content_w, content_h);

    if rect.right() > *max_right {
        *max_right = rect.right();
    }
    if rect.bottom() > *max_bottom {
        *max_bottom = rect.bottom();
    }

    let (dom_node, text) = lookup
        .get(&taffy_id)
        .cloned()
        .unwrap_or((None, None));

    if let Some(nid) = dom_node {
        if let Some(slot) = node_rects.get_mut(nid.index()) {
            *slot = Some(rect);
        }
    }

    let child_ids = taffy.children(taffy_id).unwrap_or_default();
    let mut children = Vec::with_capacity(child_ids.len());
    for cid in child_ids {
        children.push(extract_layout_box(
            taffy,
            cid,
            x,
            y,
            lookup,
            node_rects,
            max_right,
            max_bottom,
        ));
    }

    LayoutBox {
        dom_node,
        rect,
        content_rect,
        text,
        children,
    }
}
