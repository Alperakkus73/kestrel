//! Pure-Rust zero-dependency ECMAScript RegExp engine supporting anchors (`^`, `$`, `\b`, `\B`),
//! classes (`[...]`, `[^...]`, `\d`, `\w`, `\s`, `.`), quantifiers (`*`, `+`, `?`, `{n,m}`, lazy `*?`),
//! alternation (`|`), capture groups `(...)`, non-capturing `(?:...)`, and flags (`g`, `i`, `m`, `s`).

#[derive(Debug, Clone)]
enum Atom {
    Literal(char),
    Any,
    Digit(bool),
    Word(bool),
    Space(bool),
    Class { negated: bool, items: Vec<ClassItem> },
    StartAnchor,
    EndAnchor,
    WordBoundary(bool),
    Group { index: Option<usize>, alts: Vec<Vec<Node>> },
}

#[derive(Debug, Clone)]
enum ClassItem {
    Single(char),
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Debug, Clone)]
struct Node {
    atom: Atom,
    min: usize,
    max: Option<usize>,
    lazy: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledRegex {
    alts: Vec<Vec<Node>>,
    group_count: usize,
    pub ignore_case: bool,
    pub multiline: bool,
    pub dot_all: bool,
}

#[derive(Debug, Clone)]
pub struct RegexMatch {
    pub start: usize,
    pub end: usize,
    /// Capture groups: index 0 is full match, 1..=N are captured subgroups.
    pub groups: Vec<Option<(usize, usize)>>,
}

struct ReParser<'a> {
    chars: Vec<char>,
    pos: usize,
    group_count: usize,
    _marker: std::marker::PhantomData<&'a str>,
}

impl<'a> ReParser<'a> {
    fn parse(pattern: &'a str, ignore_case: bool, multiline: bool, dot_all: bool) -> Result<CompiledRegex, String> {
        let mut p = Self {
            chars: pattern.chars().collect(),
            pos: 0,
            group_count: 0,
            _marker: std::marker::PhantomData,
        };
        let alts = p.parse_alts()?;
        Ok(CompiledRegex {
            alts,
            group_count: p.group_count,
            ignore_case,
            multiline,
            dot_all,
        })
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn parse_alts(&mut self) -> Result<Vec<Vec<Node>>, String> {
        let mut alts = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.next();
            alts.push(self.parse_seq()?);
        }
        Ok(alts)
    }

    fn parse_seq(&mut self) -> Result<Vec<Node>, String> {
        let mut nodes = Vec::new();
        while let Some(c) = self.peek() {
            if c == ')' || c == '|' {
                break;
            }
            let atom = match c {
                '^' => {
                    self.next();
                    Atom::StartAnchor
                }
                '$' => {
                    self.next();
                    Atom::EndAnchor
                }
                '.' => {
                    self.next();
                    Atom::Any
                }
                '(' => {
                    self.next();
                    let index = if self.peek() == Some('?') && self.chars.get(self.pos + 1) == Some(&':') {
                        self.pos += 2;
                        None
                    } else {
                        self.group_count += 1;
                        Some(self.group_count)
                    };
                    let alts = self.parse_alts()?;
                    if self.next() != Some(')') {
                        return Err("Unterminated group in RegExp".into());
                    }
                    Atom::Group { index, alts }
                }
                '[' => self.parse_class()?,
                '\\' => {
                    self.next();
                    self.parse_escape()?
                }
                other => {
                    self.next();
                    Atom::Literal(other)
                }
            };

            let (min, max) = match self.peek() {
                Some('*') => {
                    self.next();
                    (0, None)
                }
                Some('+') => {
                    self.next();
                    (1, None)
                }
                Some('?') => {
                    self.next();
                    (0, Some(1))
                }
                Some('{') => self.parse_quantifier().unwrap_or((1, Some(1))),
                _ => (1, Some(1)),
            };
            let lazy = if (min != 1 || max != Some(1)) && self.peek() == Some('?') {
                self.next();
                true
            } else {
                false
            };
            nodes.push(Node {
                atom,
                min,
                max,
                lazy,
            });
        }
        Ok(nodes)
    }

