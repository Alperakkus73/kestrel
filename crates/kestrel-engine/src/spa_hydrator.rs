//! Pure-Rust Progressive SPA Hydrator for Lite Rust mode (`0 WebView`).
//!
//! Large modern SPAs (YouTube Mobile Polymer/Closure, Reddit Shreddit WebComponents,
//! Next.js client-only shells) embed complete structured page data directly inside the
//! initial HTML payload (`ytInitialData`, `ytInitialPlayerResponse`, `<shreddit-post>`,
//! `__NEXT_DATA__`, OpenGraph metadata) while shipping multi-megabyte JS monoliths that
//! exceed mobile Lite-mode CPU/RAM budgets.
//!
//! This module progressively hydrates those embedded payloads into clean, semantic,
//! responsive mobile HTML5 (complete with real `<video>` streams/posters, interactive
//! `<form>` search inputs, thumbnails, and links) so Kestrel's pure-Rust engine renders
//! them in milliseconds at a fraction of Chromium/WebView memory.

use ahash::AHashSet;
use serde_json::Value;
use url::Url;

use crate::templates::escape_html;

/// Output of [`hydrate_html_if_needed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydratedDocument {
    /// Hydrated HTML5 document ready for `ArenaDom::parse_html`.
    pub html: String,
    /// When `true`, callers should skip fetching/executing the original site's heavy
    /// external `<script>` monoliths because this page was already hydrated natively.
    pub skip_external_scripts: bool,
    /// When `true`, callers should skip applying the original site's external stylesheets
    /// because the hydrated HTML carries its own compact mobile stylesheet.
    pub skip_external_stylesheets: bool,
    /// Short identifier of the hydrator that activated (e.g. `"youtube"`, `"reddit"`, `"spa-meta"`).
    pub hydrator: &'static str,
}

/// Inspects `(url, raw_html)` and returns a progressively hydrated mobile HTML5 document
/// when the page is a known skeleton SPA whose embedded payload can be rendered natively.
pub fn hydrate_html_if_needed(url: &str, html: &str) -> Option<HydratedDocument> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();

    if is_youtube_host(&host) {
        return hydrate_youtube(&parsed, html);
    }
    if is_reddit_host(&host) && html.contains("<shreddit-post") {
        return hydrate_reddit(&parsed, html);
    }
    if is_empty_spa_shell(html) {
        return hydrate_generic_spa_shell(&parsed, html);
    }
    None
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com"
        || host == "m.youtube.com"
        || host == "www.youtube.com"
        || host == "youtu.be"
        || host == "music.youtube.com"
}

fn is_reddit_host(host: &str) -> bool {
    host == "reddit.com" || host == "www.reddit.com" || host == "old.reddit.com"
}

// ============================================================================
// YouTube Progressive Hydrator (Home, Search, Watch, Shorts, Channels)
// ============================================================================

#[derive(Debug, Clone)]
struct YtVideoCard {
    video_id: String,
    title: String,
    channel: String,
    views: String,
    published: String,
    duration: String,
    thumbnail_url: String,
}

#[derive(Debug, Clone, Default)]
struct YtWatchDetails {
    video_id: String,
    title: String,
    author: String,
    views: String,
    published: String,
    duration: String,
    description: String,
    stream_url: Option<String>,
    stream_quality: String,
    playability_status: String,
    playability_reason: String,
}

