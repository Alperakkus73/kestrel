//! Built-in Kestrel Start Page, Kestrel SERP (Search Engine Results Page), and Error Page
//! HTML+CSS generators rendered natively inside `kestrel-engine`.
//!
//! Mobile-first, responsive, dark/light theme aware (`@media (prefers-color-scheme: dark)`),
//! utilizing CSS custom properties (`var(--...)`), Flexbox, and CSS Grid with zero external
//! UI frameworks.

use kestrel_types::SearchResponse;

/// Escapes untrusted text for safe insertion into HTML text nodes and double-quoted attributes.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Sanitizes a SERP snippet for safe HTML embedding inside `<p class="result-snippet">`.
///
/// - Strips exact `<b>` and `</b>` highlight tags (case-insensitive) emitted by
///   `kestrel-search-core`'s `SnippetGenerator` so no raw `<b>` tags render visually
///   and paragraph text wraps contiguously in Taffy.
/// - Preserves already-escaped standard HTML entities (`&amp;`, `&lt;`, `&gt;`, `&quot;`,
///   `&#39;`, `&#x27;`) without double-escaping them.
/// - Escapes all remaining `<`, `>`, `"`, `'`, and bare `&` in a single pass so XSS
///   payloads (including split-tag or attribute-bearing `<b onclick=...>`) are 100% neutralized.
pub fn sanitize_serp_snippet(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    let mut i = 0usize;
    while i < input.len() {
        let rest = &input[i..];
        if rest.len() >= 3 && rest.as_bytes()[0] == b'<' {
            if rest[..3].eq_ignore_ascii_case("<b>") {
                i += 3;
                continue;
            }
            if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case("</b>") {
                i += 4;
                continue;
            }
        }
        if rest.as_bytes()[0] == b'&' {
            const SAFE_ENTITIES: [&str; 6] = ["&amp;", "&lt;", "&gt;", "&quot;", "&#39;", "&#x27;"];
            if let Some(ent) = SAFE_ENTITIES
                .iter()
                .find(|&&e| rest.len() >= e.len() && rest[..e.len()].eq_ignore_ascii_case(e))
            {
                out.push_str(ent);
                i += ent.len();
                continue;
            }
            out.push_str("&amp;");
            i += 1;
            continue;
        }
        let ch = rest.chars().next().unwrap();
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    out
}

/// Percent-encodes query text for safe `kestrel://search?q=...` links.
fn encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push_str(&format!("%{:02X}", other));
            }
        }
    }
    out
}

const SHARED_THEME_CSS: &str = r#"
:root {
    --bg: #f8fafc;
    --surface: #ffffff;
    --surface-alt: #f1f5f9;
    --border: #e2e8f0;
    --text: #0f172a;
    --text-muted: #475569;
    --accent: #2563eb;
    --accent-soft: #dbeafe;
    --accent-text: #1d4ed8;
    --badge-bg: #ecfdf5;
    --badge-text: #047857;
}
@media (prefers-color-scheme: dark) {
    :root {
        --bg: #0b1120;
        --surface: #111827;
        --surface-alt: #1e293b;
        --border: #1f2937;
        --text: #f8fafc;
        --text-muted: #94a3b8;
        --accent: #60a5fa;
        --accent-soft: #1e3a5f;
        --accent-text: #93c5fd;
        --badge-bg: #064e3b;
        --badge-text: #6ee7b7;
    }
}
html, body {
    margin: 0;
    padding: 0;
    background-color: var(--bg);
    color: var(--text);
    font-size: 15px;
    line-height: 1.5;
}
.page {
    padding: 16px;
    max-width: 720px;
    margin: 0 auto;
}
a {
    color: var(--accent);
    text-decoration: none;
}
"#;

