//! DisplayList builder translating laid-out boxes into flat [`DisplayCommand`]s
//! and interactive tap hitboxes.

use kestrel_types::{Color, DisplayCommand, DisplayList, Rect, Viewport};

use crate::css::{ComputedStyle, CssTextAlign, DisplayMode, OverflowMode, StyleTree, VisibilityMode};
use crate::dom::{resolve_url, ArenaDom, NodeId, NodeKind};
use crate::layout::{wrap_text_lines, LayoutBox, LayoutResult, TextMeasurer};

/// Playable HTML5 `<video>` / `<audio>` tap metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTarget {
    pub src: String,
    pub poster: String,
    pub title: String,
}

/// Interactive HTML `<input>` / `<textarea>` form control metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputTarget {
    pub name: String,
    pub value: String,
    pub placeholder: String,
    pub form_action: String,
    pub form_method: String,
}

/// Interactive tap target tracked alongside [`DisplayList`] for hit-testing `<a href>` hyperlinks,
/// JavaScript `click` listeners, HTML5 `<video>`/`<audio>` players, and `<input>` form controls.
#[derive(Debug, Clone, PartialEq)]
pub struct InteractiveHitbox {
    pub rect: Rect,
    pub node_id: NodeId,
    pub href: Option<String>,
    pub has_js_click: bool,
    pub media: Option<MediaTarget>,
    pub input: Option<InputTarget>,
}

/// Output of the paint stage.
#[derive(Debug, Clone)]
pub struct PaintOutput {
    pub display_list: DisplayList,
    pub hitboxes: Vec<InteractiveHitbox>,
}

/// Builds a flat [`DisplayList`] and interactive hitbox list from `dom`, `styles`, and `layout`.
pub fn build_display_list(
    dom: &ArenaDom,
    styles: &StyleTree,
    layout: &LayoutResult,
    viewport: Viewport,
    base_url: &str,
    measurer: &dyn TextMeasurer,
) -> PaintOutput {
    let background = resolve_root_background(dom, styles);
    let mut display_list = DisplayList::new(viewport, background);
    display_list.content_width = layout.content_width.max(viewport.width as f32);
    display_list.content_height = layout.content_height.max(1.0);

    let mut hitboxes = Vec::new();
    if let Some(ref root) = layout.root {
        paint_box(
            root,
            dom,
            styles,
            base_url,
            measurer,
            1.0,
            None,
            &mut display_list,
            &mut hitboxes,
        );
    }

    PaintOutput {
        display_list,
        hitboxes,
    }
}

fn resolve_root_background(dom: &ArenaDom, styles: &StyleTree) -> Color {
    if let Some(body) = dom.body_element() {
        let c = styles.get(body).background_color;
        if !c.is_transparent() {
            return c;
        }
    }
    if let Some(html) = dom.html_element() {
        let c = styles.get(html).background_color;
        if !c.is_transparent() {
            return c;
        }
    }
    Color::WHITE
}

fn apply_opacity(c: Color, opacity: f32) -> Color {
    if opacity >= 0.999 {
        return c;
    }
    let a = ((c.a as f32) * opacity.clamp(0.0, 1.0)).round() as u8;
    Color::rgba(c.r, c.g, c.b, a)
}

fn node_has_click_handler(dom: &ArenaDom, node_id: NodeId) -> bool {
    let node = dom.node(node_id);
    if node.has_click_listener() {
        return true;
    }
    node.as_element()
        .and_then(|el| el.get_attr("onclick"))
        .is_some_and(|s| !s.trim().is_empty())
}

fn resolve_media_src(dom: &ArenaDom, node_id: NodeId, base_url: &str) -> String {
    if let Some(el) = dom.node(node_id).as_element() {
        if let Some(raw) = el.get_attr("src").map(str::trim).filter(|s| !s.is_empty()) {
            return resolve_url(base_url, raw);
        }
    }
    for child in dom.children(node_id) {
        if let Some(cel) = dom.node(child).as_element() {
            if cel.tag_name() == "source" {
                if let Some(raw) = cel.get_attr("src").map(str::trim).filter(|s| !s.is_empty()) {
                    return resolve_url(base_url, raw);
                }
            }
        }
    }
    String::new()
}

