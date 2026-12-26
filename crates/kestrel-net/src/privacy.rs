//! Privacy-preserving URL tracking-parameter stripper.
//!
//! Removes known cross-site ad click IDs, UTM campaign tags, email/CRM beacons, and
//! platform share-tracking parameters (such as `si` on YouTube/Spotify links) while
//! leaving functional parameters (`v`, `q`, `t`, `list`, `page`, OAuth tokens, signed URLs)
//! and fragments completely intact.

use crate::util::{extract_url_slice, host_matches_suffix};

/// Global tracking query parameter names (lowercase, sorted for fast binary search).
const GLOBAL_TRACKING_PARAMS: &[&str] = &[
    "__hsfp",
    "__hssc",
    "__hstc",
    "_ga",
    "_gac",
    "_gl",
    "_hsenc",
    "_hsmi",
    "_openstat",
    "dclid",
    "epik",
    "fb_action_ids",
    "fb_action_types",
    "fb_ref",
    "fb_source",
    "fbclid",
    "ga_campaign",
    "ga_content",
    "ga_medium",
    "ga_place",
    "ga_source",
    "ga_term",
    "gbraid",
    "gclid",
    "gclsrc",
    "guccounter",
    "guce_referrer",
    "guce_referrer_sig",
    "hsctatracking",
    "igsh",
    "igshid",
    "li_fat_id",
    "mc_cid",
    "mc_eid",
    "mkt_tok",
    "msclkid",
    "mtm_campaign",
    "mtm_content",
    "mtm_kwd",
    "mtm_medium",
    "mtm_source",
    "oly_anon_id",
    "oly_enc_id",
    "pk_campaign",
    "pk_content",
    "pk_kwd",
    "pk_medium",
    "pk_source",
    "rb_clickid",
    "rdt_cid",
    "ref_src",
    "ref_url",
    "s_cid",
    "sc_cid",
    "sccid",
    "spm",
    "ttclid",
    "twclid",
    "vero_conv",
    "vero_id",
    "wbraid",
    "wickedid",
    "yclid",
    "ymclid",
    "ysclid",
];

/// Returns `true` if `param_name` is a known tracking query parameter (globally or for `host`).
#[inline]
pub fn is_tracking_param(param_name: &str, host: Option<&str>) -> bool {
    let trimmed = param_name.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }

    let mut stack_buf = [0u8; 64];
    let lower: &str = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        for (dst, src) in stack_buf.iter_mut().zip(trimmed.bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        match std::str::from_utf8(&stack_buf[..trimmed.len()]) {
            Ok(s) => s,
            Err(_) => return false,
        }
    } else {
        trimmed
    };

    if lower.starts_with("utm_") && lower.len() > 4 {
        return true;
    }

    if GLOBAL_TRACKING_PARAMS.binary_search(&lower).is_ok() {
        return true;
    }

    if let Some(h) = host {
        if lower == "si"
            && (host_matches_suffix(h, "youtube.com")
                || host_matches_suffix(h, "youtu.be")
                || host_matches_suffix(h, "spotify.com"))
        {
            return true;
        }
        if lower == "share_id"
            && (host_matches_suffix(h, "reddit.com") || host_matches_suffix(h, "redd.it"))
        {
            return true;
        }
    }

    false
}

/// Strips known tracking query parameters from an HTTP/HTTPS URL, returning `(cleaned_url, stripped_count)`.
///
/// Guarantees:
/// - Functional query parameters (`v=`, `q=`, `t=`, `list=`, `page=`, etc.) and `#fragments`
///   are always preserved verbatim with their original percent-encoding.
/// - Non-HTTP(S) URLs (`data:`, `about:`, `javascript:`, `kestrel://`) and URLs without tracking
///   parameters are returned unchanged with `stripped_count == 0`.
/// - When all query parameters are stripped, the dangling `?` separator is removed cleanly.
pub fn strip_tracking_params(url: &str) -> (String, usize) {
    // Only operate on HTTP/HTTPS/protocol-relative web URLs that actually have a query string.
    let is_web = url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("HTTPS://")
        || url.starts_with("HTTP://")
        || url.starts_with("//")
        || url
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || url
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"));

    if !is_web {
        return (url.to_string(), 0);
    }

    // Separate `#fragment` first so `?` inside a fragment is never treated as a query string.
    let (before_frag, fragment) = match url.find('#') {
        Some(idx) => (&url[..idx], Some(&url[idx..])),
        None => (url, None),
    };

    let Some(q_idx) = before_frag.find('?') else {
        return (url.to_string(), 0);
    };

    let base = &before_frag[..q_idx];
    let query = &before_frag[q_idx + 1..];
    if query.is_empty() {
        return (url.to_string(), 0);
    }

    let host = extract_url_slice(base).map(|s| s.host);

    let mut kept: Vec<&str> = Vec::new();
    let mut stripped_count = 0usize;

    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let raw_key = match pair.find('=') {
            Some(eq) => &pair[..eq],
            None => pair,
        };
        if is_tracking_param(raw_key, host) {
            stripped_count += 1;
        } else {
            kept.push(pair);
        }
    }

    // Zero-mutation fast path: preserve original URL bit-for-bit when nothing was stripped.
    if stripped_count == 0 {
        return (url.to_string(), 0);
    }

    let mut cleaned = String::with_capacity(url.len());
    cleaned.push_str(base);
    if !kept.is_empty() {
        cleaned.push('?');
        for (idx, pair) in kept.iter().enumerate() {
            if idx > 0 {
                cleaned.push('&');
            }
            cleaned.push_str(pair);
        }
    }
    if let Some(frag) = fragment {
        cleaned.push_str(frag);
    }

    (cleaned, stripped_count)
}
