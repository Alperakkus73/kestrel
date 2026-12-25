//! Fast-path Unicode Bidirectional (BiDi) visual reordering and lightweight
//! Arabic contextual shaping for pure-Rust multilingual typography.
//!
//! Uses `unicode-bidi` (UAX #9) when RTL characters (Arabic, Hebrew, Persian,
//! Syriac, Thaana, or explicit BiDi controls) are detected, and skips all
//! allocations on LTR-only strings (ASCII, Turkish, European Latin, Cyrillic).

use unicode_bidi::BidiInfo;

/// Result of visually reordering a single line of logical Unicode text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualLine {
    /// Characters in left-to-right visual display order.
    pub chars: Vec<char>,
    /// True if the paragraph's resolved base direction is right-to-left.
    pub is_rtl: bool,
}

/// Fast check for whether `text` contains any RTL script or explicit BiDi control.
#[inline]
pub fn contains_bidi_or_rtl(text: &str) -> bool {
    if text.is_ascii() {
        return false;
    }
    text.chars().any(is_rtl_or_bidi_char)
}

#[inline]
fn is_rtl_or_bidi_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0590..=0x08FF // Hebrew, Arabic, Syriac, Thaana, NKo, Samaritan, Mandaic, Arabic Ext
            | 0x200E..=0x200F // LRM, RLM
            | 0x202A..=0x202E // BiDi embeddings & overrides
            | 0x2066..=0x2069 // BiDi isolates
            | 0xFB1D..=0xFDFF // Hebrew & Arabic Presentation Forms-A
            | 0xFE70..=0xFEFF // Arabic Presentation Forms-B
    )
}

/// Mirrors paired brackets/delimiters inside RTL visual runs (UAX #9 L4).
#[inline]
fn mirror_rtl_char(ch: char) -> char {
    match ch {
        '(' => ')',
        ')' => '(',
        '[' => ']',
        ']' => '[',
        '{' => '}',
        '}' => '{',
        '<' => '>',
        '>' => '<',
        '«' => '»',
        '»' => '«',
        '‹' => '›',
        '›' => '‹',
        _ => ch,
    }
}

/// Arabic joining classification needed for basic Presentation Forms-B shaping.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArabicJoin {
    None,
    RightOnly, // Joins to preceding letter (right in RTL visual order)
    Dual,      // Joins to both preceding and following letters
    Transparent,
}