/// Generates the built-in Kestrel Start Page (`kestrel://home` / `kestrel://newtab`).
///
/// Respects `@media (prefers-color-scheme: dark)` automatically when `dark_mode` is false,
/// and forces the dark palette inline if `dark_mode` is explicitly requested.
pub fn render_start_page_html(dark_mode: bool) -> String {
    let forced_dark = if dark_mode {
        r#"
        :root {
            --bg: #0b1120;
            --surface: #111827;
            --surface-alt: #1e293b;
            --border: #1f2937;
            --text: #f8fafc;
            --text-muted: #94a3b8;
            --accent: #60a5fa;
            --accent-soft: #1e3a5f;
            --accent-text: #93c5fd;
            --badge-bg: #064e3b;
            --badge-text: #6ee7b7;
        }
        "#
    } else {
        ""
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Kestrel — Fast Pure-Rust Browser</title>
<style>
{SHARED_THEME_CSS}
{forced_dark}
.hero {{
    background-color: var(--surface);
    border: 1px solid var(--border);
    border-radius: 16px;
    padding: 20px 18px;
    margin-bottom: 16px;
}}
.brand-row {{
    display: flex;
    flex-direction: row;
    align-items: center;
    justify-content: space-between;
    margin-bottom: 8px;
}}
.brand {{
    font-size: 28px;
    font-weight: 700;
    color: var(--text);
    margin: 0;
}}
.pill {{
    display: inline-block;
    background-color: var(--badge-bg);
    color: var(--badge-text);
    font-size: 12px;
    font-weight: 700;
    padding: 4px 10px;
    border-radius: 999px;
}}
.subtitle {{
    color: var(--text-muted);
    font-size: 14px;
    margin: 4px 0 12px 0;
}}
.stat-grid {{
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    gap: 8px;
    margin-top: 12px;
}}
.stat-card {{
    background-color: var(--surface-alt);
    border-radius: 10px;
    padding: 10px 8px;
}}
.stat-val {{
    font-size: 15px;
    font-weight: 700;
    color: var(--accent-text);
    margin: 0;
}}
.stat-lbl {{
    font-size: 11px;
    color: var(--text-muted);
    margin: 2px 0 0 0;
}}
.section-title {{
    font-size: 13px;
    font-weight: 700;
    color: var(--text-muted);
    margin: 14px 0 8px 4px;
}}
.quick-grid {{
    display: grid;
    grid-template-columns: repeat(2, 1fr);
    gap: 10px;
}}
.quick-card {{
    display: block;
    background-color: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 12px 14px;
}}
.quick-title {{
    display: block;
    font-size: 15px;
    font-weight: 700;
    color: var(--text);
    margin: 0 0 2px 0;
}}
.quick-desc {{
    display: block;
    font-size: 12px;
    color: var(--text-muted);
    margin: 0;
}}
@media (max-width: 340px) {{
    .quick-grid {{
        grid-template-columns: 1fr;
    }}
}}
</style>
</head>
<body>
<main class="page">
  <section class="hero">
    <div class="brand-row">
      <h1 class="brand">Kestrel</h1>
      <span class="pill">4x Low-RAM Engine</span>
    </div>
    <p class="subtitle">Pure-Rust mobile browser with flat Arena DOM, Taffy layout, zero-alloc ad shield, and independent global search.</p>
    <div class="stat-grid">
      <div class="stat-card">
        <p class="stat-val">Arena DOM</p>
        <p class="stat-lbl">Zero Rc/RefCell</p>
      </div>
      <div class="stat-card">
        <p class="stat-val">Ad Shield</p>
        <p class="stat-lbl">Pre-Flight Block</p>
      </div>
      <div class="stat-card">
        <p class="stat-val">Own Index</p>
        <p class="stat-lbl">Zero 3P APIs</p>
      </div>
    </div>
  </section>

  <h2 class="section-title">EXPLORE WITH KESTREL</h2>
  <div class="quick-grid">
    <a class="quick-card" href="https://example.com">
      <span class="quick-title">Example Domain</span>
      <span class="quick-desc">Fast lightweight test page</span>
    </a>
    <a class="quick-card" href="https://www.rust-lang.org">
      <span class="quick-title">Rust Language</span>
      <span class="quick-desc">Systems programming</span>
    </a>
    <a class="quick-card" href="https://en.m.wikipedia.org">
      <span class="quick-title">Wikipedia Mobile</span>
      <span class="quick-desc">Free encyclopedia</span>
    </a>
    <a class="quick-card" href="kestrel://search?q=rust+browser+engine">
      <span class="quick-title">Kestrel Search</span>
      <span class="quick-desc">Independent web index</span>
    </a>
  </div>
</main>
</body>
</html>"#
    )
}