    fn parse_quantifier(&mut self) -> Option<(usize, Option<usize>)> {
        let saved = self.pos;
        if self.next() != Some('{') {
            self.pos = saved;
            return None;
        }
        let mut min_s = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                min_s.push(c);
                self.next();
            } else {
                break;
            }
        }
        let min: usize = min_s.parse().ok()?;
        match self.peek() {
            Some('}') => {
                self.next();
                Some((min, Some(min)))
            }
            Some(',') => {
                self.next();
                if self.peek() == Some('}') {
                    self.next();
                    return Some((min, None));
                }
                let mut max_s = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_digit() {
                        max_s.push(c);
                        self.next();
                    } else {
                        break;
                    }
                }
                if self.next() != Some('}') {
                    self.pos = saved;
                    return None;
                }
                let max: usize = max_s.parse().ok()?;
                Some((min, Some(max)))
            }
            _ => {
                self.pos = saved;
                None
            }
        }
    }

    fn parse_escape(&mut self) -> Result<Atom, String> {
        let c = self.next().ok_or_else(|| "Trailing backslash in RegExp".to_owned())?;
        Ok(match c {
            'd' => Atom::Digit(false),
            'D' => Atom::Digit(true),
            'w' => Atom::Word(false),
            'W' => Atom::Word(true),
            's' => Atom::Space(false),
            'S' => Atom::Space(true),
            'b' => Atom::WordBoundary(false),
            'B' => Atom::WordBoundary(true),
            'n' => Atom::Literal('\n'),
            'r' => Atom::Literal('\r'),
            't' => Atom::Literal('\t'),
            other => Atom::Literal(other),
        })
    }

    fn parse_class(&mut self) -> Result<Atom, String> {
        self.next(); // '['
        let negated = if self.peek() == Some('^') {
            self.next();
            true
        } else {
            false
        };
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == ']' && !items.is_empty() {
                self.next();
                return Ok(Atom::Class { negated, items });
            }
            if c == '\\' {
                self.next();
                let esc = self.next().ok_or_else(|| "Unterminated escape in class".to_owned())?;
                match esc {
                    'd' => items.push(ClassItem::Digit(false)),
                    'D' => items.push(ClassItem::Digit(true)),
                    'w' => items.push(ClassItem::Word(false)),
                    'W' => items.push(ClassItem::Word(true)),
                    's' => items.push(ClassItem::Space(false)),
                    'S' => items.push(ClassItem::Space(true)),
                    'n' => items.push(ClassItem::Single('\n')),
                    'r' => items.push(ClassItem::Single('\r')),
                    't' => items.push(ClassItem::Single('\t')),
                    other => items.push(ClassItem::Single(other)),
                }
                continue;
            }
            self.next();
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&n| n != ']') {
                self.next();
                let end = self.next().unwrap();
                items.push(ClassItem::Range(c, end));
            } else {
                items.push(ClassItem::Single(c));
            }
        }
        Err("Unterminated character class in RegExp".into())
    }
}

impl CompiledRegex {
    pub fn compile(pattern: &str, flags: &str) -> Result<Self, String> {
        let ignore_case = flags.contains('i');
        let multiline = flags.contains('m');
        let dot_all = flags.contains('s');
        ReParser::parse(pattern, ignore_case, multiline, dot_all)
    }

    pub fn find_from(&self, input: &str, start_byte: usize) -> Option<RegexMatch> {
        let chars: Vec<(usize, char)> = input.char_indices().collect();
        let total_len = input.len();
        let start_char_idx = chars
            .iter()
            .position(|&(b, _)| b >= start_byte)
            .unwrap_or(chars.len());

        let mut steps = 0usize;
        for ci in start_char_idx..=chars.len() {
            let mut groups = vec![None; self.group_count + 1];
            if let Some(end_ci) = self.match_alts(&self.alts, &chars, ci, &mut groups, &mut steps) {
                let start_b = chars.get(ci).map(|&(b, _)| b).unwrap_or(total_len);
                let end_b = chars.get(end_ci).map(|&(b, _)| b).unwrap_or(total_len);
                groups[0] = Some((start_b, end_b));
                return Some(RegexMatch {
                    start: start_b,
                    end: end_b,
                    groups,
                });
            }
            if steps > 100_000 {
                break;
            }
        }
        None
    }

    fn match_alts(
        &self,
        alts: &[Vec<Node>],
        chars: &[(usize, char)],
        pos: usize,
        groups: &mut Vec<Option<(usize, usize)>>,
        steps: &mut usize,
    ) -> Option<usize> {
        for seq in alts {
            let saved = groups.clone();
            if let Some(end) = self.match_seq(seq, 0, chars, pos, groups, steps) {
                return Some(end);
            }
            *groups = saved;
        }
        None
    }