/// Returns `(isolated, final, initial, medial)` Arabic Presentation Forms-B
/// codepoints for standard Arabic/Persian letters, or `None` if not mapped.
fn arabic_forms(ch: char) -> Option<(ArabicJoin, char, char, char, char)> {
    use ArabicJoin::{Dual, RightOnly};
    // (join_type, isolated, final, initial, medial)
    let entry = match ch {
        '\u{0621}' => (ArabicJoin::None, '\u{FE80}', '\u{FE80}', '\u{FE80}', '\u{FE80}'), // HAMZA
        '\u{0622}' => (RightOnly, '\u{FE81}', '\u{FE82}', '\u{FE81}', '\u{FE82}'), // ALEF MADDA
        '\u{0623}' => (RightOnly, '\u{FE83}', '\u{FE84}', '\u{FE83}', '\u{FE84}'), // ALEF HAMZA ABOVE
        '\u{0624}' => (RightOnly, '\u{FE85}', '\u{FE86}', '\u{FE85}', '\u{FE86}'), // WAW HAMZA
        '\u{0625}' => (RightOnly, '\u{FE87}', '\u{FE88}', '\u{FE87}', '\u{FE88}'), // ALEF HAMZA BELOW
        '\u{0626}' => (Dual, '\u{FE89}', '\u{FE8A}', '\u{FE8B}', '\u{FE8C}'),      // YEH HAMZA
        '\u{0627}' => (RightOnly, '\u{FE8D}', '\u{FE8E}', '\u{FE8D}', '\u{FE8E}'), // ALEF
        '\u{0628}' => (Dual, '\u{FE8F}', '\u{FE90}', '\u{FE91}', '\u{FE92}'),      // BEH
        '\u{0629}' => (RightOnly, '\u{FE93}', '\u{FE94}', '\u{FE93}', '\u{FE94}'), // TEH MARBUTA
        '\u{062A}' => (Dual, '\u{FE95}', '\u{FE96}', '\u{FE97}', '\u{FE98}'),      // TEH
        '\u{062B}' => (Dual, '\u{FE99}', '\u{FE9A}', '\u{FE9B}', '\u{FE9C}'),      // THEH
        '\u{062C}' => (Dual, '\u{FE9D}', '\u{FE9E}', '\u{FE9F}', '\u{FEA0}'),      // JEEM
        '\u{062D}' => (Dual, '\u{FEA1}', '\u{FEA2}', '\u{FEA3}', '\u{FEA4}'),      // HAH
        '\u{062E}' => (Dual, '\u{FEA5}', '\u{FEA6}', '\u{FEA7}', '\u{FEA8}'),      // KHAH
        '\u{062F}' => (RightOnly, '\u{FEA9}', '\u{FEAA}', '\u{FEA9}', '\u{FEAA}'), // DAL
        '\u{0630}' => (RightOnly, '\u{FEAB}', '\u{FEAC}', '\u{FEAB}', '\u{FEAC}'), // THAL
        '\u{0631}' => (RightOnly, '\u{FEAD}', '\u{FEAE}', '\u{FEAD}', '\u{FEAE}'), // REH
        '\u{0632}' => (RightOnly, '\u{FEAF}', '\u{FEB0}', '\u{FEAF}', '\u{FEB0}'), // ZAIN
        '\u{0633}' => (Dual, '\u{FEB1}', '\u{FEB2}', '\u{FEB3}', '\u{FEB4}'),      // SEEN
        '\u{0634}' => (Dual, '\u{FEB5}', '\u{FEB6}', '\u{FEB7}', '\u{FEB8}'),      // SHEEN
        '\u{0635}' => (Dual, '\u{FEB9}', '\u{FEBA}', '\u{FEBB}', '\u{FEBC}'),      // SAD
        '\u{0636}' => (Dual, '\u{FEBD}', '\u{FEBE}', '\u{FEBF}', '\u{FEC0}'),      // DAD
        '\u{0637}' => (Dual, '\u{FEC1}', '\u{FEC2}', '\u{FEC3}', '\u{FEC4}'),      // TAH
        '\u{0638}' => (Dual, '\u{FEC5}', '\u{FEC6}', '\u{FEC7}', '\u{FEC8}'),      // ZAH
        '\u{0639}' => (Dual, '\u{FEC9}', '\u{FECA}', '\u{FECB}', '\u{FECC}'),      // AIN
        '\u{063A}' => (Dual, '\u{FECD}', '\u{FECE}', '\u{FECF}', '\u{FED0}'),      // GHAIN
        '\u{0641}' => (Dual, '\u{FED1}', '\u{FED2}', '\u{FED3}', '\u{FED4}'),      // FEH
        '\u{0642}' => (Dual, '\u{FED5}', '\u{FED6}', '\u{FED7}', '\u{FED8}'),      // QAF
        '\u{0643}' => (Dual, '\u{FED9}', '\u{FEDA}', '\u{FEDB}', '\u{FEDC}'),      // KAF
        '\u{0644}' => (Dual, '\u{FEDD}', '\u{FEDE}', '\u{FEDF}', '\u{FEE0}'),      // LAM
        '\u{0645}' => (Dual, '\u{FEE1}', '\u{FEE2}', '\u{FEE3}', '\u{FEE4}'),      // MEEM
        '\u{0646}' => (Dual, '\u{FEE5}', '\u{FEE6}', '\u{FEE7}', '\u{FEE8}'),      // NOON
        '\u{0647}' => (Dual, '\u{FEE9}', '\u{FEEA}', '\u{FEEB}', '\u{FEEC}'),      // HEH
        '\u{0648}' => (RightOnly, '\u{FEED}', '\u{FEEE}', '\u{FEED}', '\u{FEEE}'), // WAW
        '\u{0649}' => (RightOnly, '\u{FEEF}', '\u{FEF0}', '\u{FEEF}', '\u{FEF0}'), // ALEF MAKSURA
        '\u{064A}' => (Dual, '\u{FEF1}', '\u{FEF2}', '\u{FEF3}', '\u{FEF4}'),      // YEH
        // Persian / Urdu common additions
        '\u{067E}' => (Dual, '\u{FB56}', '\u{FB57}', '\u{FB58}', '\u{FB59}'),      // PEH
        '\u{0686}' => (Dual, '\u{FB7A}', '\u{FB7B}', '\u{FB7C}', '\u{FB7D}'),      // TCHEH
        '\u{0698}' => (RightOnly, '\u{FB8A}', '\u{FB8B}', '\u{FB8A}', '\u{FB8B}'), // JEH
        '\u{06A9}' => (Dual, '\u{FB8E}', '\u{FB8F}', '\u{FB90}', '\u{FB91}'),      // KEHEH
        '\u{06AF}' => (Dual, '\u{FB92}', '\u{FB93}', '\u{FB94}', '\u{FB95}'),      // GAF
        '\u{06CC}' => (Dual, '\u{FBFC}', '\u{FBFD}', '\u{FBFE}', '\u{FBFF}'),      // FARSI YEH
        _ => return None,
    };
    Some(entry)
}

