//! CSS Syntax Level 3 parser (`cssparser`), selector matcher, `@media` evaluator,
//! custom property (`var(--...)`) resolver, mobile User-Agent stylesheet, and cascade engine.

use std::sync::OnceLock;

use ahash::AHashMap;
use cssparser::{
    AtRuleParser, BasicParseErrorKind, CowRcStr, DeclarationParser, ParseError, Parser,
    ParserInput, ParserState, QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser,
    StyleSheetParser,
};
use kestrel_types::{Color, Viewport};

use crate::dom::{ArenaDom, ElementData, NodeId, NodeKind};

/// Media environment against which `@media` rules are evaluated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MediaContext {
    pub viewport: Viewport,
    pub dark_mode: bool,
}

impl MediaContext {
    pub fn new(viewport: Viewport, dark_mode: bool) -> Self {
        Self {
            viewport,
            dark_mode,
        }
    }
}

/// CSS selector specificity `(id_count, class_attr_pseudo_count, tag_count)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Specificity(pub u32, pub u32, pub u32);

/// Attribute matching operator in CSS selectors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrOp {
    Exists,
    Equals,
    Includes,
    Prefix,
    Suffix,
    Substring,
}

/// Single `[attr...]` selector predicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrSelector {
    pub name: String,
    pub op: AttrOp,
    pub value: Option<String>,
    pub case_insensitive: bool,
}

/// Supported CSS structural/link pseudo-classes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PseudoClass {
    Root,
    FirstChild,
    LastChild,
    OnlyChild,
    Empty,
    Link,
    /// CSS Selectors Level 4 `:defined` — true for standard HTML elements (no `-` in tag name).
    Defined,
    NthChild(i32, i32), // a*n + b
    Not(Vec<CompoundSelector>),
    Is {
        selectors: Vec<CompoundSelector>,
        zero_specificity: bool,
    },
    /// Dynamic or unsupported pseudo-classes (`:hover`, `:focus`, `:active`, etc.) — false at rest.
    NeverAtRest,
}

/// A compound selector (no combinators), e.g., `div.card#main[type="search"]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompoundSelector {
    pub tag: Option<String>,
    pub id: Option<String>,
    pub classes: Vec<String>,
    pub attrs: Vec<AttrSelector>,
    pub pseudos: Vec<PseudoClass>,
    pub has_pseudo_element: bool,
}

impl CompoundSelector {
    pub fn specificity(&self) -> Specificity {
        let mut ids = u32::from(self.id.is_some());
        let mut classes = (self.classes.len() + self.attrs.len()) as u32;
        let mut tags = u32::from(self.tag.is_some()) + u32::from(self.has_pseudo_element);
        for p in &self.pseudos {
            match p {
                PseudoClass::Not(list) => {
                    if let Some(s) = list.iter().map(CompoundSelector::specificity).max() {
                        ids += s.0;
                        classes += s.1;
                        tags += s.2;
                    }
                }
                PseudoClass::Is {
                    selectors,
                    zero_specificity,
                } => {
                    if !*zero_specificity {
                        if let Some(s) = selectors.iter().map(CompoundSelector::specificity).max() {
                            ids += s.0;
                            classes += s.1;
                            tags += s.2;
                        }
                    }
                }
                _ => classes += 1,
            }
        }
        Specificity(ids, classes, tags)
    }

    pub fn is_empty(&self) -> bool {
        self.tag.is_none()
            && self.id.is_none()
            && self.classes.is_empty()
            && self.attrs.is_empty()
            && self.pseudos.is_empty()
            && !self.has_pseudo_element
    }
}

/// Combinator connecting two compound selectors in a complex selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    AdjacentSibling,
    GeneralSibling,
}

/// A full complex selector such as `main > ul.list li.item`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComplexSelector {
    /// Sequence stored left-to-right: `parts[0] (combinators[0]) parts[1] ...`.
    pub parts: Vec<CompoundSelector>,
    pub combinators: Vec<Combinator>,
    pub specificity: Specificity,
}

/// A parsed CSS property declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub name: String,
    pub value: String,
    pub important: bool,
}

/// A style rule: one or more selectors + declarations.
#[derive(Debug, Clone)]
pub struct StyleRule {
    pub selectors: Vec<ComplexSelector>,
    pub declarations: Vec<Declaration>,
}

/// Media query condition feature.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaFeature {
    MinWidth(f32),
    MaxWidth(f32),
    MinHeight(f32),
    MaxHeight(f32),
    PrefersColorSchemeDark,
    PrefersColorSchemeLight,
    OrientationPortrait,
    OrientationLandscape,
    Unsupported(bool),
}

/// Single media query branch (e.g. `screen and (max-width: 600px)`).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaQuery {
    pub negated: bool,
    pub media_type: Option<String>,
    pub features: Vec<MediaFeature>,
}

impl MediaQuery {
    pub fn matches(&self, ctx: &MediaContext) -> bool {
        let mut ok = match self.media_type.as_deref() {
            None | Some("all") | Some("screen") => true,
            Some(_) => false,
        };
        if ok {
            let vw = ctx.viewport.width as f32;
            let vh = ctx.viewport.height as f32;
            for feat in &self.features {
                let matched = match *feat {
                    MediaFeature::MinWidth(w) => vw >= w,
                    MediaFeature::MaxWidth(w) => vw <= w,
                    MediaFeature::MinHeight(h) => vh >= h,
                    MediaFeature::MaxHeight(h) => vh <= h,
                    MediaFeature::PrefersColorSchemeDark => ctx.dark_mode,
                    MediaFeature::PrefersColorSchemeLight => !ctx.dark_mode,
                    MediaFeature::OrientationPortrait => vh >= vw,
                    MediaFeature::OrientationLandscape => vw > vh,
                    MediaFeature::Unsupported(val) => val,
                };
                if !matched {
                    ok = false;
                    break;
                }
            }
        }
        if self.negated {
            !ok
        } else {
            ok
        }
    }
}

/// Top-level CSS stylesheet rule.
#[derive(Debug, Clone)]
pub enum CssRule {
    Style(StyleRule),
    Media {
        queries: Vec<MediaQuery>,
        rules: Vec<CssRule>,
    },
}

/// Parsed CSS stylesheet.
#[derive(Debug, Clone, Default)]
pub struct Stylesheet {
    pub rules: Vec<CssRule>,
}

/// Parses a CSS stylesheet string using `cssparser`.
pub fn parse_stylesheet(css: &str) -> Stylesheet {
    let mut input = ParserInput::new(css);
    let mut parser = Parser::new(&mut input);
    let mut rule_parser = TopLevelParser;
    let mut rules = Vec::new();
    for rule in StyleSheetParser::new(&mut parser, &mut rule_parser).flatten() {
        rules.push(rule);
    }
    Stylesheet { rules }
}

/// Parses an inline `style="..."` attribute string using `cssparser`.
pub fn parse_inline_declarations(style_attr: &str) -> Vec<Declaration> {
    let mut input = ParserInput::new(style_attr);
    let mut parser = Parser::new(&mut input);
    parse_declaration_block(&mut parser)
}

fn parse_declaration_block(parser: &mut Parser<'_, '_>) -> Vec<Declaration> {
    let mut decl_parser = DeclListParser;
    let mut out = Vec::new();
    for decl in RuleBodyParser::new(parser, &mut decl_parser).flatten() {
        out.push(decl);
    }
    out
}

struct TopLevelParser;

enum AtPrelude {
    Media(Vec<MediaQuery>),
}

impl<'i> QualifiedRuleParser<'i> for TopLevelParser {
    type Prelude = Vec<ComplexSelector>;
    type QualifiedRule = CssRule;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        let start = input.position();
        while input.next().is_ok() {}
        let raw = input.slice_from(start).trim();
        let selectors = parse_selector_list(raw);
        if selectors.is_empty() {
            Err(input.new_error(BasicParseErrorKind::QualifiedRuleInvalid))
        } else {
            Ok(selectors)
        }
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::QualifiedRule, ParseError<'i, Self::Error>> {
        let declarations = parse_declaration_block(input);
        Ok(CssRule::Style(StyleRule {
            selectors: prelude,
            declarations,
        }))
    }
}

impl<'i> AtRuleParser<'i> for TopLevelParser {
    type Prelude = AtPrelude;
    type AtRule = CssRule;
    type Error = ();

    fn parse_prelude<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::Prelude, ParseError<'i, Self::Error>> {
        if name.eq_ignore_ascii_case("media") {
            let start = input.position();
            while input.next().is_ok() {}
            let raw = input.slice_from(start).trim();
            let queries = parse_media_query_list(raw);
            Ok(AtPrelude::Media(queries))
        } else {
            Err(input.new_error(BasicParseErrorKind::AtRuleInvalid(name)))
        }
    }

    fn parse_block<'t>(
        &mut self,
        prelude: Self::Prelude,
        _start: &ParserState,
        input: &mut Parser<'i, 't>,
    ) -> Result<Self::AtRule, ParseError<'i, Self::Error>> {
        match prelude {
            AtPrelude::Media(queries) => {
                let mut nested_parser = TopLevelParser;
                let mut rules = Vec::new();
                for r in StyleSheetParser::new(input, &mut nested_parser).flatten() {
                    rules.push(r);
                }
                Ok(CssRule::Media { queries, rules })
            }
        }
    }
}

struct DeclListParser;

impl<'i> DeclarationParser<'i> for DeclListParser {
    type Declaration = Declaration;
    type Error = ();

    fn parse_value<'t>(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i, 't>,
        _declaration_start: &ParserState,
    ) -> Result<Self::Declaration, ParseError<'i, Self::Error>> {
        let prop_name = if name.starts_with("--") {
            name.to_string()
        } else {
            name.to_ascii_lowercase()
        };
        let start = input.position();
        while input.next().is_ok() {}
        let raw = strip_css_comments(input.slice_from(start));
        let (value, important) = strip_important(&raw);
        let value = value.trim().to_owned();
        if value.is_empty() {
            return Err(input.new_error(BasicParseErrorKind::EndOfInput));
        }
        Ok(Declaration {
            name: prop_name,
            value,
            important,
        })
    }
}

impl<'i> AtRuleParser<'i> for DeclListParser {
    type Prelude = ();
    type AtRule = Declaration;
    type Error = ();
}

impl<'i> QualifiedRuleParser<'i> for DeclListParser {
    type Prelude = ();
    type QualifiedRule = Declaration;
    type Error = ();
}