    fn match_seq(
        &self,
        seq: &[Node],
        idx: usize,
        chars: &[(usize, char)],
        pos: usize,
        groups: &mut Vec<Option<(usize, usize)>>,
        steps: &mut usize,
    ) -> Option<usize> {
        *steps += 1;
        if *steps > 100_000 {
            return None;
        }
        if idx >= seq.len() {
            return Some(pos);
        }
        let node = &seq[idx];
        if node.min == 1 && node.max == Some(1) {
            let next_pos = self.match_atom(&node.atom, chars, pos, groups, steps)?;
            return self.match_seq(seq, idx + 1, chars, next_pos, groups, steps);
        }

        // Collect all reachable repeat endpoints up to `node.max`.
        let mut endpoints = vec![(pos, groups.clone())];
        let mut cur_pos = pos;
        let mut cur_groups = groups.clone();
        let max_reps = node.max.unwrap_or(usize::MAX);
        while endpoints.len() - 1 < max_reps {
            let mut next_g = cur_groups.clone();
            let Some(np) = self.match_atom(&node.atom, chars, cur_pos, &mut next_g, steps) else {
                break;
            };
            if np == cur_pos && endpoints.len() > node.min {
                break; // avoid zero-width infinite repetition
            }
            cur_pos = np;
            cur_groups = next_g;
            endpoints.push((cur_pos, cur_groups.clone()));
        }

        let range: Vec<usize> = if node.lazy {
            (node.min..endpoints.len()).collect()
        } else {
            (node.min..endpoints.len()).rev().collect()
        };
        for reps in range {
            let (ep, ref g_snap) = endpoints[reps];
            *groups = g_snap.clone();
            if let Some(end) = self.match_seq(seq, idx + 1, chars, ep, groups, steps) {
                return Some(end);
            }
        }
        None
    }

    fn match_atom(
        &self,
        atom: &Atom,
        chars: &[(usize, char)],
        pos: usize,
        groups: &mut Vec<Option<(usize, usize)>>,
        steps: &mut usize,
    ) -> Option<usize> {
        match atom {
            Atom::StartAnchor => {
                if pos == 0 || (self.multiline && pos > 0 && chars[pos - 1].1 == '\n') {
                    Some(pos)
                } else {
                    None
                }
            }
            Atom::EndAnchor => {
                if pos == chars.len() || (self.multiline && pos < chars.len() && chars[pos].1 == '\n') {
                    Some(pos)
                } else {
                    None
                }
            }
            Atom::WordBoundary(neg) => {
                let left_w = pos > 0 && is_word_char(chars[pos - 1].1);
                let right_w = pos < chars.len() && is_word_char(chars[pos].1);
                let is_b = left_w != right_w;
                if is_b != *neg { Some(pos) } else { None }
            }
            Atom::Group { index, alts } => {
                let start_b = chars
                    .get(pos)
                    .map(|&(b, _)| b)
                    .unwrap_or_else(|| chars.last().map_or(0, |&(b, c)| b + c.len_utf8()));
                let end_ci = self.match_alts(alts, chars, pos, groups, steps)?;
                if let Some(gi) = *index {
                    let end_b = chars
                        .get(end_ci)
                        .map(|&(b, _)| b)
                        .unwrap_or_else(|| chars.last().map_or(0, |&(b, c)| b + c.len_utf8()));
                    if gi < groups.len() {
                        groups[gi] = Some((start_b, end_b));
                    }
                }
                Some(end_ci)
            }
            _ => {
                let &(_, ch) = chars.get(pos)?;
                let matched = match atom {
                    Atom::Literal(t) => self.char_eq(ch, *t),
                    Atom::Any => self.dot_all || (ch != '\n' && ch != '\r'),
                    Atom::Digit(neg) => ch.is_ascii_digit() != *neg,
                    Atom::Word(neg) => is_word_char(ch) != *neg,
                    Atom::Space(neg) => ch.is_whitespace() != *neg,
                    Atom::Class { negated, items } => {
                        let any = items.iter().any(|it| match it {
                            ClassItem::Single(c) => self.char_eq(ch, *c),
                            ClassItem::Range(a, b) => {
                                if self.ignore_case {
                                    let cl = ch.to_ascii_lowercase();
                                    cl >= a.to_ascii_lowercase() && cl <= b.to_ascii_lowercase()
                                } else {
                                    ch >= *a && ch <= *b
                                }
                            }
                            ClassItem::Digit(n) => ch.is_ascii_digit() != *n,
                            ClassItem::Word(n) => is_word_char(ch) != *n,
                            ClassItem::Space(n) => ch.is_whitespace() != *n,
                        });
                        any != *negated
                    }
                    _ => unreachable!(),
                };
                if matched { Some(pos + 1) } else { None }
            }
        }
    }

    #[inline]
    fn char_eq(&self, a: char, b: char) -> bool {
        if self.ignore_case {
            a.to_lowercase().eq(b.to_lowercase())
        } else {
            a == b
        }
    }
}

#[inline]
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