#[inline]
fn arabic_join_type(ch: char) -> ArabicJoin {
    let cp = ch as u32;
    if matches!(cp, 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06ED) {
        return ArabicJoin::Transparent;
    }
    if ch == '\u{0640}' {
        // Tatweel joins on both sides
        return ArabicJoin::Dual;
    }
    arabic_forms(ch).map_or(ArabicJoin::None, |f| f.0)
}

/// Applies contextual Arabic shaping in logical order before BiDi reversal,
/// falling back to the original codepoint if `can_render` returns `false`.
fn shape_arabic_logical<F>(chars: &[char], can_render: &mut F) -> Vec<char>
where
    F: FnMut(char) -> bool,
{
    let has_arabic = chars
        .iter()
        .any(|&c| matches!(c as u32, 0x0621..=0x064A | 0x067E | 0x0686 | 0x0698 | 0x06A9 | 0x06AF | 0x06CC));
    if !has_arabic {
        return chars.to_vec();
    }

    let n = chars.len();
    let mut out = Vec::with_capacity(n);

    for i in 0..n {
        let ch = chars[i];
        let Some((join, iso, fin, init, med)) = arabic_forms(ch) else {
            out.push(ch);
            continue;
        };

        // Find nearest non-transparent previous character.
        let mut prev_join = ArabicJoin::None;
        let mut j = i;
        while j > 0 {
            j -= 1;
            let jt = arabic_join_type(chars[j]);
            if jt != ArabicJoin::Transparent {
                prev_join = jt;
                break;
            }
        }

        // Find nearest non-transparent next character.
        let mut next_join = ArabicJoin::None;
        let mut k = i + 1;
        while k < n {
            let jt = arabic_join_type(chars[k]);
            if jt != ArabicJoin::Transparent {
                next_join = jt;
                break;
            }
            k += 1;
        }

        let connect_prev =
            matches!(join, ArabicJoin::RightOnly | ArabicJoin::Dual) && prev_join == ArabicJoin::Dual;
        let connect_next =
            join == ArabicJoin::Dual && matches!(next_join, ArabicJoin::RightOnly | ArabicJoin::Dual);

        let candidate = match (connect_prev, connect_next) {
            (false, false) => iso,
            (true, false) => fin,
            (false, true) => init,
            (true, true) => med,
        };

        if can_render(candidate) {
            out.push(candidate);
        } else {
            out.push(ch);
        }
    }

    out
}

/// Converts a single logical line into visual left-to-right character order using
/// `unicode-bidi` (UAX #9) and optional Arabic presentation-form shaping.
pub fn reorder_visual_line_with_shaping<F>(line: &str, mut can_render: F) -> VisualLine
where
    F: FnMut(char) -> bool,
{
    if line.is_empty() {
        return VisualLine {
            chars: Vec::new(),
            is_rtl: false,
        };
    }

    // Fast path: LTR-only lines (ASCII, Turkish, European, Cyrillic, CJK).
    if !contains_bidi_or_rtl(line) {
        return VisualLine {
            chars: line.chars().collect(),
            is_rtl: false,
        };
    }

    let bidi_info = BidiInfo::new(line, None);
    let mut visual_chars = Vec::with_capacity(line.chars().count());
    let mut base_rtl = false;

    for (idx, para) in bidi_info.paragraphs.iter().enumerate() {
        if idx == 0 {
            base_rtl = para.level.is_rtl();
        }
        let (levels, runs) = bidi_info.visual_runs(para, para.range.clone());
        for run in runs {
            let run_slice = &line[run.clone()];
            let run_rtl = levels[run.start].is_rtl();
            if run_rtl {
                let logical: Vec<char> = run_slice.chars().collect();
                let shaped = shape_arabic_logical(&logical, &mut can_render);
                for ch in shaped.into_iter().rev() {
                    if !is_bidi_format_control(ch) {
                        visual_chars.push(mirror_rtl_char(ch));
                    }
                }
            } else {
                for ch in run_slice.chars() {
                    if !is_bidi_format_control(ch) {
                        visual_chars.push(ch);
                    }
                }
            }
        }
    }

    VisualLine {
        chars: visual_chars,
        is_rtl: base_rtl,
    }
}

/// Reorders a single logical line without font-specific presentation-form checks.
pub fn reorder_visual_line(line: &str) -> VisualLine {
    reorder_visual_line_with_shaping(line, |_| false)
}

#[inline]
fn is_bidi_format_control(ch: char) -> bool {
    matches!(
        ch as u32,
        0x200E..=0x200F | 0x202A..=0x202E | 0x2066..=0x2069
    )
}