impl<'i> RuleBodyItemParser<'i, Declaration, ()> for DeclListParser {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

fn strip_css_comments(raw: &str) -> String {
    if !raw.contains("/*") {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("*/") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn strip_important(raw: &str) -> (&str, bool) {
    let trimmed = raw.trim_end();
    if let Some(idx) = trimmed.rfind('!') {
        let tail = trimmed[idx + 1..].trim();
        if tail.eq_ignore_ascii_case("important") {
            return (trimmed[..idx].trim_end(), true);
        }
    }
    (trimmed, false)
}

// ============================================================================
// Selector Parser & Matcher
// ============================================================================

/// Parses a comma-separated CSS selector list (e.g. `h1, div.card > p.lead`).
pub fn parse_selector_list(input: &str) -> Vec<ComplexSelector> {
    let cleaned = strip_css_comments(input);
    split_top_level(&cleaned, ',')
        .into_iter()
        .filter_map(|part| parse_complex_selector(part.trim()))
        .collect()
}

fn split_top_level(input: &str, sep: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth_paren = 0i32;
    let mut depth_bracket = 0i32;
    let mut quote: Option<char> = None;
    let mut start = 0usize;
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = input[i..].chars().next().unwrap();
        let len = ch.len_utf8();
        if let Some(q) = quote {
            if ch == '\\' && i + len < bytes.len() {
                i += len;
                let next_ch = input[i..].chars().next().unwrap();
                i += next_ch.len_utf8();
                continue;
            }
            if ch == q {
                quote = None;
            }
        } else {
            match ch {
                '"' | '\'' => quote = Some(ch),
                '(' => depth_paren += 1,
                ')' => depth_paren = (depth_paren - 1).max(0),
                '[' => depth_bracket += 1,
                ']' => depth_bracket = (depth_bracket - 1).max(0),
                c if c == sep && depth_paren == 0 && depth_bracket == 0 => {
                    out.push(&input[start..i]);
                    start = i + len;
                }
                _ => {}
            }
        }
        i += len;
    }
    if start <= input.len() {
        out.push(&input[start..]);
    }
    out
}

fn parse_complex_selector(raw: &str) -> Option<ComplexSelector> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut combinators = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let compound = parse_compound(s, &mut i)?;
        parts.push(compound);

        // Parse optional combinator between compounds.
        let ws_start = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let comb = match bytes[i] {
            b'>' => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Combinator::Child
            }
            b'+' => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Combinator::AdjacentSibling
            }
            b'~' => {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                Combinator::GeneralSibling
            }
            _ if i > ws_start => Combinator::Descendant,
            _ => return None,
        };
        combinators.push(comb);
    }

    if parts.is_empty() || parts.len() != combinators.len() + 1 {
        return None;
    }

    let mut spec = Specificity::default();
    for p in &parts {
        let ps = p.specificity();
        spec.0 += ps.0;
        spec.1 += ps.1;
        spec.2 += ps.2;
    }

    Some(ComplexSelector {
        parts,
        combinators,
        specificity: spec,
    })
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b >= 0x80
}

fn read_ident<'a>(s: &'a str, i: &mut usize) -> &'a str {
    let start = *i;
    let bytes = s.as_bytes();
    while *i < bytes.len() && is_ident_char(bytes[*i]) {
        *i += 1;
    }
    &s[start..*i]
}

fn parse_compound(s: &str, i: &mut usize) -> Option<CompoundSelector> {
    let bytes = s.as_bytes();
    let mut sel = CompoundSelector::default();
    let mut matched_any = false;

    // Optional type selector or universal `*`.
    if *i < bytes.len() {
        if bytes[*i] == b'*' {
            *i += 1;
            matched_any = true;
        } else if bytes[*i].is_ascii_alphabetic() || bytes[*i] == b'_' {
            let tag = read_ident(s, i);
            if !tag.is_empty() {
                sel.tag = Some(tag.to_ascii_lowercase());
                matched_any = true;
            }
        }
    }

    while *i < bytes.len() {
        match bytes[*i] {
            b'#' => {
                *i += 1;
                let id = read_ident(s, i);
                if id.is_empty() {
                    return None;
                }
                sel.id = Some(id.to_owned());
                matched_any = true;
            }
            b'.' => {
                *i += 1;
                let cls = read_ident(s, i);
                if cls.is_empty() {
                    return None;
                }
                sel.classes.push(cls.to_owned());
                matched_any = true;
            }
            b'[' => {
                *i += 1;
                let attr = parse_attr_selector(s, i)?;
                sel.attrs.push(attr);
                matched_any = true;
            }
            b':' => {
                *i += 1;
                if *i < bytes.len() && bytes[*i] == b':' {
                    *i += 1;
                    let _pe = read_ident(s, i);
                    sel.has_pseudo_element = true;
                    matched_any = true;
                } else {
                    let pname = read_ident(s, i).to_ascii_lowercase();
                    if pname.is_empty() {
                        return None;
                    }
                    let mut arg: Option<String> = None;
                    if *i < bytes.len() && bytes[*i] == b'(' {
                        *i += 1;
                        let arg_start = *i;
                        let mut depth = 1i32;
                        while *i < bytes.len() && depth > 0 {
                            match bytes[*i] {
                                b'(' => depth += 1,
                                b')' => depth -= 1,
                                _ => {}
                            }
                            if depth > 0 {
                                *i += 1;
                            }
                        }
                        arg = Some(s[arg_start..*i].trim().to_owned());
                        if *i < bytes.len() && bytes[*i] == b')' {
                            *i += 1;
                        }
                    }
                    let parse_arg_compounds = |raw: Option<&str>| -> Vec<CompoundSelector> {
                        let Some(inner_raw) = raw else {
                            return Vec::new();
                        };
                        split_top_level(inner_raw, ',')
                            .into_iter()
                            .filter_map(|part| {
                                let trimmed = part.trim();
                                if trimmed.is_empty() {
                                    return None;
                                }
                                let mut idx = 0;
                                parse_compound(trimmed, &mut idx)
                            })
                            .collect()
                    };
                    let pseudo = match pname.as_str() {
                        "root" => PseudoClass::Root,
                        "first-child" => PseudoClass::FirstChild,
                        "last-child" => PseudoClass::LastChild,
                        "only-child" => PseudoClass::OnlyChild,
                        "empty" => PseudoClass::Empty,
                        "link" | "any-link" => PseudoClass::Link,
                        "defined" => PseudoClass::Defined,
                        "nth-child" => arg
                            .as_deref()
                            .and_then(parse_nth_expr)
                            .map_or(PseudoClass::NeverAtRest, |(a, b)| PseudoClass::NthChild(a, b)),
                        "not" => {
                            let list = parse_arg_compounds(arg.as_deref());
                            if list.is_empty() {
                                PseudoClass::NeverAtRest
                            } else {
                                PseudoClass::Not(list)
                            }
                        }
                        "is" => {
                            let list = parse_arg_compounds(arg.as_deref());
                            if list.is_empty() {
                                PseudoClass::NeverAtRest
                            } else {
                                PseudoClass::Is {
                                    selectors: list,
                                    zero_specificity: false,
                                }
                            }
                        }
                        "where" => {
                            let list = parse_arg_compounds(arg.as_deref());
                            if list.is_empty() {
                                PseudoClass::NeverAtRest
                            } else {
                                PseudoClass::Is {
                                    selectors: list,
                                    zero_specificity: true,
                                }
                            }
                        }
                        "before" | "after" | "first-line" | "first-letter" | "marker"
                        | "backdrop" | "placeholder" => {
                            sel.has_pseudo_element = true;
                            matched_any = true;
                            continue;
                        }
                        _ => PseudoClass::NeverAtRest,
                    };
                    sel.pseudos.push(pseudo);
                    matched_any = true;
                }
            }
            _ => break,
        }
    }

    if matched_any {
        Some(sel)
    } else {
        None
    }
}

fn parse_attr_selector(s: &str, i: &mut usize) -> Option<AttrSelector> {
    let bytes = s.as_bytes();
    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    let name = read_ident(s, i).to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    if *i < bytes.len() && bytes[*i] == b']' {
        *i += 1;
        return Some(AttrSelector {
            name,
            op: AttrOp::Exists,
            value: None,
            case_insensitive: false,
        });
    }
    let op = if *i + 1 < bytes.len() && bytes[*i + 1] == b'=' {
        let op = match bytes[*i] {
            b'~' => AttrOp::Includes,
            b'^' => AttrOp::Prefix,
            b'$' => AttrOp::Suffix,
            b'*' => AttrOp::Substring,
            _ => return None,
        };
        *i += 2;
        op
    } else if *i < bytes.len() && bytes[*i] == b'=' {
        *i += 1;
        AttrOp::Equals
    } else {
        return None;
    };

    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    let value = if *i < bytes.len() && (bytes[*i] == b'"' || bytes[*i] == b'\'') {
        let q = bytes[*i];
        *i += 1;
        let start = *i;
        while *i < bytes.len() && bytes[*i] != q {
            *i += 1;
        }
        let v = s[start..*i].to_owned();
        if *i < bytes.len() && bytes[*i] == q {
            *i += 1;
        }
        v
    } else {
        let start = *i;
        while *i < bytes.len() && bytes[*i] != b']' && !bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
        s[start..*i].to_owned()
    };

    while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
        *i += 1;
    }
    let mut case_insensitive = false;
    if *i < bytes.len() && (bytes[*i] == b'i' || bytes[*i] == b'I') {
        case_insensitive = true;
        *i += 1;
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }
    if *i < bytes.len() && bytes[*i] == b']' {
        *i += 1;
        Some(AttrSelector {
            name,
            op,
            value: Some(value),
            case_insensitive,
        })
    } else {
        None
    }
}

fn parse_nth_expr(raw: &str) -> Option<(i32, i32)> {
    let s: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect::<String>()
        .to_ascii_lowercase();
    if s == "odd" {
        return Some((2, 1));
    }
    if s == "even" {
        return Some((2, 0));
    }
    if let Ok(b) = s.parse::<i32>() {
        return Some((0, b));
    }
    let (a_str, b_str) = s.split_once('n')?;
    let a = match a_str {
        "" | "+" => 1,
        "-" => -1,
        other => other.parse::<i32>().ok()?,
    };
    let b = if b_str.is_empty() {
        0
    } else {
        b_str.parse::<i32>().ok()?
    };
    Some((a, b))
}

/// Checks if a DOM element node matches any selector in `selectors`.
pub fn matches_selector_list(dom: &ArenaDom, node: NodeId, selectors: &[ComplexSelector]) -> bool {
    selectors.iter().any(|sel| matches_complex(dom, node, sel))
}

/// Checks if a DOM element node matches a single complex selector (right-to-left).
pub fn matches_complex(dom: &ArenaDom, node: NodeId, sel: &ComplexSelector) -> bool {
    if sel.parts.is_empty() {
        return false;
    }
    let last_idx = sel.parts.len() - 1;
    matches_complex_at(dom, node, sel, last_idx)
}

fn matches_complex_at(
    dom: &ArenaDom,
    node: NodeId,
    sel: &ComplexSelector,
    part_idx: usize,
) -> bool {
    if !matches_compound(dom, node, &sel.parts[part_idx]) {
        return false;
    }
    if part_idx == 0 {
        return true;
    }
    let comb = sel.combinators[part_idx - 1];
    match comb {
        Combinator::Child => {
            if let Some(parent) = dom.parent(node) {
                if dom.node(parent).as_element().is_some() {
                    return matches_complex_at(dom, parent, sel, part_idx - 1);
                }
            }
            false
        }
        Combinator::Descendant => {
            let mut cur = dom.parent(node);
            while let Some(anc) = cur {
                if dom.node(anc).as_element().is_some()
                    && matches_complex_at(dom, anc, sel, part_idx - 1)
                {
                    return true;
                }
                cur = dom.parent(anc);
            }
            false
        }
        Combinator::AdjacentSibling => {
            let mut cur = dom.node(node).prev_sibling();
            while let Some(sib) = cur {
                if dom.node(sib).as_element().is_some() {
                    return matches_complex_at(dom, sib, sel, part_idx - 1);
                }
                cur = dom.node(sib).prev_sibling();
            }
            false
        }
        Combinator::GeneralSibling => {
            let mut cur = dom.node(node).prev_sibling();
            while let Some(sib) = cur {
                if dom.node(sib).as_element().is_some()
                    && matches_complex_at(dom, sib, sel, part_idx - 1)
                {
                    return true;
                }
                cur = dom.node(sib).prev_sibling();
            }
            false
        }
    }
}