fn find_enclosing_form(dom: &ArenaDom, node_id: NodeId, base_url: &str) -> (String, String) {
    let mut cur = dom.parent(node_id);
    let mut hops = 0usize;
    while let Some(id) = cur {
        hops += 1;
        if hops > 64 {
            break;
        }
        if let Some(el) = dom.node(id).as_element() {
            if el.tag_name() == "form" {
                let action = el
                    .get_attr("action")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| resolve_url(base_url, raw))
                    .unwrap_or_else(|| base_url.to_owned());
                let method = el
                    .get_attr("method")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|m| m.to_ascii_uppercase())
                    .unwrap_or_else(|| "GET".to_owned());
                return (action, method);
            }
        }
        cur = dom.parent(id);
    }
    (base_url.to_owned(), "GET".to_owned())
}

#[allow(clippy::too_many_arguments)]
fn paint_box(
    b: &LayoutBox,
    dom: &ArenaDom,
    styles: &StyleTree,
    base_url: &str,
    measurer: &dyn TextMeasurer,
    inherited_opacity: f32,
    inherited_link: Option<(NodeId, &str)>,
    dl: &mut DisplayList,
    hitboxes: &mut Vec<InteractiveHitbox>,
) {
    let Some(node_id) = b.dom_node else {
        // Anonymous inline-run wrapper: paint children directly.
        for child in &b.children {
            paint_box(
                child,
                dom,
                styles,
                base_url,
                measurer,
                inherited_opacity,
                inherited_link,
                dl,
                hitboxes,
            );
        }
        return;
    };

    let style = styles.get(node_id);
    if style.display == DisplayMode::None {
        return;
    }

    let opacity = inherited_opacity * style.opacity;
    if opacity <= 0.001 {
        return;
    }

    let visible = style.visibility == VisibilityMode::Visible;
    let node = dom.node(node_id);

    match &node.kind {
        NodeKind::Text(_) => {
            if visible {
                if let Some(ref text) = b.text {
                    paint_text_lines(b.rect, text, style, opacity, measurer, dl);
                }
            }
        }
        NodeKind::Element(el) => {
            let tag = el.tag_name();
            let skip_unmasked_icon = style.has_mask_image && b.children.is_empty();
            if visible && !b.rect.is_empty() && !skip_unmasked_icon {
                paint_box_decoration(b.rect, style, opacity, dl);
            }

            let clips = matches!(
                style.overflow_x,
                OverflowMode::Hidden | OverflowMode::Scroll | OverflowMode::Auto
            ) || matches!(
                style.overflow_y,
                OverflowMode::Hidden | OverflowMode::Scroll | OverflowMode::Auto
            );
            if clips && !b.rect.is_empty() {
                dl.push(DisplayCommand::PushClip { rect: b.rect });
            }

            // Replaced elements: <img>, <video>/<audio>, and <input>/<textarea>.
            let mut media_target: Option<MediaTarget> = None;
            let mut input_target: Option<InputTarget> = None;

            if visible && tag == "img" && !b.content_rect.is_empty() {
                let raw_src = el.get_attr("src").unwrap_or("");
                let image_key = resolve_url(base_url, raw_src);
                let alt = el.get_attr("alt").unwrap_or("").to_owned();
                let natural_width = el
                    .get_attr("width")
                    .and_then(|v| v.trim().trim_end_matches("px").parse::<u32>().ok())
                    .unwrap_or(b.content_rect.width.round().max(1.0) as u32);
                let natural_height = el
                    .get_attr("height")
                    .and_then(|v| v.trim().trim_end_matches("px").parse::<u32>().ok())
                    .unwrap_or(b.content_rect.height.round().max(1.0) as u32);
                dl.push(DisplayCommand::DrawImage {
                    rect: b.content_rect,
                    image_key,
                    alt,
                    natural_width,
                    natural_height,
                });
            } else if visible && (tag == "video" || tag == "audio") && !b.content_rect.is_empty() {
                let media_src = resolve_media_src(dom, node_id, base_url);
                let poster_key = el
                    .get_attr("poster")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| resolve_url(base_url, raw))
                    .unwrap_or_default();
                let media_title = el
                    .get_attr("title")
                    .or_else(|| el.get_attr("data-title"))
                    .unwrap_or(if tag == "audio" { "Ses Oynat" } else { "Video" })
                    .to_owned();
                let duration_label = el.get_attr("data-duration").unwrap_or("");

                if !poster_key.is_empty() {
                    dl.push(DisplayCommand::DrawImage {
                        rect: b.content_rect,
                        image_key: poster_key.clone(),
                        alt: media_title.clone(),
                        natural_width: b.content_rect.width.round().max(1.0) as u32,
                        natural_height: b.content_rect.height.round().max(1.0) as u32,
                    });
                }

                // Subtle bottom scrim + centered crimson Play pill button.
                let scrim_h = (b.content_rect.height * 0.28).clamp(24.0, 56.0);
                dl.push(DisplayCommand::FillRect {
                    rect: Rect::new(
                        b.content_rect.x,
                        b.content_rect.bottom() - scrim_h,
                        b.content_rect.width,
                        scrim_h,
                    ),
                    color: apply_opacity(Color::rgba(0, 0, 0, 135), opacity),
                });

                let pill_w = 136.0f32.min((b.content_rect.width - 16.0).max(60.0));
                let pill_h = 42.0f32.min((b.content_rect.height - 8.0).max(28.0));
                let pill_x = b.content_rect.x + (b.content_rect.width - pill_w) * 0.5;
                let pill_y = b.content_rect.y + (b.content_rect.height - pill_h) * 0.5;
                let has_stream = !media_src.is_empty();
                let pill_color = if has_stream {
                    Color::rgba(230, 33, 23, 240)
                } else {
                    Color::rgba(60, 64, 67, 230)
                };
                dl.push(DisplayCommand::BorderRadius {
                    rect: Rect::new(pill_x, pill_y, pill_w, pill_h),
                    radii: [21.0; 4],
                    fill: Some(apply_opacity(pill_color, opacity)),
                    stroke: Some((apply_opacity(Color::rgba(255, 255, 255, 180), opacity), 1.5)),
                });
                let label = if has_stream { "▶ OYNAT" } else { "▶ VIDEO" };
                let label_w = measurer.measure_width(label, 14.0, 700, false);
                dl.push(DisplayCommand::DrawText {
                    rect: Rect::new(
                        pill_x + ((pill_w - label_w) * 0.5).max(8.0),
                        pill_y + (pill_h - 18.0) * 0.5,
                        label_w.min(pill_w),
                        18.0,
                    ),
                    text: label.to_owned(),
                    color: apply_opacity(Color::WHITE, opacity),
                    font_size: 14.0,
                    font_weight: 700,
                    italic: false,
                    underline: false,
                    monospace: false,
                    line_height: 18.0,
                });

                if !duration_label.is_empty() {
                    let dur_w = (measurer.measure_width(duration_label, 12.0, 700, false) + 12.0)
                        .clamp(38.0, 84.0);
                    let dur_h = 22.0f32;
                    let dur_x = (b.content_rect.right() - dur_w - 8.0).max(b.content_rect.x + 4.0);
                    let dur_y = (b.content_rect.bottom() - dur_h - 8.0).max(b.content_rect.y + 4.0);
                    dl.push(DisplayCommand::BorderRadius {
                        rect: Rect::new(dur_x, dur_y, dur_w, dur_h),
                        radii: [4.0; 4],
                        fill: Some(apply_opacity(Color::rgba(0, 0, 0, 210), opacity)),
                        stroke: None,
                    });
                    dl.push(DisplayCommand::DrawText {
                        rect: Rect::new(dur_x + 6.0, dur_y + 3.0, (dur_w - 8.0).max(16.0), 16.0),
                        text: duration_label.to_owned(),
                        color: apply_opacity(Color::WHITE, opacity),
                        font_size: 12.0,
                        font_weight: 700,
                        italic: false,
                        underline: false,
                        monospace: false,
                        line_height: 16.0,
                    });
                }

                if has_stream {
                    media_target = Some(MediaTarget {
                        src: media_src,
                        poster: poster_key,
                        title: media_title,
                    });
                }
            } else if visible && (tag == "input" || tag == "textarea") && !b.content_rect.is_empty()
            {
                if let Some(ref text) = b.text {
                    if !text.is_empty() {
                        let is_placeholder =
                            el.get_attr("value").is_none_or(|v| v.is_empty())
                                && el.get_attr("placeholder").is_some();
                        let mut text_style = style.clone();
                        if is_placeholder {
                            text_style.color = Color::TEXT_SECONDARY;
                        }
                        paint_text_lines(b.content_rect, text, &text_style, opacity, measurer, dl);
                    }
                }
                let input_type = el
                    .get_attr("type")
                    .map(|t| t.trim().to_ascii_lowercase())
                    .unwrap_or_else(|| "text".to_owned());
                let is_text_input = tag == "textarea"
                    || matches!(
                        input_type.as_str(),
                        "" | "text" | "search" | "url" | "email" | "tel" | "number" | "password"
                    );
                if is_text_input {
                    let (form_action, form_method) = find_enclosing_form(dom, node_id, base_url);
                    input_target = Some(InputTarget {
                        name: el.get_attr("name").unwrap_or("q").to_owned(),
                        value: el.get_attr("value").unwrap_or("").to_owned(),
                        placeholder: el.get_attr("placeholder").unwrap_or("Ara...").to_owned(),
                        form_action,
                        form_method,
                    });
                }
            }

            // Determine link / media / input / click hitbox metadata for this element.
            // Push BEFORE recursing into children so reverse hit-testing (`.rev()`) selects
            // innermost / topmost nested interactive targets first!
            let own_href = if tag == "a" {
                el.get_attr("href")
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|raw| resolve_url(base_url, raw))
            } else {
                None
            };
            let has_js_click = node_has_click_handler(dom, node_id);
            let title_attr = el.get_attr("title").map(ToOwned::to_owned);

            if visible && !b.rect.is_empty() {
                if let Some(media) = media_target {
                    dl.push(DisplayCommand::LinkHitbox {
                        rect: b.rect,
                        href: media.src.clone(),
                        title: Some(media.title.clone()),
                    });
                    hitboxes.push(InteractiveHitbox {
                        rect: b.rect,
                        node_id,
                        href: None,
                        has_js_click,
                        media: Some(media),
                        input: None,
                    });
                } else if let Some(input) = input_target {
                    let input_href = format!("kestrel-input://{}", node_id.0);
                    dl.push(DisplayCommand::LinkHitbox {
                        rect: b.rect,
                        href: input_href,
                        title: Some(input.placeholder.clone()),
                    });
                    hitboxes.push(InteractiveHitbox {
                        rect: b.rect,
                        node_id,
                        href: None,
                        has_js_click,
                        media: None,
                        input: Some(input),
                    });
                } else if let Some(ref href) = own_href {
                    dl.push(DisplayCommand::LinkHitbox {
                        rect: b.rect,
                        href: href.clone(),
                        title: title_attr,
                    });
                    hitboxes.push(InteractiveHitbox {
                        rect: b.rect,
                        node_id,
                        href: Some(href.clone()),
                        has_js_click,
                        media: None,
                        input: None,
                    });
                } else if has_js_click {
                    let event_href = format!("kestrel-event://click/{}", node_id.0);
                    dl.push(DisplayCommand::LinkHitbox {
                        rect: b.rect,
                        href: event_href,
                        title: title_attr,
                    });
                    hitboxes.push(InteractiveHitbox {
                        rect: b.rect,
                        node_id,
                        href: inherited_link.map(|(_, h)| h.to_owned()),
                        has_js_click: true,
                        media: None,
                        input: None,
                    });
                }
            }

            let child_link_ref = own_href
                .as_deref()
                .map(|h| (node_id, h))
                .or(inherited_link);

            for child in &b.children {
                paint_box(
                    child,
                    dom,
                    styles,
                    base_url,
                    measurer,
                    opacity,
                    child_link_ref,
                    dl,
                    hitboxes,
                );
            }

            if clips && !b.rect.is_empty() {
                dl.push(DisplayCommand::PopClip);
            }
        }
        NodeKind::Document | NodeKind::DocumentFragment => {
            for child in &b.children {
                paint_box(
                    child,
                    dom,
                    styles,
                    base_url,
                    measurer,
                    opacity,
                    inherited_link,
                    dl,
                    hitboxes,
                );
            }
        }
        NodeKind::Doctype | NodeKind::Comment(_) => {}
    }
}