/// Generates a clean, mobile-first Search Engine Results Page (SERP) HTML document
/// for a [`SearchResponse`] returned by Kestrel's independent global search engine.
pub fn render_serp_html(response: &SearchResponse) -> String {
    let escaped_query = escape_html(&response.query);

    let corrected_banner = match &response.corrected_query {
        Some(corrected) if !corrected.is_empty() && corrected != &response.query => {
            let enc = encode_query_component(corrected);
            let esc = escape_html(corrected);
            format!(
                r#"<div class="did-you-mean">Showing results for <a href="kestrel://search?q={enc}">{esc}</a></div>"#
            )
        }
        _ => String::new(),
    };

    let mut hits_html = String::new();
    if response.hits.is_empty() {
        hits_html.push_str(&format!(
            r#"<section class="empty-card">
                <h2 class="empty-title">No indexed results for "{escaped_query}"</h2>
                <p class="empty-body">Your Kestrel Search cluster has no matching documents yet. Crawl seed URLs via <code>kestrel-cli crawl</code> or check your Kestrel Search endpoint in settings.</p>
            </section>"#
        ));
    } else {
        for (idx, hit) in response.hits.iter().enumerate() {
            let safe_url = escape_html(&hit.url);
            let safe_title = escape_html(if hit.title.is_empty() {
                &hit.url
            } else {
                &hit.title
            });
            let safe_domain = escape_html(&hit.domain);
            let safe_snippet = sanitize_serp_snippet(&hit.snippet);
            let safe_lang = escape_html(&hit.lang);
            let rank = idx + 1;
            hits_html.push_str(&format!(
                r#"<article class="result-card" data-rank="{rank}">
                    <div class="result-meta">
                        <span class="result-domain">{safe_domain}</span>
                        <span class="result-badges">{safe_lang} · PR {pr:.2}</span>
                    </div>
                    <a class="result-title" href="{safe_url}">{safe_title}</a>
                    <p class="result-snippet">{safe_snippet}</p>
                    <p class="result-url">{safe_url}</p>
                </article>"#,
                pr = hit.pagerank,
            ));
        }
    }

    let suggestions_html = if response.suggestions.is_empty() {
        String::new()
    } else {
        let mut chips = String::new();
        for sug in &response.suggestions {
            let enc = encode_query_component(sug);
            let esc = escape_html(sug);
            chips.push_str(&format!(
                r#"<a class="chip" href="kestrel://search?q={enc}">{esc}</a>"#
            ));
        }
        format!(
            r#"<section class="suggestions">
                <h3 class="section-title">RELATED SEARCHES</h3>
                <div class="chip-row">{chips}</div>
            </section>"#
        )
    };

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{escaped_query} — Kestrel Search</title>
<style>
{SHARED_THEME_CSS}
.serp-header {{
    background-color: var(--surface);
    border-bottom: 1px solid var(--border);
    padding: 14px 16px;
}}
.serp-top {{
    display: flex;
    flex-direction: row;
    align-items: center;
    justify-content: space-between;
}}
.serp-brand {{
    font-size: 16px;
    font-weight: 700;
    color: var(--accent);
}}
.serp-query {{
    font-size: 20px;
    font-weight: 700;
    color: var(--text);
    margin: 4px 0 4px 0;
}}
.serp-meta {{
    font-size: 12px;
    color: var(--text-muted);
    margin: 0;
}}
.did-you-mean {{
    background-color: var(--accent-soft);
    color: var(--accent-text);
    padding: 8px 12px;
    border-radius: 10px;
    font-size: 13px;
    margin-bottom: 12px;
}}
.result-card {{
    background-color: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 14px;
    margin-bottom: 12px;
}}
.result-meta {{
    display: flex;
    flex-direction: row;
    justify-content: space-between;
    align-items: center;
    margin-bottom: 4px;
}}
.result-domain {{
    font-size: 12px;
    font-weight: 700;
    color: var(--badge-text);
}}
.result-badges {{
    font-size: 11px;
    color: var(--text-muted);
}}
.result-title {{
    display: block;
    font-size: 17px;
    font-weight: 700;
    color: var(--accent);
    line-height: 1.3;
    margin: 2px 0 6px 0;
}}
.result-snippet {{
    font-size: 14px;
    color: var(--text);
    margin: 0 0 6px 0;
    line-height: 1.45;
}}
.result-url {{
    font-size: 12px;
    color: var(--text-muted);
    margin: 0;
}}
.section-title {{
    font-size: 12px;
    font-weight: 700;
    color: var(--text-muted);
    margin: 14px 0 8px 2px;
}}
.chip-row {{
    display: flex;
    flex-direction: row;
    flex-wrap: wrap;
    gap: 8px;
}}
.chip {{
    display: inline-block;
    background-color: var(--surface);
    border: 1px solid var(--border);
    color: var(--text);
    padding: 6px 12px;
    border-radius: 999px;
    font-size: 13px;
}}
.empty-card {{
    background-color: var(--surface);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 18px;
}}
.empty-title {{
    font-size: 17px;
    font-weight: 700;
    margin: 0 0 8px 0;
}}
.empty-body {{
    font-size: 14px;
    color: var(--text-muted);
    margin: 0;
}}
</style>
</head>
<body>
<header class="serp-header">
  <div class="serp-top">
    <a class="serp-brand" href="kestrel://home">Kestrel Search</a>
    <span class="serp-meta">{shards} shards · {elapsed:.1} ms</span>
  </div>
  <h1 class="serp-query">{escaped_query}</h1>
  <p class="serp-meta">{total} results · independent index · zero ads</p>
</header>
<main class="page">
  {corrected_banner}
  {hits_html}
  {suggestions_html}
</main>
</body>
</html>"#,
        shards = response.shard_count,
        elapsed = response.elapsed_ms,
        total = response.total_hits,
    )
}