fn hydrate_youtube(url: &Url, html: &str) -> Option<HydratedDocument> {
    let initial_data = extract_js_json_var(html, "ytInitialData");
    let player_response = extract_js_json_var(html, "ytInitialPlayerResponse");

    // Only activate when we actually have YouTube payload markers (avoid hijacking error pages).
    let has_yt_markers = initial_data.is_some()
        || player_response.is_some()
        || html.contains("ytInitialData")
        || html.contains("ytm-app");
    if !has_yt_markers {
        return None;
    }

    let watch_id = extract_youtube_video_id(url).or_else(|| {
        player_response
            .as_ref()
            .and_then(|p| p.pointer("/videoDetails/videoId"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    });

    let search_query = url
        .query_pairs()
        .find(|(k, _)| k == "search_query" || k == "q")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default();

    let mut cards: Vec<YtVideoCard> = Vec::new();
    let mut seen_ids: AHashSet<String> = AHashSet::new();
    if let Some(ref vid) = watch_id {
        seen_ids.insert(vid.clone());
    }
    if let Some(ref data) = initial_data {
        collect_yt_video_cards(data, &mut seen_ids, &mut cards, 0);
    }

    let rendered = if let Some(vid) = watch_id {
        let details = build_yt_watch_details(
            &vid,
            player_response.as_ref(),
            initial_data.as_ref(),
            html,
        );
        render_youtube_watch_html(&details, &cards, &search_query)
    } else {
        let heading = if !search_query.is_empty() {
            format!("Arama: {}", search_query)
        } else if url.path().starts_with("/@") {
            url.path().trim_start_matches('/').to_owned()
        } else if url.path().contains("/trending") {
            "Trendler".to_owned()
        } else {
            "YouTube Lite".to_owned()
        };
        render_youtube_feed_html(&heading, &search_query, &cards)
    };

    Some(HydratedDocument {
        html: rendered,
        skip_external_scripts: true,
        skip_external_stylesheets: true,
        hydrator: "youtube",
    })
}

fn extract_youtube_video_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        let seg = url.path().trim_start_matches('/').split('/').next()?;
        if seg.len() >= 8 {
            return Some(seg.to_owned());
        }
    }
    if url.path().starts_with("/watch") {
        if let Some((_, v)) = url.query_pairs().find(|(k, _)| k == "v") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    if let Some(rest) = url.path().strip_prefix("/shorts/") {
        let seg = rest.split('/').next().unwrap_or("").trim();
        if !seg.is_empty() {
            return Some(seg.to_owned());
        }
    }
    if let Some(rest) = url.path().strip_prefix("/embed/") {
        let seg = rest.split('/').next().unwrap_or("").trim();
        if !seg.is_empty() {
            return Some(seg.to_owned());
        }
    }
    None
}

/// Extracts a JS variable assignment containing either a hex-escaped single-quoted JSON string
/// (`var ytInitialData = '\x7b...\x7d';`) or a raw JSON object (`var ytInitialPlayerResponse = {...};`),
/// skipping `= null` placeholder declarations that YouTube emits earlier in the document.
pub fn extract_js_json_var(html: &str, var_name: &str) -> Option<Value> {
    let mut search_from = 0usize;
    while let Some(rel_idx) = html[search_from..].find(var_name) {
        let pos = search_from + rel_idx;
        let after_name = pos + var_name.len();
        search_from = after_name;

        // Ensure `var_name` is followed by optional `"]`/`']` and `=`.
        let tail = &html[after_name..];
        let trimmed = tail.trim_start();
        let after_eq = if let Some(rest) = trimmed.strip_prefix('=') {
            rest.trim_start()
        } else if let Some(rest) = trimmed
            .strip_prefix("']")
            .or_else(|| trimmed.strip_prefix("\"]"))
        {
            match rest.trim_start().strip_prefix('=') {
                Some(r) => r.trim_start(),
                None => continue,
            }
        } else {
            continue;
        };

        if let Some(rest) = after_eq.strip_prefix('\'') {
            if let Some(raw_escaped) = take_single_quoted_js_string(rest) {
                let decoded = unescape_js_hex_string(raw_escaped);
                if let Ok(val) = serde_json::from_str::<Value>(&decoded) {
                    if val.is_object() {
                        return Some(val);
                    }
                }
            }
        } else if after_eq.starts_with('{') {
            if let Some(json_slice) = extract_balanced_json_object(after_eq) {
                if let Ok(val) = serde_json::from_str::<Value>(json_slice) {
                    if val.is_object() {
                        return Some(val);
                    }
                }
            }
        }
    }
    None
}

fn take_single_quoted_js_string(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' => return Some(&s[..i]),
            _ => i += 1,
        }
    }
    None
}

fn unescape_js_hex_string(raw: &str) -> String {
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() {
            match b[i + 1] {
                b'x' if i + 3 < b.len() => {
                    if let Ok(byte) = u8::from_str_radix(&raw[i + 2..i + 4], 16) {
                        out.push(byte);
                        i += 4;
                        continue;
                    }
                }
                b'u' if i + 5 < b.len() => {
                    if let Ok(cp) = u32::from_str_radix(&raw[i + 2..i + 6], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            i += 6;
                            continue;
                        }
                    }
                }
                b'\'' => {
                    out.push(b'\'');
                    i += 2;
                    continue;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                    continue;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                    continue;
                }
                b'/' => {
                    out.push(b'/');
                    i += 2;
                    continue;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                    continue;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                    continue;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_balanced_json_object(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.first().copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &ch) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&s[..=idx]);
                }
            }
            _ => {}
        }
    }
    None
}

fn yt_text(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    if let Some(s) = v.as_str() {
        return s.trim().to_owned();
    }
    if let Some(simple) = v.get("simpleText").and_then(Value::as_str) {
        return simple.trim().to_owned();
    }
    if let Some(content) = v.get("content").and_then(Value::as_str) {
        return content.trim().to_owned();
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let mut out = String::new();
        for run in runs {
            if let Some(t) = run.get("text").and_then(Value::as_str) {
                out.push_str(t);
            }
        }
        return out.trim().to_owned();
    }
    String::new()
}