fn paint_box_decoration(rect: Rect, style: &ComputedStyle, opacity: f32, dl: &mut DisplayList) {
    let fill_color = apply_opacity(style.background_color, opacity);
    let has_fill = !fill_color.is_transparent();
    let has_radius = style.border_radius.iter().any(|&r| r > 0.0);

    let bw = style.border_width;
    let bc = style.border_color;
    let uniform_border = (bw.top - bw.right).abs() < 0.01
        && (bw.top - bw.bottom).abs() < 0.01
        && (bw.top - bw.left).abs() < 0.01
        && bc.top == bc.right
        && bc.top == bc.bottom
        && bc.top == bc.left;

    if has_radius {
        let stroke = if bw.top > 0.0 {
            let sc = apply_opacity(bc.top, opacity);
            if !sc.is_transparent() {
                Some((sc, bw.top))
            } else {
                None
            }
        } else {
            None
        };
        if has_fill || stroke.is_some() {
            dl.push(DisplayCommand::BorderRadius {
                rect,
                radii: style.border_radius,
                fill: has_fill.then_some(fill_color),
                stroke,
            });
        }
        return;
    }

    if has_fill {
        dl.push(DisplayCommand::FillRect {
            rect,
            color: fill_color,
        });
    }

    if uniform_border {
        if bw.top > 0.0 {
            let sc = apply_opacity(bc.top, opacity);
            if !sc.is_transparent() {
                dl.push(DisplayCommand::StrokeRect {
                    rect,
                    color: sc,
                    width: bw.top,
                });
            }
        }
    } else {
        // Per-side border strips (e.g., `border-left: 3px solid ...` on blockquotes or card dividers).
        if bw.top > 0.0 {
            let sc = apply_opacity(bc.top, opacity);
            if !sc.is_transparent() {
                dl.push(DisplayCommand::FillRect {
                    rect: Rect::new(rect.x, rect.y, rect.width, bw.top),
                    color: sc,
                });
            }
        }
        if bw.bottom > 0.0 {
            let sc = apply_opacity(bc.bottom, opacity);
            if !sc.is_transparent() {
                dl.push(DisplayCommand::FillRect {
                    rect: Rect::new(rect.x, rect.bottom() - bw.bottom, rect.width, bw.bottom),
                    color: sc,
                });
            }
        }
        if bw.left > 0.0 {
            let sc = apply_opacity(bc.left, opacity);
            if !sc.is_transparent() {
                dl.push(DisplayCommand::FillRect {
                    rect: Rect::new(rect.x, rect.y, bw.left, rect.height),
                    color: sc,
                });
            }
        }
        if bw.right > 0.0 {
            let sc = apply_opacity(bc.right, opacity);
            if !sc.is_transparent() {
                dl.push(DisplayCommand::FillRect {
                    rect: Rect::new(rect.right() - bw.right, rect.y, bw.right, rect.height),
                    color: sc,
                });
            }
        }
    }
}