/// Generates a clean mobile error page when navigation or network fetch fails.
pub fn render_error_page_html(url: &str, message: &str) -> String {
    let safe_url = escape_html(url);
    let safe_msg = escape_html(message);
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Unable to load page — Kestrel</title>
<style>
{SHARED_THEME_CSS}
.err-card {{
    background-color: var(--surface);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 20px;
    margin-top: 24px;
}}
.err-title {{
    font-size: 20px;
    font-weight: 700;
    margin: 0 0 8px 0;
}}
.err-url {{
    font-size: 13px;
    color: var(--text-muted);
    margin: 0 0 12px 0;
}}
.err-msg {{
    font-size: 14px;
    background-color: var(--surface-alt);
    padding: 10px 12px;
    border-radius: 8px;
    margin: 0 0 16px 0;
}}
.btn {{
    display: inline-block;
    background-color: var(--accent);
    color: #ffffff;
    font-weight: 700;
    padding: 8px 16px;
    border-radius: 8px;
}}
</style>
</head>
<body>
<main class="page">
  <section class="err-card">
    <h1 class="err-title">Page could not be loaded</h1>
    <p class="err-url">{safe_url}</p>
    <p class="err-msg">{safe_msg}</p>
    <a class="btn" href="kestrel://home">Back to Kestrel Home</a>
  </section>
</main>
</body>
</html>"#
    )
}