fn collect_yt_video_cards(
    val: &Value,
    seen: &mut AHashSet<String>,
    out: &mut Vec<YtVideoCard>,
    depth: usize,
) {
    if depth > 28 || out.len() >= 24 {
        return;
    }
    match val {
        Value::Object(map) => {
            for key in [
                "videoWithContextRenderer",
                "videoRenderer",
                "compactVideoRenderer",
                "gridVideoRenderer",
                "playlistVideoRenderer",
                "reelItemRenderer",
            ] {
                if let Some(node) = map.get(key) {
                    if let Some(card) = parse_yt_video_renderer(node) {
                        if seen.insert(card.video_id.clone()) {
                            out.push(card);
                            if out.len() >= 24 {
                                return;
                            }
                        }
                    }
                }
            }
            if let Some(lockup) = map.get("lockupViewModel") {
                if let Some(card) = parse_yt_lockup_view_model(lockup) {
                    if seen.insert(card.video_id.clone()) {
                        out.push(card);
                        if out.len() >= 24 {
                            return;
                        }
                    }
                }
            }
            for v in map.values() {
                collect_yt_video_cards(v, seen, out, depth + 1);
                if out.len() >= 24 {
                    return;
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter().take(60) {
                collect_yt_video_cards(item, seen, out, depth + 1);
                if out.len() >= 24 {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn parse_yt_video_renderer(node: &Value) -> Option<YtVideoCard> {
    let video_id = node.get("videoId").and_then(Value::as_str)?.trim();
    if video_id.len() < 8 {
        return None;
    }
    let title = [
        yt_text(node.get("headline")),
        yt_text(node.get("title")),
    ]
    .into_iter()
    .find(|s| !s.is_empty())?;

    let channel = [
        yt_text(node.get("shortBylineText")),
        yt_text(node.get("ownerText")),
        yt_text(node.get("longBylineText")),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();

    let views = [
        yt_text(node.get("shortViewCountText")),
        yt_text(node.get("viewCountText")),
    ]
    .into_iter()
    .find(|s| !s.is_empty())
    .unwrap_or_default();

    let published = yt_text(node.get("publishedTimeText"));
    let duration = yt_text(node.get("lengthText"));
    // Always use reliable JPEG thumbnail URLs (`mqdefault.jpg` = 320x180) so pure-Rust `image`
    // decodes crisp thumbnails without animated-WebP overhead.
    let thumbnail_url = format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg");

    Some(YtVideoCard {
        video_id: video_id.to_owned(),
        title,
        channel,
        views,
        published,
        duration,
        thumbnail_url,
    })
}

fn parse_yt_lockup_view_model(node: &Value) -> Option<YtVideoCard> {
    let video_id = node.get("contentId").and_then(Value::as_str)?.trim();
    if video_id.len() < 8 {
        return None;
    }
    let title = yt_text(node.pointer("/metadata/lockupMetadataViewModel/title"));
    if title.is_empty() {
        return None;
    }
    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(rows) = node
        .pointer("/metadata/lockupMetadataViewModel/metadata/contentMetadataViewModel/metadataRows")
        .and_then(Value::as_array)
    {
        for row in rows {
            if let Some(parts) = row.get("metadataParts").and_then(Value::as_array) {
                for p in parts {
                    let t = yt_text(p.get("text"));
                    if !t.is_empty() {
                        meta_parts.push(t);
                    }
                }
            }
        }
    }
    let channel = meta_parts.first().cloned().unwrap_or_default();
    let views = meta_parts.get(1).cloned().unwrap_or_default();
    let published = meta_parts.get(2).cloned().unwrap_or_default();
    let thumbnail_url = format!("https://i.ytimg.com/vi/{video_id}/mqdefault.jpg");
    Some(YtVideoCard {
        video_id: video_id.to_owned(),
        title,
        channel,
        views,
        published,
        duration: String::new(),
        thumbnail_url,
    })
}

fn build_yt_watch_details(
    video_id: &str,
    player_response: Option<&Value>,
    initial_data: Option<&Value>,
    html: &str,
) -> YtWatchDetails {
    let mut details = YtWatchDetails {
        video_id: video_id.to_owned(),
        ..YtWatchDetails::default()
    };

    if let Some(p) = player_response {
        details.playability_status = p
            .pointer("/playabilityStatus/status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        details.playability_reason = p
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        if let Some(vd) = p.get("videoDetails") {
            details.title = vd
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            details.author = vd
                .get("author")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if let Some(vc) = vd.get("viewCount").and_then(Value::as_str) {
                details.views = format_view_count(vc);
            }
            if let Some(secs) = vd
                .get("lengthSeconds")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<u64>().ok())
            {
                details.duration = format_duration_secs(secs);
            }
            details.description = vd
                .get("shortDescription")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
        }

        // Extract best directly playable stream URL for native Android MediaPlayer (`0 WebView`).
        if let Some(sd) = p.get("streamingData") {
            if let Some(fmts) = sd.get("formats").and_then(Value::as_array) {
                let mut best_mp4: Option<(i32, String, String)> = None;
                for f in fmts {
                    let Some(u) = f.get("url").and_then(Value::as_str) else {
                        continue;
                    };
                    let mime = f.get("mimeType").and_then(Value::as_str).unwrap_or("");
                    let quality = f
                        .get("qualityLabel")
                        .and_then(Value::as_str)
                        .unwrap_or("MP4")
                        .to_owned();
                    let height = f.get("height").and_then(Value::as_i64).unwrap_or(0) as i32;
                    let score = if mime.starts_with("video/mp4") {
                        10_000 + height
                    } else {
                        height
                    };
                    if best_mp4.as_ref().is_none_or(|(s, _, _)| score > *s) {
                        best_mp4 = Some((score, u.to_owned(), quality));
                    }
                }
                if let Some((_, u, q)) = best_mp4 {
                    details.stream_url = Some(u);
                    details.stream_quality = q;
                }
            }
            if details.stream_url.is_none() {
                if let Some(hls) = sd.get("hlsManifestUrl").and_then(Value::as_str) {
                    if !hls.is_empty() {
                        details.stream_url = Some(hls.to_owned());
                        details.stream_quality = "HLS".to_owned();
                    }
                }
            }
        }
    }

    // Fallback metadata from `ytInitialData` (2025–2026 ViewModels + legacy renderers).
    if let Some(d) = initial_data {
        if details.title.is_empty() {
            if let Some(vm) = find_first_object_by_key(d, "videoMetadataViewModel", 0) {
                details.title = yt_text(vm.get("title"));
            }
        }
        if details.title.is_empty() {
            if let Some(th) = find_first_object_by_key(d, "videoTitleHeaderViewModel", 0) {
                details.title = yt_text(th.get("videoTitle"));
            }
        }
        if details.title.is_empty() {
            if let Some(ov) = find_first_object_by_key(d, "playerOverlayVideoDetailsRenderer", 0) {
                details.title = yt_text(ov.get("title"));
            }
        }
        if let Some(hdr) = find_first_object_by_key(d, "videoDescriptionHeaderRenderer", 0) {
            if details.title.is_empty() {
                details.title = yt_text(hdr.get("title"));
            }
            if details.author.is_empty() {
                details.author = yt_text(hdr.get("channel"));
            }
            if details.views.is_empty() {
                details.views = yt_text(hdr.get("views"));
            }
            if details.published.is_empty() {
                details.published = yt_text(hdr.get("publishDate"));
            }
        }
        if details.title.is_empty() {
            if let Some(info) = find_first_object_by_key(d, "slimVideoInformationRenderer", 0) {
                details.title = yt_text(info.get("title"));
            }
        }
        if details.description.is_empty() {
            if let Some(desc) =
                find_first_object_by_key(d, "expandableVideoDescriptionBodyRenderer", 0)
            {
                details.description = yt_text(desc.get("attributedDescriptionBodyText"));
            }
        }
    }

    if details.title.is_empty() {
        details.title = extract_meta_content(html, "og:title")
            .or_else(|| extract_title_tag(html))
            .filter(|t| !t.eq_ignore_ascii_case("YouTube"))
            .unwrap_or_else(|| format!("YouTube Video ({video_id})"));
    }
    if details.description.is_empty() {
        if let Some(og_desc) = extract_meta_content(html, "og:description") {
            details.description = og_desc;
        }
    }
    details
}

fn find_first_object_by_key<'a>(val: &'a Value, target: &str, depth: usize) -> Option<&'a Value> {
    if depth > 24 {
        return None;
    }
    match val {
        Value::Object(map) => {
            if let Some(found) = map.get(target) {
                return Some(found);
            }
            for v in map.values() {
                if let Some(found) = find_first_object_by_key(v, target, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for item in arr.iter().take(40) {
                if let Some(found) = find_first_object_by_key(item, target, depth + 1) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

fn format_duration_secs(total_secs: u64) -> String {
    let hrs = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hrs > 0 {
        format!("{hrs}:{mins:02}:{secs:02}")
    } else {
        format!("{mins}:{secs:02}")
    }
}

fn format_view_count(raw: &str) -> String {
    let Ok(n) = raw.trim().parse::<u64>() else {
        return raw.to_owned();
    };
    if n >= 1_000_000 {
        format!("{:.1}M izlenme", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}B izlenme", n as f64 / 1_000.0)
    } else {
        format!("{n} izlenme")
    }
}

const YOUTUBE_LITE_CSS: &str = r#"
* { box-sizing: border-box; }
html { background-color: #0f0f0f; }
body { margin: 0; padding: 0 0 24px 0; min-height: 100vh; background-color: #0f0f0f; color: #f1f1f1; font-size: 15px; line-height: 1.4; }
a { color: #f1f1f1; text-decoration: none; }
.yt-topbar { display: flex; flex-direction: row; align-items: center; justify-content: space-between; padding: 10px 12px; background-color: #181818; border-bottom: 1px solid #2a2a2a; }
.yt-brand { display: flex; flex-direction: row; align-items: center; gap: 8px; }
.yt-logo-badge { display: inline-block; background-color: #ff0000; color: #ffffff; font-weight: 700; font-size: 13px; padding: 4px 8px; border-radius: 6px; }
.yt-brand-text { font-size: 17px; font-weight: 700; color: #ffffff; }
.yt-lite-pill { display: inline-block; background-color: #263850; color: #8ab4f8; font-size: 11px; font-weight: 700; padding: 3px 8px; border-radius: 12px; }
.yt-search-wrap { padding: 10px 12px; background-color: #141414; border-bottom: 1px solid #242424; }
.yt-search-form { display: flex; flex-direction: row; align-items: center; gap: 8px; margin: 0; }
.yt-search-input { flex-grow: 1; width: 100%; background-color: #222222; color: #f1f1f1; border: 1px solid #383838; border-radius: 20px; padding: 9px 14px; font-size: 14px; }
.yt-chips { display: flex; flex-direction: row; flex-wrap: wrap; gap: 6px; padding: 8px 12px 10px 12px; background-color: #0f0f0f; border-bottom: 1px solid #222222; }
.yt-chip { display: inline-block; background-color: #272727; color: #f1f1f1; font-size: 12px; font-weight: 600; padding: 6px 11px; border-radius: 16px; }
.yt-section-title { font-size: 15px; font-weight: 700; color: #ffffff; padding: 12px 12px 6px 12px; margin: 0; }
.yt-feed { display: flex; flex-direction: column; gap: 14px; padding: 8px 12px 24px 12px; }
.yt-card { display: block; background-color: #181818; border-radius: 12px; overflow: hidden; border: 1px solid #262626; }
.yt-thumb { display: block; width: 100%; aspect-ratio: 16 / 9; background-color: #202020; }
.yt-card-body { padding: 10px 12px 12px 12px; }
.yt-card-title { font-size: 15px; font-weight: 700; color: #ffffff; margin: 0 0 5px 0; line-height: 1.35; }
.yt-card-meta { font-size: 12px; color: #aaaaaa; margin: 0; }
.yt-player-wrap { padding: 10px 12px 4px 12px; }
.yt-player-wrap video { display: block; width: 100%; aspect-ratio: 16 / 9; border-radius: 12px; background-color: #000000; }
.yt-watch-title { font-size: 18px; font-weight: 700; color: #ffffff; padding: 8px 12px 4px 12px; margin: 0; line-height: 1.3; }
.yt-watch-meta { font-size: 13px; color: #aaaaaa; padding: 0 12px 10px 12px; margin: 0; }
.yt-status-box { margin: 0 12px 10px 12px; padding: 10px 12px; border-radius: 10px; background-color: #1d2633; border: 1px solid #2f435e; font-size: 13px; color: #d2e3fc; }
.yt-desc-box { margin: 0 12px 12px 12px; padding: 10px 12px; border-radius: 10px; background-color: #1a1a1a; border: 1px solid #2a2a2a; font-size: 13px; color: #d0d0d0; line-height: 1.45; }
.yt-empty-box { margin: 14px 12px 0 12px; padding: 16px; border-radius: 12px; background-color: #181818; border: 1px solid #2b2b2b; }
.yt-empty-title { font-size: 16px; font-weight: 700; color: #ffffff; margin: 0 0 6px 0; }
.yt-empty-sub { font-size: 13px; color: #b0b0b0; margin: 0; }
"#;

fn render_youtube_header_and_search(search_query: &str) -> String {
    let q_esc = escape_html(search_query);
    let chips = [
        ("Teknoloji", "teknoloji+haberleri"),
        ("Rust", "rust+programming"),
        ("Müzik", "t%C3%BCrk%C3%A7e+m%C3%BCzik"),
        ("Oyun", "oyun+inceleme"),
        ("Haberler", "t%C3%BCrkiye+haberler"),
        ("Bilim", "bilim+belgesel"),
        ("Spor", "spor+ozetleri"),
    ];
    let mut chips_html = String::new();
    for (label, q) in chips {
        chips_html.push_str(&format!(
            r#"<a class="yt-chip" href="https://m.youtube.com/results?search_query={q}">{label}</a>"#
        ));
    }

    format!(
        r#"<header class="yt-topbar">
  <a class="yt-brand" href="https://m.youtube.com/">
    <span class="yt-logo-badge">▶</span>
    <span class="yt-brand-text">YouTube</span>
  </a>
  <span class="yt-lite-pill">⚡ Lite Rust · 0 WebView</span>
</header>
<div class="yt-search-wrap">
  <form class="yt-search-form" action="https://m.youtube.com/results" method="GET">
    <input class="yt-search-input" type="search" name="search_query" value="{q_esc}" placeholder="YouTube'da ara...">
  </form>
</div>
<nav class="yt-chips">{chips_html}</nav>"#
    )
}

fn render_youtube_cards_html(cards: &[YtVideoCard]) -> String {
    let mut out = String::with_capacity(cards.len() * 320);
    for c in cards {
        let title = escape_html(&c.title);
        let thumb = escape_html(&c.thumbnail_url);
        let mut meta_parts: Vec<&str> = Vec::new();
        if !c.channel.is_empty() {
            meta_parts.push(&c.channel);
        }
        if !c.views.is_empty() {
            meta_parts.push(&c.views);
        }
        if !c.published.is_empty() {
            meta_parts.push(&c.published);
        }
        if !c.duration.is_empty() {
            meta_parts.push(&c.duration);
        }
        let meta = escape_html(&meta_parts.join(" · "));
        out.push_str(&format!(
            r#"<a class="yt-card" href="https://m.youtube.com/watch?v={vid}">
  <img class="yt-thumb" src="{thumb}" width="320" height="180" alt="{title}">
  <div class="yt-card-body">
    <p class="yt-card-title">{title}</p>
    <p class="yt-card-meta">{meta}</p>
  </div>
</a>"#,
            vid = escape_html(&c.video_id)
        ));
    }
    out
}

fn render_youtube_feed_html(heading: &str, search_query: &str, cards: &[YtVideoCard]) -> String {
    let header = render_youtube_header_and_search(search_query);
    let title_esc = escape_html(heading);
    let body_section = if cards.is_empty() {
        r#"<div class="yt-empty-box">
  <p class="yt-empty-title">YouTube Lite Rust Hazır</p>
  <p class="yt-empty-sub">Oturum açık olmadığından ana akış boş döndü. Yukarıdaki arama kutusuna dokunarak veya konu etiketlerinden birini seçerek gerçek YouTube videolarını 0 WebView ile açabilirsiniz.</p>
</div>"#
            .to_owned()
    } else {
        let cards_html = render_youtube_cards_html(cards);
        format!(
            r#"<p class="yt-section-title">{title_esc} ({count} video)</p>
<main class="yt-feed">{cards_html}</main>"#,
            count = cards.len()
        )
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="tr">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_esc} - YouTube</title>
<style>{YOUTUBE_LITE_CSS}</style>
</head>
<body>
{header}
{body_section}
</body>
</html>"#
    )
}

fn render_youtube_watch_html(
    details: &YtWatchDetails,
    related: &[YtVideoCard],
    search_query: &str,
) -> String {
    let header = render_youtube_header_and_search(search_query);
    let title_esc = escape_html(&details.title);
    // `mqdefault.jpg` is guaranteed true 16:9 (320x180) without 4:3 black letterbox bars.
    let poster = format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", details.video_id);
    let poster_esc = escape_html(&poster);
    let dur_esc = escape_html(&details.duration);

    let video_tag = if let Some(ref stream) = details.stream_url {
        format!(
            r#"<video src="{src}" poster="{poster_esc}" title="{title_esc}" data-duration="{dur_esc}" width="366" height="206" controls></video>"#,
            src = escape_html(stream)
        )
    } else {
        format!(
            r#"<video poster="{poster_esc}" title="{title_esc}" data-duration="{dur_esc}" width="366" height="206" controls></video>"#
        )
    };

    let mut meta_parts: Vec<&str> = Vec::new();
    if !details.author.is_empty() {
        meta_parts.push(&details.author);
    }
    if !details.views.is_empty() {
        meta_parts.push(&details.views);
    }
    if !details.published.is_empty() {
        meta_parts.push(&details.published);
    }
    let meta_esc = escape_html(&meta_parts.join(" · "));

    let status_html = if details.stream_url.is_some() {
        let q = if details.stream_quality.is_empty() {
            "MP4".to_owned()
        } else {
            details.stream_quality.clone()
        };
        format!(
            r#"<div class="yt-status-box">⚡ Doğrudan donanım oynatıcı akışı hazır ({q} · 0 WebView). Oynatmak için yukarıdaki videoya dokunun.</div>"#,
            q = escape_html(&q)
        )
    } else {
        let reason = if !details.playability_reason.is_empty() {
            format!(" ({})", escape_html(&details.playability_reason))
        } else if !details.playability_status.is_empty() {
            format!(" ({})", escape_html(&details.playability_status))
        } else {
            String::new()
        };
        format!(
            r#"<div class="yt-status-box">Bu video için doğrudan şifresiz MP4 akışı dönmedi{reason}. Dilerseniz üst çubuktan Web+Shield moduna geçebilirsiniz.</div>"#
        )
    };

    let desc_trimmed: String = details
        .description
        .trim()
        .chars()
        .filter(|&c| (c as u32) < 0x1F000 && c != '\u{FE0F}')
        .take(320)
        .collect();
    let desc_html = if desc_trimmed.is_empty() {
        String::new()
    } else {
        format!(r#"<div class="yt-desc-box">{}</div>"#, escape_html(&desc_trimmed))
    };

    let related_html = if related.is_empty() {
        String::new()
    } else {
        format!(
            r#"<p class="yt-section-title">Sıradaki Videolar ({count})</p>
<section class="yt-feed">{cards}</section>"#,
            count = related.len(),
            cards = render_youtube_cards_html(related)
        )
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="tr">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_esc} - YouTube</title>
<style>{YOUTUBE_LITE_CSS}</style>
</head>
<body>
{header}
<div class="yt-player-wrap">{video_tag}</div>
<h1 class="yt-watch-title">{title_esc}</h1>
<p class="yt-watch-meta">{meta_esc}</p>
{status_html}
{desc_html}
{related_html}
</body>
</html>"#
    )
}

// ============================================================================
// Reddit Shreddit Custom-Element Hydrator
// ============================================================================

struct RedditPost {
    title: String,
    subreddit: String,
    author: String,
    score: String,
    comments: String,
    permalink: String,
    image_url: Option<String>,
}

fn hydrate_reddit(url: &Url, html: &str) -> Option<HydratedDocument> {
    let mut posts = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find("<shreddit-post") {
        let after = &rest[idx..];
        let Some(tag_end) = after.find('>') else {
            break;
        };
        let open_tag = &after[..tag_end];
        rest = &after[tag_end + 1..];

        let title = extract_html_attr(open_tag, "post-title").unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let subreddit = extract_html_attr(open_tag, "subreddit-prefixed-name").unwrap_or_default();
        let author = extract_html_attr(open_tag, "author").unwrap_or_default();
        let score = extract_html_attr(open_tag, "score").unwrap_or_default();
        let comments = extract_html_attr(open_tag, "comment-count").unwrap_or_default();
        let raw_permalink = extract_html_attr(open_tag, "permalink").unwrap_or_default();
        let permalink = if raw_permalink.starts_with("http") {
            raw_permalink
        } else if !raw_permalink.is_empty() {
            format!("https://www.reddit.com{raw_permalink}")
        } else {
            url.as_str().to_owned()
        };
        let content_href = extract_html_attr(open_tag, "content-href").unwrap_or_default();
        let image_url = if content_href.contains("i.redd.it/")
            || content_href.contains("preview.redd.it/")
            || content_href.ends_with(".jpg")
            || content_href.ends_with(".jpeg")
            || content_href.ends_with(".png")
        {
            Some(content_href)
        } else {
            None
        };

        posts.push(RedditPost {
            title,
            subreddit,
            author,
            score,
            comments,
            permalink,
            image_url,
        });
        if posts.len() >= 24 {
            break;
        }
    }

    if posts.is_empty() {
        return None;
    }

    let mut cards_html = String::new();
    for p in &posts {
        let img_html = match &p.image_url {
            Some(u) => format!(
                r#"<img class="rd-img" src="{}" width="320" height="200" alt="{}">"#,
                escape_html(u),
                escape_html(&p.title)
            ),
            None => String::new(),
        };
        cards_html.push_str(&format!(
            r#"<a class="rd-card" href="{link}">
  <p class="rd-sub">{sub} · u/{author}</p>
  <p class="rd-title">{title}</p>
  {img_html}
  <p class="rd-stats">▲ {score} · 💬 {comments} yorum</p>
</a>"#,
            link = escape_html(&p.permalink),
            sub = escape_html(&p.subreddit),
            author = escape_html(&p.author),
            title = escape_html(&p.title),
            score = escape_html(&p.score),
            comments = escape_html(&p.comments),
        ));
    }

    let page_title = extract_title_tag(html).unwrap_or_else(|| "Reddit Lite".to_owned());
    let hydrated = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
* {{ box-sizing: border-box; }}
body {{ margin: 0; padding: 0; background-color: #0e1113; color: #f2f4f5; font-size: 15px; line-height: 1.4; }}
a {{ color: #f2f4f5; text-decoration: none; }}
.rd-top {{ display: flex; flex-direction: row; align-items: center; justify-content: space-between; padding: 10px 12px; background-color: #181c1f; border-bottom: 1px solid #2b3035; }}
.rd-logo {{ font-size: 17px; font-weight: 700; color: #ff4500; }}
.rd-pill {{ background-color: #263850; color: #8ab4f8; font-size: 11px; font-weight: 700; padding: 3px 8px; border-radius: 12px; }}
.rd-search {{ padding: 10px 12px; background-color: #14171a; border-bottom: 1px solid #24282c; }}
.rd-search input {{ width: 100%; background-color: #22262a; color: #f2f4f5; border: 1px solid #353b40; border-radius: 20px; padding: 9px 14px; font-size: 14px; }}
.rd-feed {{ display: flex; flex-direction: column; gap: 10px; padding: 10px 12px 24px 12px; }}
.rd-card {{ display: block; background-color: #181c1f; border: 1px solid #2a2f34; border-radius: 12px; padding: 12px; }}
.rd-sub {{ font-size: 12px; font-weight: 600; color: #ff6b35; margin: 0 0 4px 0; }}
.rd-title {{ font-size: 16px; font-weight: 700; color: #ffffff; margin: 0 0 8px 0; line-height: 1.35; }}
.rd-img {{ display: block; width: 100%; border-radius: 8px; margin-bottom: 8px; }}
.rd-stats {{ font-size: 12px; color: #9aa0a6; margin: 0; }}
</style>
</head>
<body>
<header class="rd-top">
  <a class="rd-logo" href="https://www.reddit.com/">reddit</a>
  <span class="rd-pill">⚡ Lite Rust · 0 WebView</span>
</header>
<div class="rd-search">
  <form action="https://www.reddit.com/search/" method="GET">
    <input type="search" name="q" placeholder="Reddit'te ara...">
  </form>
</div>
<main class="rd-feed">{cards_html}</main>
</body>
</html>"#,
        title = escape_html(&page_title)
    );

    Some(HydratedDocument {
        html: hydrated,
        skip_external_scripts: true,
        skip_external_stylesheets: true,
        hydrator: "reddit",
    })
}

// ============================================================================
// Generic Empty Client-Only SPA Shell Fallback (Next.js / OpenGraph)
// ============================================================================

fn is_empty_spa_shell(html: &str) -> bool {
    let has_shell = html.contains("id=\"__next\"></div>")
        || html.contains("id=\"root\"></div>")
        || html.contains("id=\"app\"></div>")
        || html.contains("id=\"react-root\"></div>");
    if !has_shell {
        return false;
    }
    let has_meta = html.contains("property=\"og:title\"") || html.contains("id=\"__NEXT_DATA__\"");
    if !has_meta {
        return false;
    }
    // Check that body doesn't already have substantial SSR text (> 200 visible chars).
    let Some(body_idx) = html.find("<body") else {
        return false;
    };
    let body = &html[body_idx..];
    let mut visible_chars = 0usize;
    let mut in_tag = false;
    let mut skip_until_close = false;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && visible_chars < 220 {
        if !in_tag && bytes[i] == b'<' {
            let tail = &body[i..];
            if tail.starts_with("<script") || tail.starts_with("<style") || tail.starts_with("<noscript") {
                skip_until_close = true;
            } else if tail.starts_with("</script") || tail.starts_with("</style") || tail.starts_with("</noscript") {
                skip_until_close = false;
            }
            in_tag = true;
        } else if in_tag && bytes[i] == b'>' {
            in_tag = false;
        } else if !in_tag && !skip_until_close && !bytes[i].is_ascii_whitespace() {
            visible_chars += 1;
        }
        i += 1;
    }
    visible_chars < 180
}

fn hydrate_generic_spa_shell(url: &Url, html: &str) -> Option<HydratedDocument> {
    let title = extract_meta_content(html, "og:title")
        .or_else(|| extract_title_tag(html))
        .unwrap_or_else(|| url.host_str().unwrap_or("Web").to_owned());
    let desc = extract_meta_content(html, "og:description")
        .or_else(|| extract_meta_content(html, "description"))
        .unwrap_or_default();
    let image = extract_meta_content(html, "og:image");
    if desc.is_empty() && image.is_none() {
        return None;
    }

    let img_html = match image {
        Some(u) => format!(
            r#"<img src="{}" width="340" height="190" style="width:100%;border-radius:10px;margin-bottom:12px;" alt="{}">"#,
            escape_html(&u),
            escape_html(&title)
        ),
        None => String::new(),
    };
    let host_esc = escape_html(url.host_str().unwrap_or(""));
    let title_esc = escape_html(&title);
    let desc_esc = escape_html(&desc);
    let hydrated = format!(
        r#"<!DOCTYPE html>
<html>
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title_esc}</title>
<style>
body {{ margin: 0; padding: 16px; background-color: #f8f9fa; color: #202124; font-size: 16px; line-height: 1.5; }}
.spa-card {{ background-color: #ffffff; border: 1px solid #dadce0; border-radius: 14px; padding: 16px; }}
.spa-host {{ font-size: 12px; font-weight: 700; color: #1a73e8; margin: 0 0 8px 0; }}
.spa-title {{ font-size: 20px; font-weight: 700; margin: 0 0 10px 0; }}
.spa-desc {{ font-size: 15px; color: #3c4043; margin: 0 0 12px 0; }}
.spa-note {{ font-size: 12px; color: #5f6368; margin: 0; }}
</style>
</head>
<body>
<article class="spa-card">
  <p class="spa-host">{host_esc} · ⚡ Lite Rust Önizleme</p>
  {img_html}
  <h1 class="spa-title">{title_esc}</h1>
  <p class="spa-desc">{desc_esc}</p>
  <p class="spa-note">Bu sayfa istemci taraflı JS uygulamasıdır. Tam etkileşimli uygulama için üst çubuktan Web+Shield moduna geçebilirsiniz.</p>
</article>
</body>
</html>"#
    );

    Some(HydratedDocument {
        html: hydrated,
        skip_external_scripts: true,
        skip_external_stylesheets: true,
        hydrator: "spa-meta",
    })
}

fn extract_html_attr(tag: &str, attr_name: &str) -> Option<String> {
    let needle = format!("{attr_name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')?;
    Some(decode_basic_html_entities(&tag[start..start + end]))
}

fn extract_meta_content(html: &str, prop_or_name: &str) -> Option<String> {
    for pat in [
        format!("property=\"{prop_or_name}\""),
        format!("name=\"{prop_or_name}\""),
    ] {
        if let Some(pos) = html.find(&pat) {
            let tag_start = html[..pos].rfind('<')?;
            let tag_end = pos + html[pos..].find('>')?;
            let tag = &html[tag_start..=tag_end];
            if let Some(c) = extract_html_attr(tag, "content") {
                if !c.trim().is_empty() {
                    return Some(c);
                }
            }
        }
    }
    None
}

fn extract_title_tag(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = start + lower[start..].find('>')? + 1;
    let close = open_end + lower[open_end..].find("</title>")?;
    let raw = html[open_end..close].trim();
    if raw.is_empty() {
        None
    } else {
        Some(decode_basic_html_entities(raw))
    }
}

fn decode_basic_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}