fn matches_compound(dom: &ArenaDom, node: NodeId, sel: &CompoundSelector) -> bool {
    if sel.has_pseudo_element {
        // Pseudo-element rules (`::before`, `::after`) do not style the host element directly.
        return false;
    }
    let Some(el) = dom.get(node).and_then(|n| n.as_element()) else {
        return false;
    };
    if let Some(ref tag) = sel.tag {
        if !el.tag_name().eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    if let Some(ref id) = sel.id {
        if el.id() != Some(id.as_str()) {
            return false;
        }
    }
    for cls in &sel.classes {
        if !el.has_class(cls) {
            return false;
        }
    }
    for attr in &sel.attrs {
        if !matches_attr(el, attr) {
            return false;
        }
    }
    for pseudo in &sel.pseudos {
        if !matches_pseudo(dom, node, el, pseudo) {
            return false;
        }
    }
    true
}

fn matches_attr(el: &ElementData, sel: &AttrSelector) -> bool {
    let Some(val) = el.get_attr(&sel.name) else {
        return false;
    };
    let Some(expected) = sel.value.as_deref() else {
        return true;
    };
    let (v, e): (std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>) = if sel.case_insensitive {
        (val.to_ascii_lowercase().into(), expected.to_ascii_lowercase().into())
    } else {
        (val.into(), expected.into())
    };
    match sel.op {
        AttrOp::Exists => true,
        AttrOp::Equals => v == e,
        AttrOp::Includes => !e.is_empty() && v.split_ascii_whitespace().any(|w| w == e.as_ref()),
        AttrOp::Prefix => !e.is_empty() && v.starts_with(e.as_ref()),
        AttrOp::Suffix => !e.is_empty() && v.ends_with(e.as_ref()),
        AttrOp::Substring => !e.is_empty() && v.contains(e.as_ref()),
    }
}

fn matches_pseudo(dom: &ArenaDom, node: NodeId, el: &ElementData, pseudo: &PseudoClass) -> bool {
    match pseudo {
        PseudoClass::Root => dom.parent(node) == Some(dom.document()),
        PseudoClass::FirstChild => prev_element_sibling(dom, node).is_none(),
        PseudoClass::LastChild => next_element_sibling(dom, node).is_none(),
        PseudoClass::OnlyChild => {
            prev_element_sibling(dom, node).is_none() && next_element_sibling(dom, node).is_none()
        }
        PseudoClass::Empty => dom.children(node).all(|c| match &dom.node(c).kind {
            NodeKind::Comment(_) => true,
            NodeKind::Text(t) => t.is_empty(),
            _ => false,
        }),
        PseudoClass::Link => el.tag_name() == "a" && el.get_attr("href").is_some(),
        PseudoClass::Defined => {
            !el.tag_name().contains('-') || dom.is_custom_element_defined(el.tag_name())
        }
        PseudoClass::NthChild(a, b) => {
            let mut idx = 1i32;
            let mut cur = prev_element_sibling(dom, node);
            while let Some(p) = cur {
                idx += 1;
                cur = prev_element_sibling(dom, p);
            }
            if *a == 0 {
                idx == *b
            } else {
                let diff = idx - *b;
                (diff % *a == 0) && (diff / *a >= 0)
            }
        }
        PseudoClass::Not(list) => !list.iter().any(|inner| matches_compound(dom, node, inner)),
        PseudoClass::Is { selectors, .. } => {
            selectors.iter().any(|inner| matches_compound(dom, node, inner))
        }
        PseudoClass::NeverAtRest => false,
    }
}

fn prev_element_sibling(dom: &ArenaDom, node: NodeId) -> Option<NodeId> {
    let mut cur = dom.node(node).prev_sibling();
    while let Some(sib) = cur {
        if dom.node(sib).as_element().is_some() {
            return Some(sib);
        }
        cur = dom.node(sib).prev_sibling();
    }
    None
}

fn next_element_sibling(dom: &ArenaDom, node: NodeId) -> Option<NodeId> {
    let mut cur = dom.node(node).next_sibling();
    while let Some(sib) = cur {
        if dom.node(sib).as_element().is_some() {
            return Some(sib);
        }
        cur = dom.node(sib).next_sibling();
    }
    None
}

// ============================================================================
// Media Query Parser
// ============================================================================

pub fn parse_media_query_list(raw: &str) -> Vec<MediaQuery> {
    let cleaned = strip_css_comments(raw);
    if cleaned.trim().is_empty() {
        return vec![MediaQuery {
            negated: false,
            media_type: Some("all".into()),
            features: Vec::new(),
        }];
    }
    split_top_level(&cleaned, ',')
        .into_iter()
        .map(|branch| parse_single_media_query(branch.trim()))
        .collect()
}

fn parse_single_media_query(raw: &str) -> MediaQuery {
    let mut mq = MediaQuery {
        negated: false,
        media_type: None,
        features: Vec::new(),
    };
    let lower = raw.to_ascii_lowercase();
    let mut rest = lower.trim();
    if let Some(after) = rest.strip_prefix("not ") {
        mq.negated = true;
        rest = after.trim();
    } else if let Some(after) = rest.strip_prefix("only ") {
        rest = after.trim();
    }

    // Extract parenthesized features `(key: value)` and optional leading media type.
    if !rest.starts_with('(') {
        let first_word = rest.split_ascii_whitespace().next().unwrap_or("");
        if matches!(first_word, "all" | "screen" | "print" | "speech") {
            mq.media_type = Some(first_word.to_owned());
            rest = rest[first_word.len()..].trim();
        }
    }

    let mut pos = 0usize;
    let bytes = rest.as_bytes();
    while pos < bytes.len() {
        if bytes[pos] == b'(' {
            let start = pos + 1;
            let mut depth = 1i32;
            pos += 1;
            while pos < bytes.len() && depth > 0 {
                match bytes[pos] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                if depth > 0 {
                    pos += 1;
                }
            }
            let expr = rest[start..pos].trim();
            if pos < bytes.len() && bytes[pos] == b')' {
                pos += 1;
            }
            mq.features.push(parse_media_feature(expr));
        } else {
            pos += 1;
        }
    }
    mq
}

fn parse_media_feature(expr: &str) -> MediaFeature {
    if let Some((k, v)) = expr.split_once(':') {
        let key = k.trim();
        let val = v.trim();
        match key {
            "max-width" => parse_media_length_px(val)
                .map_or(MediaFeature::Unsupported(false), MediaFeature::MaxWidth),
            "min-width" => parse_media_length_px(val)
                .map_or(MediaFeature::Unsupported(false), MediaFeature::MinWidth),
            "max-height" => parse_media_length_px(val)
                .map_or(MediaFeature::Unsupported(false), MediaFeature::MaxHeight),
            "min-height" => parse_media_length_px(val)
                .map_or(MediaFeature::Unsupported(false), MediaFeature::MinHeight),
            "prefers-color-scheme" => match val {
                "dark" => MediaFeature::PrefersColorSchemeDark,
                "light" => MediaFeature::PrefersColorSchemeLight,
                _ => MediaFeature::Unsupported(false),
            },
            "orientation" => match val {
                "portrait" => MediaFeature::OrientationPortrait,
                "landscape" => MediaFeature::OrientationLandscape,
                _ => MediaFeature::Unsupported(false),
            },
            "hover" => MediaFeature::Unsupported(val == "none"),
            "pointer" => MediaFeature::Unsupported(val == "coarse"),
            _ => MediaFeature::Unsupported(true),
        }
    } else {
        MediaFeature::Unsupported(true)
    }
}

fn parse_media_length_px(s: &str) -> Option<f32> {
    let s = s.trim();
    if let Some(n) = s.strip_suffix("px") {
        n.trim().parse::<f32>().ok()
    } else if let Some(n) = s.strip_suffix("em").or_else(|| s.strip_suffix("rem")) {
        n.trim().parse::<f32>().ok().map(|v| v * 16.0)
    } else {
        s.parse::<f32>().ok()
    }
}

// ============================================================================
// Computed Style Types
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplayMode {
    #[default]
    Block,
    Inline,
    InlineBlock,
    Flex,
    Grid,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlexDir {
    #[default]
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlexWrapMode {
    #[default]
    NoWrap,
    Wrap,
    WrapReverse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JustifyMode {
    Start,
    End,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignMode {
    Start,
    End,
    Center,
    Stretch,
    Baseline,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum CssSize {
    #[default]
    Auto,
    Px(f32),
    Percent(f32), // 0.0..=1.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CssTextAlign {
    #[default]
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverflowMode {
    #[default]
    Visible,
    Hidden,
    Scroll,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PositionMode {
    #[default]
    Static,
    Relative,
    Absolute,
    Fixed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoxSizingMode {
    #[default]
    BorderBox,
    ContentBox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VisibilityMode {
    #[default]
    Visible,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WhiteSpaceMode {
    #[default]
    Normal,
    NoWrap,
    Pre,
    PreWrap,
}

/// Grid track sizing item parsed from `grid-template-columns` / `grid-template-rows`.
#[derive(Debug, Clone, PartialEq)]
pub enum GridTrackDef {
    Px(f32),
    Percent(f32), // 0.0..=1.0
    Fr(f32),
    Auto,
    MinMax(Box<GridTrackDef>, Box<GridTrackDef>),
    RepeatCount(u16, Vec<GridTrackDef>),
    RepeatAutoFit(Vec<GridTrackDef>),
    RepeatAutoFill(Vec<GridTrackDef>),
}

/// Edge values `[top, right, bottom, left]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Edges<T> {
    pub top: T,
    pub right: T,
    pub bottom: T,
    pub left: T,
}

impl<T: Copy> Edges<T> {
    pub const fn all(v: T) -> Self {
        Self {
            top: v,
            right: v,
            bottom: v,
            left: v,
        }
    }
}

/// Fully resolved computed CSS style for a DOM node.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputedStyle {
    pub display: DisplayMode,
    pub flex_direction: FlexDir,
    pub flex_wrap: FlexWrapMode,
    pub justify_content: Option<JustifyMode>,
    pub align_items: Option<AlignMode>,
    pub align_self: Option<AlignMode>,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: CssSize,
    pub row_gap: f32,
    pub column_gap: f32,
    pub grid_template_columns: Vec<GridTrackDef>,
    pub grid_template_rows: Vec<GridTrackDef>,
    pub grid_column_span: Option<u16>,
    pub grid_row_span: Option<u16>,
    pub width: CssSize,
    pub height: CssSize,
    pub min_width: CssSize,
    pub min_height: CssSize,
    pub max_width: CssSize,
    pub max_height: CssSize,
    pub aspect_ratio: Option<f32>,
    pub box_sizing: BoxSizingMode,
    pub margin: Edges<CssSize>,
    pub padding: Edges<CssSize>,
    pub border_width: Edges<f32>,
    pub border_color: Edges<Color>,
    pub border_radius: [f32; 4], // [tl, tr, br, bl]
    pub background_color: Color,
    pub has_mask_image: bool,
    pub color: Color,
    pub font_size: f32,
    pub font_weight: u16,
    pub italic: bool,
    pub monospace: bool,
    pub line_height: f32, // CSS pixels
    pub text_align: CssTextAlign,
    pub underline: bool,
    pub white_space: WhiteSpaceMode,
    pub overflow_x: OverflowMode,
    pub overflow_y: OverflowMode,
    pub position: PositionMode,
    pub inset: Edges<CssSize>,
    pub z_index: i32,
    pub opacity: f32,
    pub visibility: VisibilityMode,
}

impl Default for ComputedStyle {
    fn default() -> Self {
        Self {
            display: DisplayMode::Inline,
            flex_direction: FlexDir::Row,
            flex_wrap: FlexWrapMode::NoWrap,
            justify_content: None,
            align_items: None,
            align_self: None,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: CssSize::Auto,
            row_gap: 0.0,
            column_gap: 0.0,
            grid_template_columns: Vec::new(),
            grid_template_rows: Vec::new(),
            grid_column_span: None,
            grid_row_span: None,
            width: CssSize::Auto,
            height: CssSize::Auto,
            min_width: CssSize::Auto,
            min_height: CssSize::Auto,
            max_width: CssSize::Auto,
            max_height: CssSize::Auto,
            aspect_ratio: None,
            box_sizing: BoxSizingMode::BorderBox,
            margin: Edges::all(CssSize::Px(0.0)),
            padding: Edges::all(CssSize::Px(0.0)),
            border_width: Edges::all(0.0),
            border_color: Edges::all(Color::TRANSPARENT),
            border_radius: [0.0; 4],
            background_color: Color::TRANSPARENT,
            has_mask_image: false,
            color: Color::TEXT_PRIMARY,
            font_size: 16.0,
            font_weight: 400,
            italic: false,
            monospace: false,
            line_height: 24.0,
            text_align: CssTextAlign::Left,
            underline: false,
            white_space: WhiteSpaceMode::Normal,
            overflow_x: OverflowMode::Visible,
            overflow_y: OverflowMode::Visible,
            position: PositionMode::Static,
            inset: Edges::all(CssSize::Auto),
            z_index: 0,
            opacity: 1.0,
            visibility: VisibilityMode::Visible,
        }
    }
}

impl ComputedStyle {
    /// Creates an initial style inheriting CSS inherited properties from `parent`.
    pub fn inherit_from(parent: &ComputedStyle) -> Self {
        Self {
            color: parent.color,
            font_size: parent.font_size,
            font_weight: parent.font_weight,
            italic: parent.italic,
            monospace: parent.monospace,
            line_height: parent.line_height,
            text_align: parent.text_align,
            underline: parent.underline,
            white_space: parent.white_space,
            visibility: parent.visibility,
            ..Self::default()
        }
    }

    /// Estimates extra heap bytes allocated by grid track vectors on this style.
    pub fn heap_memory_bytes(&self) -> usize {
        (self.grid_template_columns.capacity() + self.grid_template_rows.capacity())
            * std::mem::size_of::<GridTrackDef>()
    }

    /// Shrinks internal track vectors to fit.
    pub fn shrink_to_fit(&mut self) {
        self.grid_template_columns.shrink_to_fit();
        self.grid_template_rows.shrink_to_fit();
    }
}

// ============================================================================
// Built-In Mobile User-Agent Stylesheet
// ============================================================================

const UA_MOBILE_CSS: &str = r#"
head, title, style, script, meta, link, noscript, template, source, param { display: none; }
html { display: block; font-size: 16px; line-height: 1.5; color: #202124; background-color: #ffffff; }
body { display: block; margin: 8px; padding: 0; }
div, section, article, main, header, footer, nav, aside, figure, figcaption, form, fieldset, details, summary, address, dl, dt, dd, center { display: block; }
h1 { display: block; font-size: 28px; font-weight: 700; line-height: 1.25; margin: 16px 0 10px 0; }
h2 { display: block; font-size: 22px; font-weight: 700; line-height: 1.3; margin: 14px 0 8px 0; }
h3 { display: block; font-size: 18px; font-weight: 700; line-height: 1.35; margin: 12px 0 6px 0; }
h4 { display: block; font-size: 16px; font-weight: 700; line-height: 1.4; margin: 10px 0 6px 0; }
h5 { display: block; font-size: 14px; font-weight: 700; line-height: 1.4; margin: 8px 0 4px 0; }
h6 { display: block; font-size: 13px; font-weight: 700; line-height: 1.4; margin: 8px 0 4px 0; }
p { display: block; margin: 8px 0; }
a { display: inline; color: #1a73e8; text-decoration: underline; }
strong, b { font-weight: 700; }
em, i { font-style: italic; }
small { font-size: 13px; }
ul, ol { display: block; margin: 8px 0; padding: 0 0 0 20px; }
li { display: block; margin: 4px 0; }
code { display: inline; font-family: monospace; font-size: 14px; background-color: #f1f3f4; padding: 1px 4px; border-radius: 3px; }
pre { display: block; font-family: monospace; font-size: 13px; line-height: 1.45; background-color: #f1f3f4; padding: 10px; border-radius: 6px; margin: 10px 0; white-space: pre-wrap; overflow: hidden; }
blockquote { display: block; margin: 10px 0; padding: 6px 12px; border-left: 3px solid #dadce0; color: #5f6368; }
hr { display: block; height: 1px; background-color: #dadce0; margin: 12px 0; }
table { display: block; width: 100%; margin: 10px 0; }
thead, tbody, tfoot { display: block; width: 100%; }
tr { display: flex; flex-direction: row; width: 100%; }
th, td { display: block; flex-grow: 1; flex-basis: 0; padding: 6px 8px; border: 1px solid #dadce0; }
th { font-weight: 700; background-color: #f8f9fa; }
input, textarea, select { display: inline-block; padding: 8px 10px; border: 1px solid #dadce0; border-radius: 6px; background-color: #ffffff; color: #202124; font-size: 15px; min-height: 36px; }
input[type="hidden"] { display: none; }
button { display: inline-block; padding: 8px 14px; border: 1px solid #dadce0; border-radius: 6px; background-color: #f1f3f4; color: #202124; font-size: 15px; font-weight: 600; text-align: center; }
img { display: inline-block; max-width: 100%; }
video { display: block; width: 100%; aspect-ratio: 16 / 9; background-color: #0f0f0f; border-radius: 8px; }
audio { display: block; width: 100%; min-height: 44px; background-color: #181818; border-radius: 8px; }
template { display: none; }
br { display: block; }
"#;

static UA_STYLESHEET: OnceLock<Stylesheet> = OnceLock::new();

/// Returns the cached built-in mobile User-Agent stylesheet.
pub fn user_agent_stylesheet() -> &'static Stylesheet {
    UA_STYLESHEET.get_or_init(|| {
        let mut sheet = parse_stylesheet(UA_MOBILE_CSS);
        sheet.shrink_to_fit();
        sheet
    })
}

/// Returns resident bytes of the cached User-Agent stylesheet without forcing initialization.
pub(crate) fn ua_stylesheet_memory_bytes() -> usize {
    UA_STYLESHEET
        .get()
        .map_or(0, Stylesheet::estimated_memory_bytes)
}

// ============================================================================
// Cascade & Style Engine
// ============================================================================

/// Flat computed style table indexed directly by `NodeId.index()`.
#[derive(Debug, Clone)]
pub struct StyleTree {
    pub styles: Vec<ComputedStyle>,
}

impl StyleTree {
    #[inline]
    pub fn get(&self, id: NodeId) -> &ComputedStyle {
        &self.styles[id.index()]
    }

    /// Estimates heap + inline RAM usage of this `StyleTree` in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        let mut total = std::mem::size_of::<Self>()
            + self.styles.capacity() * std::mem::size_of::<ComputedStyle>();
        for style in &self.styles {
            total += style.heap_memory_bytes();
        }
        total
    }

    /// Shrinks the computed style table and per-node grid track vectors to fit.
    pub fn shrink_to_fit(&mut self) {
        self.styles.shrink_to_fit();
        for style in &mut self.styles {
            style.shrink_to_fit();
        }
    }
}

impl Stylesheet {
    /// Estimates heap + inline RAM usage of this parsed stylesheet in bytes.
    pub fn estimated_memory_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + estimate_css_rules_bytes(&self.rules)
    }

    /// Shrinks rule, selector, and declaration vectors to fit.
    pub fn shrink_to_fit(&mut self) {
        shrink_css_rules(&mut self.rules);
    }
}

fn estimate_css_rules_bytes(rules: &[CssRule]) -> usize {
    let mut total = std::mem::size_of_val(rules);
    for rule in rules {
        match rule {
            CssRule::Style(sr) => {
                total += sr.selectors.capacity() * std::mem::size_of::<ComplexSelector>();
                for sel in &sr.selectors {
                    total += sel.parts.capacity() * std::mem::size_of::<CompoundSelector>();
                    total += sel.combinators.capacity() * std::mem::size_of::<Combinator>();
                    for part in &sel.parts {
                        total += part.tag.as_ref().map_or(0, String::capacity);
                        total += part.id.as_ref().map_or(0, String::capacity);
                        total += part.classes.capacity() * std::mem::size_of::<String>();
                        for c in &part.classes {
                            total += c.capacity();
                        }
                        total += part.attrs.capacity() * std::mem::size_of::<AttrSelector>();
                        for a in &part.attrs {
                            total += a.name.capacity() + a.value.as_ref().map_or(0, String::capacity);
                        }
                        total += part.pseudos.capacity() * std::mem::size_of::<PseudoClass>();
                    }
                }
                total += sr.declarations.capacity() * std::mem::size_of::<Declaration>();
                for decl in &sr.declarations {
                    total += decl.name.capacity() + decl.value.capacity();
                }
            }
            CssRule::Media { queries, rules } => {
                total += queries.capacity() * std::mem::size_of::<MediaQuery>();
                for q in queries {
                    total += q.media_type.as_ref().map_or(0, String::capacity);
                    total += q.features.capacity() * std::mem::size_of::<MediaFeature>();
                }
                total += estimate_css_rules_bytes(rules);
            }
        }
    }
    total
}

fn shrink_css_rules(rules: &mut Vec<CssRule>) {
    rules.shrink_to_fit();
    for rule in rules.iter_mut() {
        match rule {
            CssRule::Style(sr) => {
                sr.selectors.shrink_to_fit();
                for sel in &mut sr.selectors {
                    sel.parts.shrink_to_fit();
                    sel.combinators.shrink_to_fit();
                }
                sr.declarations.shrink_to_fit();
                for decl in &mut sr.declarations {
                    decl.name.shrink_to_fit();
                    decl.value.shrink_to_fit();
                }
            }
            CssRule::Media { queries, rules } => {
                queries.shrink_to_fit();
                shrink_css_rules(rules);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OriginRank {
    UserAgent = 0,
    Author = 1,
    Inline = 2,
    UserAgentImportant = 3,
    AuthorImportant = 4,
    InlineImportant = 5,
}

struct FlattenedRule<'a> {
    selector: &'a ComplexSelector,
    declarations: &'a [Declaration],
    is_author: bool,
    order: u32,
}

/// CSS style cascade engine evaluating UA + author stylesheets, `@media`, custom properties,
/// specificity, inheritance, and inline `style="..."` attributes into a flat [`StyleTree`].
pub struct StyleEngine;

impl StyleEngine {
    /// Computes styles for every node in `dom` under the given `author_stylesheets` and `media`.
    pub fn compute_styles(
        dom: &ArenaDom,
        author_stylesheets: &[Stylesheet],
        media: MediaContext,
    ) -> StyleTree {
        let mut flat_rules: Vec<FlattenedRule<'_>> = Vec::with_capacity(256);
        let mut order = 0u32;

        flatten_rules(&user_agent_stylesheet().rules, &media, false, &mut order, &mut flat_rules);
        for sheet in author_stylesheets {
            flatten_rules(&sheet.rules, &media, true, &mut order, &mut flat_rules);
        }

        // Partition rules by tag/class/id or universal? Simple tag bucket accelerates matching 5-10x!
        let mut by_tag: AHashMap<&str, Vec<usize>> = AHashMap::new();
        let mut universal_rules: Vec<usize> = Vec::new();
        for (idx, rule) in flat_rules.iter().enumerate() {
            if let Some(last) = rule.selector.parts.last() {
                if let Some(ref tag) = last.tag {
                    by_tag.entry(tag.as_str()).or_default().push(idx);
                } else {
                    universal_rules.push(idx);
                }
            }
        }

        let mut styles = vec![ComputedStyle::default(); dom.node_count()];
        let root_vars: AHashMap<String, String> = AHashMap::new();
        let root_style = ComputedStyle {
            display: DisplayMode::Block,
            ..ComputedStyle::default()
        };

        let doc = dom.document();
        styles[doc.index()] = root_style.clone();

        let mut root_font_size = 16.0f32;
        if let Some(html_id) = dom.html_element() {
            // Pre-compute root font size if html specifies one.
            let html_decls = collect_matched_decls(
                dom,
                html_id,
                &flat_rules,
                &by_tag,
                &universal_rules,
            );
            let mut vars = root_vars.clone();
            apply_custom_props(&html_decls, &mut vars);
            for d in &html_decls {
                if d.name == "font-size" {
                    let resolved = resolve_css_vars(&d.value, &vars, 0);
                    if let Some(px) = parse_font_size(&resolved, 16.0, 16.0, media.viewport) {
                        root_font_size = px;
                    }
                }
            }
        }

        for child in dom.children(doc) {
            style_subtree(
                dom,
                child,
                &root_style,
                &root_vars,
                root_font_size,
                media,
                &flat_rules,
                &by_tag,
                &universal_rules,
                &mut styles,
            );
        }

        StyleTree { styles }
    }
}

fn flatten_rules<'a>(
    rules: &'a [CssRule],
    media: &MediaContext,
    is_author: bool,
    order: &mut u32,
    out: &mut Vec<FlattenedRule<'a>>,
) {
    for rule in rules {
        match rule {
            CssRule::Style(sr) => {
                let current_order = *order;
                *order += 1;
                for sel in &sr.selectors {
                    out.push(FlattenedRule {
                        selector: sel,
                        declarations: &sr.declarations,
                        is_author,
                        order: current_order,
                    });
                }
            }
            CssRule::Media { queries, rules: sub } => {
                if queries.iter().any(|q| q.matches(media)) {
                    flatten_rules(sub, media, is_author, order, out);
                }
            }
        }
    }
}

struct WinningDecl {
    name: String,
    value: String,
    priority: (OriginRank, Specificity, u32),
}

fn collect_matched_decls(
    dom: &ArenaDom,
    node: NodeId,
    flat_rules: &[FlattenedRule<'_>],
    by_tag: &AHashMap<&str, Vec<usize>>,
    universal_rules: &[usize],
) -> Vec<Declaration> {
    let Some(el) = dom.node(node).as_element() else {
        return Vec::new();
    };
    let mut winners: AHashMap<String, WinningDecl> = AHashMap::new();

    let mut apply_rule = |rule: &FlattenedRule<'_>| {
        if !matches_complex(dom, node, rule.selector) {
            return;
        }
        for decl in rule.declarations {
            let origin = match (rule.is_author, decl.important) {
                (false, false) => OriginRank::UserAgent,
                (true, false) => OriginRank::Author,
                (false, true) => OriginRank::UserAgentImportant,
                (true, true) => OriginRank::AuthorImportant,
            };
            let prio = (origin, rule.selector.specificity, rule.order);
            let replace = winners
                .get(&decl.name)
                .is_none_or(|cur| prio >= cur.priority);
            if replace {
                winners.insert(
                    decl.name.clone(),
                    WinningDecl {
                        name: decl.name.clone(),
                        value: decl.value.clone(),
                        priority: prio,
                    },
                );
            }
        }
    };

    if let Some(indices) = by_tag.get(el.tag_name()) {
        for &idx in indices {
            apply_rule(&flat_rules[idx]);
        }
    }
    for &idx in universal_rules {
        apply_rule(&flat_rules[idx]);
    }

    // Inline style="..." attribute declarations.
    if let Some(inline_css) = el.get_attr("style") {
        let inline_decls = parse_inline_declarations(inline_css);
        for (i, decl) in inline_decls.into_iter().enumerate() {
            let origin = if decl.important {
                OriginRank::InlineImportant
            } else {
                OriginRank::Inline
            };
            let prio = (origin, Specificity(u32::MAX, 0, 0), i as u32);
            let replace = winners
                .get(&decl.name)
                .is_none_or(|cur| prio >= cur.priority);
            if replace {
                winners.insert(
                    decl.name.clone(),
                    WinningDecl {
                        name: decl.name,
                        value: decl.value,
                        priority: prio,
                    },
                );
            }
        }
    }

    // Sort so shorthands apply before longhands of equal or higher priority, and deterministically.
    let mut list: Vec<WinningDecl> = winners.into_values().collect();
    list.sort_by(|a, b| {
        is_longhand_rank(&a.name)
            .cmp(&is_longhand_rank(&b.name))
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.name.cmp(&b.name))
    });
    list.into_iter()
        .map(|w| Declaration {
            name: w.name,
            value: w.value,
            important: matches!(
                w.priority.0,
                OriginRank::UserAgentImportant
                    | OriginRank::AuthorImportant
                    | OriginRank::InlineImportant
            ),
        })
        .collect()
}

/// Ensures shorthand properties (`margin`, `padding`, `border`, `flex`, `gap`, `background`)
/// are applied before specific longhands (`margin-top`, `background-color`, etc.) when both win.
fn is_longhand_rank(prop: &str) -> u8 {
    match prop {
        "margin" | "padding" | "border" | "border-width" | "border-color" | "flex" | "gap"
        | "background" | "overflow" | "font" => 0,
        _ => 1,
    }
}

fn apply_custom_props(decls: &[Declaration], vars: &mut AHashMap<String, String>) {
    for d in decls {
        if d.name.starts_with("--") {
            let resolved = resolve_css_vars(&d.value, vars, 0);
            vars.insert(d.name.clone(), resolved);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn style_subtree(
    dom: &ArenaDom,
    node: NodeId,
    parent_style: &ComputedStyle,
    parent_vars: &AHashMap<String, String>,
    root_font_size: f32,
    media: MediaContext,
    flat_rules: &[FlattenedRule<'_>],
    by_tag: &AHashMap<&str, Vec<usize>>,
    universal_rules: &[usize],
    out: &mut [ComputedStyle],
) {
    let mut style = ComputedStyle::inherit_from(parent_style);
    let mut local_vars_owned: Option<AHashMap<String, String>> = None;

    if let Some(el) = dom.node(node).as_element() {
        let decls = collect_matched_decls(dom, node, flat_rules, by_tag, universal_rules);
        let has_custom = decls.iter().any(|d| d.name.starts_with("--"));
        let active_vars: &AHashMap<String, String> = if has_custom {
            let mut cloned = parent_vars.clone();
            apply_custom_props(&decls, &mut cloned);
            local_vars_owned = Some(cloned);
            local_vars_owned.as_ref().unwrap()
        } else {
            parent_vars
        };

        // Pass 1: resolve `font-size` and `color` first so `em` and `currentcolor` are exact.
        let mut explicit_line_height = false;
        for d in &decls {
            if d.name == "font-size" {
                let v = resolve_css_vars(&d.value, active_vars, 0);
                if let Some(px) = parse_font_size(&v, parent_style.font_size, root_font_size, media.viewport) {
                    style.font_size = px;
                    style.line_height = (px * 1.45).round();
                }
            } else if d.name == "color" {
                let v = resolve_css_vars(&d.value, active_vars, 0);
                if let Some(c) = parse_color(&v, parent_style.color) {
                    style.color = c;
                }
            }
        }

        // Pass 2: apply all declarations.
        let ctx = ValueCtx {
            font_size: style.font_size,
            root_font_size,
            viewport: media.viewport,
            current_color: style.color,
        };
        for d in &decls {
            if d.name.starts_with("--") || d.name == "font-size" || d.name == "color" {
                continue;
            }
            if d.name == "line-height" {
                explicit_line_height = true;
            }
            let val = resolve_css_vars(&d.value, active_vars, 0);
            apply_declaration(&mut style, &d.name, &val, parent_style, ctx);
        }

        // Handle HTML presentational width/height attributes on `<img>` when CSS leaves auto.
        if el.tag_name() == "img" {
            if matches!(style.width, CssSize::Auto) {
                if let Some(w) = el
                    .get_attr("width")
                    .and_then(|s| s.trim().trim_end_matches("px").parse::<f32>().ok())
                {
                    style.width = CssSize::Px(w);
                }
            }
            if matches!(style.height, CssSize::Auto) {
                if let Some(h) = el
                    .get_attr("height")
                    .and_then(|s| s.trim().trim_end_matches("px").parse::<f32>().ok())
                {
                    style.height = CssSize::Px(h);
                }
            }
        }
        let _ = explicit_line_height;
    } else if matches!(dom.node(node).kind, NodeKind::Text(_)) {
        style.display = DisplayMode::Inline;
    } else if matches!(dom.node(node).kind, NodeKind::DocumentFragment)
        && dom.shadow_host(node).is_some()
    {
        style.display = DisplayMode::Block;
    } else {
        style.display = DisplayMode::None;
    }

    out[node.index()] = style.clone();

    if style.display == DisplayMode::None {
        return;
    }

    let child_vars = local_vars_owned.as_ref().unwrap_or(parent_vars);

    // If this element hosts an attached ShadowRoot, compute encapsulated styles for
    // the shadow tree (UA rules + any <style> blocks inside the shadow root).
    if let Some(sr) = dom.shadow_root(node) {
        let shadow_css_blocks = dom.extract_shadow_stylesheets(sr);
        let shadow_sheets: Vec<Stylesheet> = shadow_css_blocks
            .iter()
            .map(|css| parse_stylesheet(css))
            .collect();
        let mut sr_flat: Vec<FlattenedRule<'_>> = Vec::with_capacity(64);
        let mut sr_order = 0u32;
        flatten_rules(
            &user_agent_stylesheet().rules,
            &media,
            false,
            &mut sr_order,
            &mut sr_flat,
        );
        for sheet in &shadow_sheets {
            flatten_rules(&sheet.rules, &media, true, &mut sr_order, &mut sr_flat);
        }
        let mut sr_by_tag: AHashMap<&str, Vec<usize>> = AHashMap::new();
        let mut sr_universal: Vec<usize> = Vec::new();
        for (idx, rule) in sr_flat.iter().enumerate() {
            if let Some(last) = rule.selector.parts.last() {
                if let Some(ref tag) = last.tag {
                    sr_by_tag.entry(tag.as_str()).or_default().push(idx);
                } else {
                    sr_universal.push(idx);
                }
            }
        }
        style_subtree(
            dom,
            sr,
            &style,
            child_vars,
            root_font_size,
            media,
            &sr_flat,
            &sr_by_tag,
            &sr_universal,
            out,
        );
    }

    for child in dom.children(node) {
        style_subtree(
            dom,
            child,
            &style,
            child_vars,
            root_font_size,
            media,
            flat_rules,
            by_tag,
            universal_rules,
            out,
        );
    }
}

/// Expands CSS `var(--name)` and `var(--name, fallback)` expressions with cycle protection.
pub fn resolve_css_vars(raw: &str, vars: &AHashMap<String, String>, depth: u8) -> String {
    if depth >= 8 || !raw.contains("var(") {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    let bytes = raw.as_bytes();
    while i < bytes.len() {
        if raw[i..].starts_with("var(") {
            let start = i + 4;
            let mut j = start;
            let mut paren = 1i32;
            while j < bytes.len() && paren > 0 {
                match bytes[j] {
                    b'(' => paren += 1,
                    b')' => paren -= 1,
                    _ => {}
                }
                if paren > 0 {
                    j += 1;
                }
            }
            let inner = &raw[start..j];
            let (var_name, fallback) = split_first_top_level_comma(inner);
            let var_name = var_name.trim();
            if let Some(val) = vars.get(var_name) {
                let expanded = resolve_css_vars(val, vars, depth + 1);
                out.push_str(&expanded);
            } else if let Some(fb) = fallback {
                let expanded = resolve_css_vars(fb.trim(), vars, depth + 1);
                out.push_str(&expanded);
            }
            i = if j < bytes.len() { j + 1 } else { j };
        } else {
            let ch = raw[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn split_first_top_level_comma(s: &str) -> (&str, Option<&str>) {
    let mut depth = 0i32;
    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ',' if depth == 0 => return (&s[..idx], Some(&s[idx + 1..])),
            _ => {}
        }
    }
    (s, None)
}

#[derive(Clone, Copy)]
struct ValueCtx {
    font_size: f32,
    root_font_size: f32,
    viewport: Viewport,
    current_color: Color,
}

fn apply_declaration(
    style: &mut ComputedStyle,
    name: &str,
    raw_val: &str,
    parent: &ComputedStyle,
    ctx: ValueCtx,
) {
    let val = raw_val.trim();
    if val.eq_ignore_ascii_case("inherit") {
        match name {
            "color" => style.color = parent.color,
            "font-size" => style.font_size = parent.font_size,
            "font-weight" => style.font_weight = parent.font_weight,
            "line-height" => style.line_height = parent.line_height,
            "text-align" => style.text_align = parent.text_align,
            "visibility" => style.visibility = parent.visibility,
            _ => {}
        }
        return;
    }

    match name {
        "display" => {
            style.display = match val.to_ascii_lowercase().as_str() {
                "none" => DisplayMode::None,
                "block" | "list-item" | "table" | "table-row-group" | "table-header-group"
                | "table-footer-group" | "table-cell" => DisplayMode::Block,
                "inline" => DisplayMode::Inline,
                "inline-block" => DisplayMode::InlineBlock,
                "flex" | "inline-flex" | "table-row" => DisplayMode::Flex,
                "grid" | "inline-grid" => DisplayMode::Grid,
                _ => style.display,
            };
        }
        "flex-direction" => {
            style.flex_direction = match val.to_ascii_lowercase().as_str() {
                "row" => FlexDir::Row,
                "row-reverse" => FlexDir::RowReverse,
                "column" => FlexDir::Column,
                "column-reverse" => FlexDir::ColumnReverse,
                _ => style.flex_direction,
            };
        }
        "flex-wrap" => {
            style.flex_wrap = match val.to_ascii_lowercase().as_str() {
                "nowrap" => FlexWrapMode::NoWrap,
                "wrap" => FlexWrapMode::Wrap,
                "wrap-reverse" => FlexWrapMode::WrapReverse,
                _ => style.flex_wrap,
            };
        }
        "justify-content" => {
            style.justify_content = match val.to_ascii_lowercase().as_str() {
                "flex-start" | "start" | "left" => Some(JustifyMode::Start),
                "flex-end" | "end" | "right" => Some(JustifyMode::End),
                "center" => Some(JustifyMode::Center),
                "space-between" => Some(JustifyMode::SpaceBetween),
                "space-around" => Some(JustifyMode::SpaceAround),
                "space-evenly" => Some(JustifyMode::SpaceEvenly),
                _ => style.justify_content,
            };
        }
        "align-items" => {
            style.align_items = parse_align_mode(val).or(style.align_items);
        }
        "align-self" => {
            style.align_self = if val.eq_ignore_ascii_case("auto") {
                None
            } else {
                parse_align_mode(val).or(style.align_self)
            };
        }
        "flex-grow" => {
            if let Ok(v) = val.parse::<f32>() {
                style.flex_grow = v.max(0.0);
            }
        }
        "flex-shrink" => {
            if let Ok(v) = val.parse::<f32>() {
                style.flex_shrink = v.max(0.0);
            }
        }
        "flex-basis" => {
            if let Some(sz) = parse_size(val, ctx) {
                style.flex_basis = sz;
            }
        }
        "flex" => apply_flex_shorthand(style, val, ctx),
        "gap" => {
            let parts: Vec<&str> = val.split_ascii_whitespace().collect();
            if let Some(first) = parts.first().and_then(|s| parse_length_px(s, ctx)) {
                style.row_gap = first.max(0.0);
                style.column_gap = parts
                    .get(1)
                    .and_then(|s| parse_length_px(s, ctx))
                    .unwrap_or(first)
                    .max(0.0);
            }
        }
        "row-gap" => {
            if let Some(px) = parse_length_px(val, ctx) {
                style.row_gap = px.max(0.0);
            }
        }
        "column-gap" => {
            if let Some(px) = parse_length_px(val, ctx) {
                style.column_gap = px.max(0.0);
            }
        }
        "grid-template-columns" => {
            style.grid_template_columns = parse_grid_template(val, ctx);
        }
        "grid-template-rows" => {
            style.grid_template_rows = parse_grid_template(val, ctx);
        }
        "grid-column" => {
            style.grid_column_span = parse_grid_span(val);
        }
        "grid-row" => {
            style.grid_row_span = parse_grid_span(val);
        }
        "width" => {
            if let Some(sz) = parse_size(val, ctx) {
                style.width = sz;
            }
        }
        "height" => {
            if let Some(sz) = parse_size(val, ctx) {
                style.height = sz;
            }
        }
        "min-width" => {
            if let Some(sz) = parse_size(val, ctx) {
                style.min_width = sz;
            }
        }
        "min-height" => {
            if let Some(sz) = parse_size(val, ctx) {
                style.min_height = sz;
            }
        }
        "max-width" => {
            if val.eq_ignore_ascii_case("none") {
                style.max_width = CssSize::Auto;
            } else if let Some(sz) = parse_size(val, ctx) {
                style.max_width = sz;
            }
        }
        "max-height" => {
            if val.eq_ignore_ascii_case("none") {
                style.max_height = CssSize::Auto;
            } else if let Some(sz) = parse_size(val, ctx) {
                style.max_height = sz;
            }
        }
        "aspect-ratio" => {
            if val.eq_ignore_ascii_case("auto") {
                style.aspect_ratio = None;
            } else if let Some(r) = parse_aspect_ratio(val) {
                style.aspect_ratio = Some(r);
            }
        }
        "box-sizing" => {
            style.box_sizing = match val.to_ascii_lowercase().as_str() {
                "content-box" => BoxSizingMode::ContentBox,
                _ => BoxSizingMode::BorderBox,
            };
        }
        "margin" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_size(t, ctx))
                .collect();
            if let Some(edges) = expand_4_sides(&parts) {
                style.margin = edges;
            }
        }
        "margin-top" | "margin-block-start" => {
            if let Some(v) = parse_size(val, ctx) {
                style.margin.top = v;
            }
        }
        "margin-right" | "margin-inline-end" => {
            if let Some(v) = parse_size(val, ctx) {
                style.margin.right = v;
            }
        }
        "margin-bottom" | "margin-block-end" => {
            if let Some(v) = parse_size(val, ctx) {
                style.margin.bottom = v;
            }
        }
        "margin-left" | "margin-inline-start" => {
            if let Some(v) = parse_size(val, ctx) {
                style.margin.left = v;
            }
        }
        "margin-inline" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_size(t, ctx))
                .collect();
            if let Some(&first) = parts.first() {
                style.margin.left = first;
                style.margin.right = parts.get(1).copied().unwrap_or(first);
            }
        }
        "margin-block" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_size(t, ctx))
                .collect();
            if let Some(&first) = parts.first() {
                style.margin.top = first;
                style.margin.bottom = parts.get(1).copied().unwrap_or(first);
            }
        }
        "padding" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_padding_size(t, ctx))
                .collect();
            if let Some(edges) = expand_4_sides(&parts) {
                style.padding = edges;
            }
        }
        "padding-top" | "padding-block-start" => {
            if let Some(v) = parse_padding_size(val, ctx) {
                style.padding.top = v;
            }
        }
        "padding-right" | "padding-inline-end" => {
            if let Some(v) = parse_padding_size(val, ctx) {
                style.padding.right = v;
            }
        }
        "padding-bottom" | "padding-block-end" => {
            if let Some(v) = parse_padding_size(val, ctx) {
                style.padding.bottom = v;
            }
        }
        "padding-left" | "padding-inline-start" => {
            if let Some(v) = parse_padding_size(val, ctx) {
                style.padding.left = v;
            }
        }
        "padding-inline" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_padding_size(t, ctx))
                .collect();
            if let Some(&first) = parts.first() {
                style.padding.left = first;
                style.padding.right = parts.get(1).copied().unwrap_or(first);
            }
        }
        "padding-block" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_padding_size(t, ctx))
                .collect();
            if let Some(&first) = parts.first() {
                style.padding.top = first;
                style.padding.bottom = parts.get(1).copied().unwrap_or(first);
            }
        }
        "border" => {
            let (w, c) = parse_border_shorthand(val, ctx);
            style.border_width = Edges::all(w);
            if let Some(col) = c {
                style.border_color = Edges::all(col);
            }
        }
        "border-top" => {
            let (w, c) = parse_border_shorthand(val, ctx);
            style.border_width.top = w;
            if let Some(col) = c {
                style.border_color.top = col;
            }
        }
        "border-right" => {
            let (w, c) = parse_border_shorthand(val, ctx);
            style.border_width.right = w;
            if let Some(col) = c {
                style.border_color.right = col;
            }
        }
        "border-bottom" => {
            let (w, c) = parse_border_shorthand(val, ctx);
            style.border_width.bottom = w;
            if let Some(col) = c {
                style.border_color.bottom = col;
            }
        }
        "border-left" => {
            let (w, c) = parse_border_shorthand(val, ctx);
            style.border_width.left = w;
            if let Some(col) = c {
                style.border_color.left = col;
            }
        }
        "border-width" => {
            let parts: Vec<f32> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_border_width_token(t, ctx))
                .collect();
            if let Some(edges) = expand_4_sides(&parts) {
                style.border_width = edges;
            }
        }
        "border-color" => {
            if let Some(c) = parse_color(val, ctx.current_color) {
                style.border_color = Edges::all(c);
            }
        }
        "border-style" => {
            if val.eq_ignore_ascii_case("none") || val.eq_ignore_ascii_case("hidden") {
                style.border_width = Edges::all(0.0);
            }
        }
        "border-radius" => {
            let main = val.split('/').next().unwrap_or(val);
            let parts: Vec<f32> = main
                .split_ascii_whitespace()
                .filter_map(|t| parse_length_px(t, ctx).map(|v| v.max(0.0)))
                .collect();
            match parts.as_slice() {
                [a] => style.border_radius = [*a; 4],
                [a, b] => style.border_radius = [*a, *b, *a, *b],
                [a, b, c] => style.border_radius = [*a, *b, *c, *b],
                [a, b, c, d, ..] => style.border_radius = [*a, *b, *c, *d],
                [] => {}
            }
        }
        "background-color" => {
            if let Some(c) = parse_color(val, ctx.current_color) {
                style.background_color = c;
            }
        }
        "background" => {
            if let Some(c) = parse_background_color(val, ctx.current_color) {
                style.background_color = c;
            }
        }
        "font-weight" => {
            let lower = val.to_ascii_lowercase();
            style.font_weight = match lower.as_str() {
                "normal" => 400,
                "bold" => 700,
                "bolder" => (parent.font_weight + 200).min(900),
                "lighter" => parent.font_weight.saturating_sub(200).max(100),
                _ => lower
                    .parse::<u16>()
                    .map(|w| w.clamp(100, 900))
                    .unwrap_or(style.font_weight),
            };
        }
        "font-style" => {
            let lower = val.to_ascii_lowercase();
            style.italic = matches!(lower.as_str(), "italic" | "oblique");
        }
        "font-family" => {
            let lower = val.to_ascii_lowercase();
            style.monospace = lower.contains("monospace")
                || lower.contains("courier")
                || lower.contains("consolas")
                || lower.contains("menlo")
                || lower.contains("fira code")
                || lower.contains("jetbrains mono");
        }
        "line-height" => {
            if val.eq_ignore_ascii_case("normal") {
                style.line_height = (style.font_size * 1.45).round();
            } else if let Ok(mult) = val.parse::<f32>() {
                if mult > 0.0 {
                    style.line_height = (style.font_size * mult).max(style.font_size);
                }
            } else if let Some(pct) = val.strip_suffix('%').and_then(|n| n.trim().parse::<f32>().ok())
            {
                style.line_height = (style.font_size * pct / 100.0).max(style.font_size * 0.8);
            } else if let Some(px) = parse_length_px(val, ctx) {
                if px > 0.0 {
                    style.line_height = px;
                }
            }
        }
        "text-align" => {
            style.text_align = match val.to_ascii_lowercase().as_str() {
                "left" | "start" => CssTextAlign::Left,
                "center" => CssTextAlign::Center,
                "right" | "end" => CssTextAlign::Right,
                "justify" => CssTextAlign::Justify,
                _ => style.text_align,
            };
        }
        "text-decoration" | "text-decoration-line" => {
            let lower = val.to_ascii_lowercase();
            if lower.contains("none") {
                style.underline = false;
            } else if lower.contains("underline") {
                style.underline = true;
            }
        }
        "white-space" => {
            style.white_space = match val.to_ascii_lowercase().as_str() {
                "nowrap" => WhiteSpaceMode::NoWrap,
                "pre" => WhiteSpaceMode::Pre,
                "pre-wrap" | "pre-line" => WhiteSpaceMode::PreWrap,
                _ => WhiteSpaceMode::Normal,
            };
        }
        "overflow" => {
            let parts: Vec<&str> = val.split_ascii_whitespace().collect();
            if let Some(m) = parts.first().and_then(|s| parse_overflow(s)) {
                style.overflow_x = m;
                style.overflow_y = parts
                    .get(1)
                    .and_then(|s| parse_overflow(s))
                    .unwrap_or(m);
            }
        }
        "overflow-x" => {
            if let Some(m) = parse_overflow(val) {
                style.overflow_x = m;
            }
        }
        "overflow-y" => {
            if let Some(m) = parse_overflow(val) {
                style.overflow_y = m;
            }
        }
        "position" => {
            style.position = match val.to_ascii_lowercase().as_str() {
                "static" => PositionMode::Static,
                "relative" | "sticky" => PositionMode::Relative,
                "absolute" => PositionMode::Absolute,
                "fixed" => PositionMode::Fixed,
                _ => style.position,
            };
        }
        "top" => {
            if let Some(v) = parse_size(val, ctx) {
                style.inset.top = v;
            }
        }
        "right" => {
            if let Some(v) = parse_size(val, ctx) {
                style.inset.right = v;
            }
        }
        "bottom" => {
            if let Some(v) = parse_size(val, ctx) {
                style.inset.bottom = v;
            }
        }
        "left" => {
            if let Some(v) = parse_size(val, ctx) {
                style.inset.left = v;
            }
        }
        "z-index" => {
            if let Ok(z) = val.parse::<i32>() {
                style.z_index = z;
            }
        }
        "opacity" => {
            if let Ok(op) = val.parse::<f32>() {
                style.opacity = op.clamp(0.0, 1.0);
            }
        }
        "inset" => {
            let parts: Vec<CssSize> = val
                .split_ascii_whitespace()
                .filter_map(|t| parse_size(t, ctx))
                .collect();
            if let Some(edges) = expand_4_sides(&parts) {
                style.inset = edges;
            }
        }
        "mask-image" | "-webkit-mask-image" | "mask" | "-webkit-mask" => {
            let lower = val.to_ascii_lowercase();
            style.has_mask_image = !lower.trim().is_empty() && lower.trim() != "none";
        }
        "visibility" => {
            style.visibility = match val.to_ascii_lowercase().as_str() {
                "hidden" | "collapse" => VisibilityMode::Hidden,
                "visible" => VisibilityMode::Visible,
                _ => style.visibility,
            };
        }
        _ => {}
    }
}

fn parse_padding_size(val: &str, ctx: ValueCtx) -> Option<CssSize> {
    match parse_size(val, ctx)? {
        CssSize::Px(v) => Some(CssSize::Px(v.max(0.0))),
        CssSize::Percent(p) => Some(CssSize::Percent(p.max(0.0))),
        CssSize::Auto => None,
    }
}

fn parse_aspect_ratio(val: &str) -> Option<f32> {
    let trimmed = val.trim();
    if let Some((num_s, den_s)) = trimmed.split_once('/') {
        let num = num_s.trim().parse::<f32>().ok()?;
        let den = den_s.trim().parse::<f32>().ok()?;
        if num > 0.0 && den > 0.0 {
            return Some(num / den);
        }
        return None;
    }
    let ratio = trimmed.parse::<f32>().ok()?;
    (ratio > 0.0 && ratio.is_finite()).then_some(ratio)
}

fn parse_align_mode(val: &str) -> Option<AlignMode> {
    match val.to_ascii_lowercase().as_str() {
        "flex-start" | "start" => Some(AlignMode::Start),
        "flex-end" | "end" => Some(AlignMode::End),
        "center" => Some(AlignMode::Center),
        "stretch" => Some(AlignMode::Stretch),
        "baseline" => Some(AlignMode::Baseline),
        _ => None,
    }
}

fn parse_overflow(val: &str) -> Option<OverflowMode> {
    match val.to_ascii_lowercase().as_str() {
        "visible" => Some(OverflowMode::Visible),
        "hidden" | "clip" => Some(OverflowMode::Hidden),
        "scroll" => Some(OverflowMode::Scroll),
        "auto" => Some(OverflowMode::Auto),
        _ => None,
    }
}

fn apply_flex_shorthand(style: &mut ComputedStyle, val: &str, ctx: ValueCtx) {
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "none" => {
            style.flex_grow = 0.0;
            style.flex_shrink = 0.0;
            style.flex_basis = CssSize::Auto;
            return;
        }
        "auto" => {
            style.flex_grow = 1.0;
            style.flex_shrink = 1.0;
            style.flex_basis = CssSize::Auto;
            return;
        }
        "initial" => {
            style.flex_grow = 0.0;
            style.flex_shrink = 1.0;
            style.flex_basis = CssSize::Auto;
            return;
        }
        _ => {}
    }
    let parts: Vec<&str> = val.split_ascii_whitespace().collect();
    match parts.as_slice() {
        [one] => {
            if let Ok(grow) = one.parse::<f32>() {
                style.flex_grow = grow.max(0.0);
                style.flex_shrink = 1.0;
                style.flex_basis = CssSize::Px(0.0);
            } else if let Some(basis) = parse_size(one, ctx) {
                style.flex_grow = 1.0;
                style.flex_shrink = 1.0;
                style.flex_basis = basis;
            }
        }
        [a, b] => {
            if let Ok(grow) = a.parse::<f32>() {
                style.flex_grow = grow.max(0.0);
                if let Ok(shrink) = b.parse::<f32>() {
                    style.flex_shrink = shrink.max(0.0);
                    style.flex_basis = CssSize::Px(0.0);
                } else if let Some(basis) = parse_size(b, ctx) {
                    style.flex_basis = basis;
                }
            }
        }
        [a, b, c, ..] => {
            if let Ok(grow) = a.parse::<f32>() {
                style.flex_grow = grow.max(0.0);
            }
            if let Ok(shrink) = b.parse::<f32>() {
                style.flex_shrink = shrink.max(0.0);
            }
            if let Some(basis) = parse_size(c, ctx) {
                style.flex_basis = basis;
            }
        }
        [] => {}
    }
}

fn expand_4_sides<T: Copy>(vals: &[T]) -> Option<Edges<T>> {
    match vals {
        [a] => Some(Edges {
            top: *a,
            right: *a,
            bottom: *a,
            left: *a,
        }),
        [v, h] => Some(Edges {
            top: *v,
            right: *h,
            bottom: *v,
            left: *h,
        }),
        [t, h, b] => Some(Edges {
            top: *t,
            right: *h,
            bottom: *b,
            left: *h,
        }),
        [t, r, b, l, ..] => Some(Edges {
            top: *t,
            right: *r,
            bottom: *b,
            left: *l,
        }),
        [] => None,
    }
}

fn parse_border_shorthand(val: &str, ctx: ValueCtx) -> (f32, Option<Color>) {
    let lower = val.to_ascii_lowercase();
    if lower == "none" || lower == "0" {
        return (0.0, Some(Color::TRANSPARENT));
    }
    let mut width = 1.0f32;
    let mut has_none_style = false;
    let mut color: Option<Color> = None;

    for tok in split_css_tokens(val) {
        let t = tok.trim();
        let tl = t.to_ascii_lowercase();
        if tl == "none" || tl == "hidden" {
            has_none_style = true;
        } else if matches!(
            tl.as_str(),
            "solid" | "dashed" | "dotted" | "double" | "groove" | "ridge" | "inset" | "outset"
        ) {
            continue;
        } else if let Some(w) = parse_border_width_token(t, ctx) {
            width = w;
        } else if let Some(c) = parse_color(t, ctx.current_color) {
            color = Some(c);
        }
    }
    if has_none_style {
        (0.0, Some(Color::TRANSPARENT))
    } else {
        (width, color.or(Some(ctx.current_color)))
    }
}

fn parse_border_width_token(tok: &str, ctx: ValueCtx) -> Option<f32> {
    match tok.to_ascii_lowercase().as_str() {
        "thin" => Some(1.0),
        "medium" => Some(2.0),
        "thick" => Some(4.0),
        _ => parse_length_px(tok, ctx).map(|v| v.max(0.0)),
    }
}

fn split_css_tokens(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = None;
    let mut depth = 0i32;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => {
                if start.is_none() {
                    start = Some(i);
                }
                depth += 1;
            }
            ')' => depth = (depth - 1).max(0),
            c if c.is_ascii_whitespace() && depth == 0 => {
                if let Some(st) = start.take() {
                    out.push(&s[st..i]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(st) = start {
        out.push(&s[st..]);
    }
    out
}

fn parse_grid_template(val: &str, ctx: ValueCtx) -> Vec<GridTrackDef> {
    if val.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    split_css_tokens(val)
        .into_iter()
        .filter_map(|tok| parse_grid_track_token(tok, ctx))
        .collect()
}

fn parse_grid_track_token(tok: &str, ctx: ValueCtx) -> Option<GridTrackDef> {
    let t = tok.trim();
    let lower = t.to_ascii_lowercase();
    if lower == "auto" {
        return Some(GridTrackDef::Auto);
    }
    if let Some(inner) = strip_func(&lower, "repeat") {
        let (count_str, tracks_str) = split_first_top_level_comma(inner);
        let tracks = tracks_str
            .map(|ts| parse_grid_template(ts.trim(), ctx))
            .unwrap_or_default();
        if tracks.is_empty() {
            return None;
        }
        return match count_str.trim() {
            "auto-fit" => Some(GridTrackDef::RepeatAutoFit(tracks)),
            "auto-fill" => Some(GridTrackDef::RepeatAutoFill(tracks)),
            n => n
                .parse::<u16>()
                .ok()
                .filter(|&c| c > 0)
                .map(|c| GridTrackDef::RepeatCount(c, tracks)),
        };
    }
    if let Some(inner) = strip_func(&lower, "minmax") {
        let (min_s, max_s) = split_first_top_level_comma(inner);
        let min_t = parse_grid_track_token(min_s.trim(), ctx).unwrap_or(GridTrackDef::Px(0.0));
        let max_t = max_s
            .and_then(|s| parse_grid_track_token(s.trim(), ctx))
            .unwrap_or(GridTrackDef::Fr(1.0));
        return Some(GridTrackDef::MinMax(Box::new(min_t), Box::new(max_t)));
    }
    if let Some(n) = lower.strip_suffix("fr") {
        return n
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| GridTrackDef::Fr(v.max(0.0)));
    }
    if let Some(n) = lower.strip_suffix('%') {
        return n
            .trim()
            .parse::<f32>()
            .ok()
            .map(|v| GridTrackDef::Percent((v / 100.0).max(0.0)));
    }
    parse_length_px(&lower, ctx).map(|px| GridTrackDef::Px(px.max(0.0)))
}

fn parse_grid_span(val: &str) -> Option<u16> {
    let lower = val.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("span") {
        return rest.trim().parse::<u16>().ok().filter(|&n| n > 0);
    }
    if let Some((a, b)) = lower.split_once('/') {
        if let (Ok(s), Ok(e)) = (a.trim().parse::<i16>(), b.trim().parse::<i16>()) {
            if e > s {
                return Some((e - s) as u16);
            }
        }
    }
    None
}

fn strip_func<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(name)?.trim_start();
    rest.strip_prefix('(')?.strip_suffix(')')
}

fn parse_font_size(val: &str, parent_fs: f32, root_fs: f32, viewport: Viewport) -> Option<f32> {
    let lower = val.trim().to_ascii_lowercase();
    match lower.as_str() {
        "xx-small" => return Some(10.0),
        "x-small" => return Some(12.0),
        "small" => return Some(13.0),
        "medium" => return Some(16.0),
        "large" => return Some(18.0),
        "x-large" => return Some(24.0),
        "xx-large" => return Some(32.0),
        "smaller" => return Some((parent_fs * 0.85).max(8.0)),
        "larger" => return Some(parent_fs * 1.2),
        _ => {}
    }
    if let Some(pct) = lower.strip_suffix('%') {
        return pct
            .trim()
            .parse::<f32>()
            .ok()
            .map(|p| (parent_fs * p / 100.0).clamp(6.0, 200.0));
    }
    let ctx = ValueCtx {
        font_size: parent_fs,
        root_font_size: root_fs,
        viewport,
        current_color: Color::BLACK,
    };
    parse_length_px(&lower, ctx).map(|px| px.clamp(6.0, 200.0))
}

fn parse_size(val: &str, ctx: ValueCtx) -> Option<CssSize> {
    let lower = val.trim().to_ascii_lowercase();
    if lower == "auto" {
        return Some(CssSize::Auto);
    }
    if let Some(n) = lower.strip_suffix('%') {
        return n
            .trim()
            .parse::<f32>()
            .ok()
            .map(|p| CssSize::Percent(p / 100.0));
    }
    parse_length_px(&lower, ctx).map(CssSize::Px)
}

fn parse_length_px(val: &str, ctx: ValueCtx) -> Option<f32> {
    let s = val.trim().to_ascii_lowercase();
    if s == "0" {
        return Some(0.0);
    }
    if let Some(n) = s.strip_suffix("px") {
        n.trim().parse::<f32>().ok()
    } else if let Some(n) = s.strip_suffix("rem") {
        n.trim().parse::<f32>().ok().map(|v| v * ctx.root_font_size)
    } else if let Some(n) = s.strip_suffix("em") {
        n.trim().parse::<f32>().ok().map(|v| v * ctx.font_size)
    } else if let Some(n) = s.strip_suffix("vw") {
        n.trim()
            .parse::<f32>()
            .ok()
            .map(|v| v * ctx.viewport.width as f32 / 100.0)
    } else if let Some(n) = s.strip_suffix("vh") {
        n.trim()
            .parse::<f32>()
            .ok()
            .map(|v| v * ctx.viewport.height as f32 / 100.0)
    } else if let Some(n) = s.strip_suffix("vmin") {
        let min_dim = (ctx.viewport.width.min(ctx.viewport.height)) as f32;
        n.trim().parse::<f32>().ok().map(|v| v * min_dim / 100.0)
    } else if let Some(n) = s.strip_suffix("vmax") {
        let max_dim = (ctx.viewport.width.max(ctx.viewport.height)) as f32;
        n.trim().parse::<f32>().ok().map(|v| v * max_dim / 100.0)
    } else if let Some(n) = s.strip_suffix("pt") {
        n.trim().parse::<f32>().ok().map(|v| v * 4.0 / 3.0)
    } else if let Some(n) = s.strip_suffix("ch") {
        n.trim()
            .parse::<f32>()
            .ok()
            .map(|v| v * ctx.font_size * 0.55)
    } else if let Some(n) = s.strip_suffix("in") {
        n.trim().parse::<f32>().ok().map(|v| v * 96.0)
    } else if let Some(n) = s.strip_suffix("cm") {
        n.trim().parse::<f32>().ok().map(|v| v * 96.0 / 2.54)
    } else if let Some(n) = s.strip_suffix("mm") {
        n.trim().parse::<f32>().ok().map(|v| v * 96.0 / 25.4)
    } else {
        None
    }
}

fn parse_background_color(val: &str, current: Color) -> Option<Color> {
    if let Some(c) = parse_color(val, current) {
        return Some(c);
    }
    // Check individual tokens (e.g. `background: #f5f5f5 no-repeat center`).
    for tok in split_css_tokens(val) {
        if let Some(c) = parse_color(tok, current) {
            return Some(c);
        }
        // Fallback: extract first color stop from `linear-gradient(...)`.
        let lower = tok.to_ascii_lowercase();
        if let Some(inner) = strip_func(&lower, "linear-gradient")
            .or_else(|| strip_func(&lower, "radial-gradient"))
        {
            for arg in split_top_level(inner, ',') {
                for piece in split_css_tokens(arg) {
                    if let Some(c) = parse_color(piece, current) {
                        return Some(c);
                    }
                }
            }
        }
    }
    None
}

/// Parses CSS colors (`#hex`, `rgb/rgba`, `hsl/hsla`, `transparent`, `currentColor`, named colors).
pub fn parse_color(raw: &str, current_color: Color) -> Option<Color> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('#') {
        return Color::from_hex(s);
    }
    let lower = s.to_ascii_lowercase();
    if lower == "transparent" {
        return Some(Color::TRANSPARENT);
    }
    if lower == "currentcolor" {
        return Some(current_color);
    }
    if let Some(inner) = strip_func(&lower, "rgba").or_else(|| strip_func(&lower, "rgb")) {
        return parse_rgb_args(inner);
    }
    if let Some(inner) = strip_func(&lower, "hsla").or_else(|| strip_func(&lower, "hsl")) {
        return parse_hsl_args(inner);
    }
    named_css_color(&lower)
}

fn parse_rgb_args(inner: &str) -> Option<Color> {
    // Support both `rgb(10, 20, 30, 0.5)` and modern `rgb(10 20 30 / 50%)`.
    let normalized = inner.replace(['/', ','], " ");
    let parts: Vec<&str> = normalized.split_ascii_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let parse_chan = |s: &str| -> Option<u8> {
        if let Some(p) = s.strip_suffix('%') {
            p.parse::<f32>()
                .ok()
                .map(|v| (v * 2.55).round().clamp(0.0, 255.0) as u8)
        } else {
            s.parse::<f32>()
                .ok()
                .map(|v| v.round().clamp(0.0, 255.0) as u8)
        }
    };
    let r = parse_chan(parts[0])?;
    let g = parse_chan(parts[1])?;
    let b = parse_chan(parts[2])?;
    let a = if let Some(a_str) = parts.get(3) {
        if let Some(p) = a_str.strip_suffix('%') {
            (p.parse::<f32>().ok()? * 2.55).round().clamp(0.0, 255.0) as u8
        } else {
            (a_str.parse::<f32>().ok()? * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        }
    } else {
        255
    };
    Some(Color::rgba(r, g, b, a))
}

fn parse_hsl_args(inner: &str) -> Option<Color> {
    let normalized = inner.replace(['/', ','], " ");
    let parts: Vec<&str> = normalized.split_ascii_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let h = parts[0]
        .trim_end_matches("deg")
        .parse::<f32>()
        .ok()?
        .rem_euclid(360.0)
        / 360.0;
    let s = (parts[1].strip_suffix('%')?.parse::<f32>().ok()? / 100.0).clamp(0.0, 1.0);
    let l = (parts[2].strip_suffix('%')?.parse::<f32>().ok()? / 100.0).clamp(0.0, 1.0);
    let a = if let Some(a_str) = parts.get(3) {
        if let Some(p) = a_str.strip_suffix('%') {
            (p.parse::<f32>().ok()? * 2.55).round().clamp(0.0, 255.0) as u8
        } else {
            (a_str.parse::<f32>().ok()? * 255.0)
                .round()
                .clamp(0.0, 255.0) as u8
        }
    } else {
        255
    };

    let (r, g, b) = if s == 0.0 {
        (l, l, l)
    } else {
        let q = if l < 0.5 {
            l * (1.0 + s)
        } else {
            l + s - l * s
        };
        let p = 2.0 * l - q;
        let hue_to_rgb = |t: f32| -> f32 {
            let t = t.rem_euclid(1.0);
            if t < 1.0 / 6.0 {
                p + (q - p) * 6.0 * t
            } else if t < 0.5 {
                q
            } else if t < 2.0 / 3.0 {
                p + (q - p) * (2.0 / 3.0 - t) * 6.0
            } else {
                p
            }
        };
        (
            hue_to_rgb(h + 1.0 / 3.0),
            hue_to_rgb(h),
            hue_to_rgb(h - 1.0 / 3.0),
        )
    };
    Some(Color::rgba(
        (r * 255.0).round() as u8,
        (g * 255.0).round() as u8,
        (b * 255.0).round() as u8,
        a,
    ))
}

fn named_css_color(name: &str) -> Option<Color> {
    let (r, g, b) = match name {
        "black" => (0, 0, 0),
        "white" => (255, 255, 255),
        "red" => (255, 0, 0),
        "green" => (0, 128, 0),
        "blue" => (0, 0, 255),
        "yellow" => (255, 255, 0),
        "cyan" | "aqua" => (0, 255, 255),
        "magenta" | "fuchsia" => (255, 0, 255),
        "gray" | "grey" => (128, 128, 128),
        "silver" => (192, 192, 192),
        "maroon" => (128, 0, 0),
        "olive" => (128, 128, 0),
        "lime" => (0, 255, 0),
        "teal" => (0, 128, 128),
        "navy" => (0, 0, 128),
        "purple" => (128, 0, 128),
        "orange" => (255, 165, 0),
        "pink" => (255, 192, 203),
        "brown" => (165, 42, 42),
        "lightgray" | "lightgrey" => (211, 211, 211),
        "darkgray" | "darkgrey" => (169, 169, 169),
        "dimgray" | "dimgrey" => (105, 105, 105),
        "whitesmoke" => (245, 245, 245),
        "gainsboro" => (220, 220, 220),
        "snow" => (255, 250, 250),
        "ivory" => (255, 255, 240),
        "aliceblue" => (240, 248, 255),
        "beige" => (245, 245, 220),
        "coral" => (255, 127, 80),
        "crimson" => (220, 20, 60),
        "darkblue" => (0, 0, 139),
        "darkgreen" => (0, 100, 0),
        "darkred" => (139, 0, 0),
        "deepskyblue" => (0, 191, 255),
        "dodgerblue" => (30, 144, 255),
        "firebrick" => (178, 34, 34),
        "forestgreen" => (34, 139, 34),
        "gold" => (255, 215, 0),
        "goldenrod" => (218, 165, 32),
        "hotpink" => (255, 105, 180),
        "indigo" => (75, 0, 130),
        "khaki" => (240, 230, 140),
        "lavender" => (230, 230, 250),
        "lightblue" => (173, 216, 230),
        "lightgreen" => (144, 238, 144),
        "lightyellow" => (255, 255, 224),
        "midnightblue" => (25, 25, 112),
        "mintcream" => (245, 255, 250),
        "orangered" => (255, 69, 0),
        "orchid" => (218, 112, 214),
        "plum" => (221, 160, 221),
        "rebeccapurple" => (102, 51, 153),
        "royalblue" => (65, 105, 225),
        "salmon" => (250, 128, 114),
        "seagreen" => (46, 139, 87),
        "sienna" => (160, 82, 45),
        "skyblue" => (135, 206, 235),
        "slateblue" => (106, 90, 205),
        "slategray" | "slategrey" => (112, 128, 144),
        "steelblue" => (70, 130, 180),
        "tan" => (210, 180, 140),
        "tomato" => (255, 99, 71),
        "turquoise" => (64, 224, 208),
        "violet" => (238, 130, 238),
        "wheat" => (245, 222, 179),
        _ => return None,
    };
    Some(Color::rgb(r, g, b))
}