fn paint_text_lines(
    rect: Rect,
    text: &str,
    style: &ComputedStyle,
    opacity: f32,
    measurer: &dyn TextMeasurer,
    dl: &mut DisplayList,
) {
    if text.is_empty() || rect.width <= 0.0 {
        return;
    }
    let color = apply_opacity(style.color, opacity);
    if color.is_transparent() {
        return;
    }

    let lines = wrap_text_lines(
        text,
        rect.width.max(style.font_size),
        style.font_size,
        style.font_weight,
        style.monospace,
        style.white_space,
        measurer,
    );
    let line_h = style.line_height.max(style.font_size);

    for (idx, line) in lines.into_iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let line_w = measurer.measure_width(&line, style.font_size, style.font_weight, style.monospace);
        let x = match style.text_align {
            CssTextAlign::Center => rect.x + ((rect.width - line_w) * 0.5).max(0.0),
            CssTextAlign::Right => rect.x + (rect.width - line_w).max(0.0),
            CssTextAlign::Left | CssTextAlign::Justify => rect.x,
        };
        let y = rect.y + (idx as f32) * line_h;
        dl.push(DisplayCommand::DrawText {
            rect: Rect::new(x, y, line_w.min(rect.width.max(line_w)), line_h),
            text: line,
            color,
            font_size: style.font_size,
            font_weight: style.font_weight,
            italic: style.italic,
            underline: style.underline,
            monospace: style.monospace,
            line_height: line_h,
        });
    }
}
