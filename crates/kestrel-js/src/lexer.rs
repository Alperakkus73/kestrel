//! Zero-copy ES2024 Lexer supporting template literals, regex literals, ASI newlines,
//! numeric separators, Unicode escapes, and all modern operators.

use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("SyntaxError at line {line}, col {col}: {message}")]
pub struct LexError {
    pub line: u32,
    pub col: u32,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Literals
    Number(f64),
    String(String),
    /// Template literal pieces: `NoSub` = `` `abc` ``, `Head` = `` `abc${ ``, `Middle` = `` }def${ ``, `Tail` = `` }ghi` ``
    TemplateNoSub(String),
    TemplateHead(String),
    TemplateMiddle(String),
    TemplateTail(String),
    RegExp { pattern: String, flags: String },
    Ident(String),

    // Keywords
    Var,
    Let,
    Const,
    Function,
    Return,
    If,
    Else,
    While,
    Do,
    For,
    In,
    Of,
    Break,
    Continue,
    Switch,
    Case,
    Default,
    Try,
    Catch,
    Finally,
    Throw,
    New,
    This,
    Super,
    Class,
    Extends,
    Static,
    Async,
    Await,
    Typeof,
    Void,
    Delete,
    InstanceOf,
    True,
    False,
    Null,
    Export,
    Import,
    From,
    As,

    // Punctuation & Delimiters
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Semi,
    Comma,
    Dot,
    Spread,      // ...
    Colon,
    Question,
    QuestionDot, // ?.
    Arrow,       // =>

    // Operators
    Plus,
    Minus,
    Star,
    StarStar,
    Slash,
    Percent,
    PlusPlus,
    MinusMinus,
    Assign,
    PlusAssign,
    MinusAssign,
    StarAssign,
    StarStarAssign,
    SlashAssign,
    PercentAssign,
    ShlAssign,
    ShrAssign,
    UshrAssign,
    BitAndAssign,
    BitOrAssign,
    BitXorAssign,
    AndAssign,
    OrAssign,
    NullishAssign,
    Eq,
    Neq,
    StrictEq,
    StrictNeq,
    Lt,
    Lte,
    Gt,
    Gte,
    And,
    Or,
    Nullish,
    Bang,
    BitNot,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Ushr,

    Eof,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub line: u32,
    pub col: u32,
    /// True if a line terminator appeared immediately before this token (essential for JS ASI!).
    pub had_newline: bool,
}

pub struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    line: u32,
    col: u32,
    /// Stack tracking brace nesting inside `${...}` template expressions.
    template_brace_depth: Vec<u32>,
    /// Whether `/` at the current position begins a RegExp literal rather than division.
    expect_regex: bool,
}

impl<'a> Lexer<'a> {
    pub fn new(source: &'a str) -> Self {
        let mut lex = Self {
            src: source.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
            template_brace_depth: Vec::new(),
            expect_regex: true,
        };
        // Skip optional Unix shebang `#!...`
        if source.starts_with("#!") {
            while let Some(b) = lex.peek() {
                lex.advance();
                if b == b'\n' {
                    break;
                }
            }
        }
        lex
    }

    pub fn tokenize_all(source: &'a str) -> Result<Vec<Token>, LexError> {
        let mut lex = Self::new(source);
        let mut tokens = Vec::with_capacity((source.len() / 5).max(16));
        loop {
            let prev_pos = lex.pos;
            let tok = lex.next_token()?;
            let is_eof = matches!(tok.kind, TokenKind::Eof);
            if !is_eof && lex.pos == prev_pos {
                return Err(lex.err("Unexpected token (lexer made no progress)"));
            }
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        Ok(tokens)
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    #[inline]
    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.src.get(self.pos + offset).copied()
    }

    #[inline]
    fn advance(&mut self) -> Option<u8> {
        let b = self.src.get(self.pos).copied()?;
        self.pos += 1;
        if b == b'\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(b)
    }

    fn err(&self, msg: impl Into<String>) -> LexError {
        LexError {
            line: self.line,
            col: self.col,
            message: msg.into(),
        }
    }

    fn is_line_terminator_here(&self) -> Option<usize> {
        match self.peek()? {
            b'\n' => Some(1),
            b'\r' => Some(1),
            // U+2028 (LS: E2 80 A8) and U+2029 (PS: E2 80 A9)
            0xE2 if self.peek_at(1) == Some(0x80)
                && matches!(self.peek_at(2), Some(0xA8 | 0xA9)) =>
            {
                Some(3)
            }
            _ => None,
        }
    }

    fn skip_ws_and_comments(&mut self) -> Result<bool, LexError> {
        let mut saw_newline = false;
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\x0B' | b'\x0C') => {
                    self.advance();
                }
                Some(b'\n') => {
                    saw_newline = true;
                    self.advance();
                }
                Some(b'\r') => {
                    saw_newline = true;
                    self.advance();
                    if self.peek() == Some(b'\n') {
                        self.advance();
                    } else {
                        self.line += 1;
                        self.col = 1;
                    }
                }
                // UTF-8 BOM (U+FEFF)
                Some(0xEF) if self.peek_at(1) == Some(0xBB) && self.peek_at(2) == Some(0xBF) => {
                    self.pos += 3;
                    self.col += 1;
                }
                // Unicode Line Terminators U+2028 / U+2029
                Some(0xE2)
                    if self.peek_at(1) == Some(0x80)
                        && matches!(self.peek_at(2), Some(0xA8 | 0xA9)) =>
                {
                    saw_newline = true;
                    self.pos += 3;
                    self.line += 1;
                    self.col = 1;
                }
                // Any other Unicode whitespace (NBSP U+00A0, Zs space separators, etc.)
                Some(b) if b >= 0x80 => {
                    if let Ok(rest) = std::str::from_utf8(&self.src[self.pos..]) {
                        if let Some(ch) = rest.chars().next() {
                            if ch.is_whitespace() || ch == '\u{FEFF}' {
                                self.pos += ch.len_utf8();
                                self.col += 1;
                                continue;
                            }
                        }
                    }
                    break;
                }
                Some(b'/') if self.peek_at(1) == Some(b'/') => {
                    self.advance();
                    self.advance();
                    while self.pos < self.src.len() {
                        if self.is_line_terminator_here().is_some() {
                            break;
                        }
                        self.advance();
                    }
                }
                Some(b'/') if self.peek_at(1) == Some(b'*') => {
                    self.advance();
                    self.advance();
                    let mut closed = false;
                    while self.pos < self.src.len() {
                        if let Some(lt_len) = self.is_line_terminator_here() {
                            saw_newline = true;
                            self.pos += lt_len;
                            self.line += 1;
                            self.col = 1;
                            continue;
                        }
                        let Some(b) = self.advance() else {
                            break;
                        };
                        if b == b'*' && self.peek() == Some(b'/') {
                            self.advance();
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Err(self.err("Unterminated block comment"));
                    }
                }
                // HTML comment `<!--` in web scripts (Annex B)
                Some(b'<')
                    if self.peek_at(1) == Some(b'!')
                        && self.peek_at(2) == Some(b'-')
                        && self.peek_at(3) == Some(b'-') =>
                {
                    while self.pos < self.src.len() {
                        if self.is_line_terminator_here().is_some() {
                            break;
                        }
                        self.advance();
                    }
                }
                _ => break,
            }
        }
        Ok(saw_newline)
    }

    fn update_regex_context(&mut self, kind: &TokenKind) {
        self.expect_regex = matches!(
            kind,
            TokenKind::LParen
                | TokenKind::LBrace
                | TokenKind::LBracket
                | TokenKind::Semi
                | TokenKind::Comma
                | TokenKind::Colon
                | TokenKind::Question
                | TokenKind::Arrow
                | TokenKind::Return
                | TokenKind::Throw
                | TokenKind::Case
                | TokenKind::In
                | TokenKind::Of
                | TokenKind::InstanceOf
                | TokenKind::Typeof
                | TokenKind::Void
                | TokenKind::Delete
                | TokenKind::New
                | TokenKind::Await
                | TokenKind::Else
                | TokenKind::Do
                | TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Star
                | TokenKind::StarStar
                | TokenKind::Slash
                | TokenKind::Percent
                | TokenKind::Assign
                | TokenKind::PlusAssign
                | TokenKind::MinusAssign
                | TokenKind::StarAssign
                | TokenKind::StarStarAssign
                | TokenKind::SlashAssign
                | TokenKind::PercentAssign
                | TokenKind::ShlAssign
                | TokenKind::ShrAssign
                | TokenKind::UshrAssign
                | TokenKind::BitAndAssign
                | TokenKind::BitOrAssign
                | TokenKind::BitXorAssign
                | TokenKind::AndAssign
                | TokenKind::OrAssign
                | TokenKind::NullishAssign
                | TokenKind::Eq
                | TokenKind::Neq
                | TokenKind::StrictEq
                | TokenKind::StrictNeq
                | TokenKind::Lt
                | TokenKind::Lte
                | TokenKind::Gt
                | TokenKind::Gte
                | TokenKind::And
                | TokenKind::Or
                | TokenKind::Nullish
                | TokenKind::Bang
                | TokenKind::BitNot
                | TokenKind::BitAnd
                | TokenKind::BitOr
                | TokenKind::BitXor
                | TokenKind::Shl
                | TokenKind::Shr
                | TokenKind::Ushr
                | TokenKind::TemplateHead(_)
                | TokenKind::TemplateMiddle(_)
        );
    }

    pub fn next_token(&mut self) -> Result<Token, LexError> {
        let had_newline = self.skip_ws_and_comments()?;
        let line = self.line;
        let col = self.col;

        let Some(b) = self.peek() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                line,
                col,
                had_newline,
            });
        };

        let kind = match b {
            b'{' => {
                self.advance();
                if let Some(depth) = self.template_brace_depth.last_mut() {
                    *depth += 1;
                }
                TokenKind::LBrace
            }
            b'}' => {
                self.advance();
                if let Some(depth) = self.template_brace_depth.last_mut() {
                    if *depth == 0 {
                        self.template_brace_depth.pop();
                        self.read_template_chunk(false)?
                    } else {
                        *depth -= 1;
                        TokenKind::RBrace
                    }
                } else {
                    TokenKind::RBrace
                }
            }
            b'(' => {
                self.advance();
                TokenKind::LParen
            }
            b')' => {
                self.advance();
                TokenKind::RParen
            }
            b'[' => {
                self.advance();
                TokenKind::LBracket
            }
            b']' => {
                self.advance();
                TokenKind::RBracket
            }
            b';' => {
                self.advance();
                TokenKind::Semi
            }
            b',' => {
                self.advance();
                TokenKind::Comma
            }
            b':' => {
                self.advance();
                TokenKind::Colon
            }
            b'~' => {
                self.advance();
                TokenKind::BitNot
            }
            b'`' => {
                self.advance();
                self.read_template_chunk(true)?
            }
            b'\'' | b'"' => self.read_string(b)?,
            b'.' => {
                if self.peek_at(1) == Some(b'.') && self.peek_at(2) == Some(b'.') {
                    self.advance();
                    self.advance();
                    self.advance();
                    TokenKind::Spread
                } else if self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
                    self.read_number()?
                } else {
                    self.advance();
                    TokenKind::Dot
                }
            }
            b'?' => {
                self.advance();
                if self.peek() == Some(b'?') {
                    self.advance();
                    if self.peek() == Some(b'=') {
                        self.advance();
                        TokenKind::NullishAssign
                    } else {
                        TokenKind::Nullish
                    }
                } else if self.peek() == Some(b'.')
                    && !self.peek_at(1).is_some_and(|c| c.is_ascii_digit())
                {
                    self.advance();
                    TokenKind::QuestionDot
                } else {
                    TokenKind::Question
                }
            }
            b'+' => {
                self.advance();
                match self.peek() {
                    Some(b'+') => {
                        self.advance();
                        TokenKind::PlusPlus
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::PlusAssign
                    }
                    _ => TokenKind::Plus,
                }
            }
            b'-' => {
                self.advance();
                match self.peek() {
                    Some(b'-') => {
                        self.advance();
                        TokenKind::MinusMinus
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::MinusAssign
                    }
                    _ => TokenKind::Minus,
                }
            }
            b'*' => {
                self.advance();
                match self.peek() {
                    Some(b'*') => {
                        self.advance();
                        if self.peek() == Some(b'=') {
                            self.advance();
                            TokenKind::StarStarAssign
                        } else {
                            TokenKind::StarStar
                        }
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::StarAssign
                    }
                    _ => TokenKind::Star,
                }
            }
            b'/' => {
                if self.expect_regex {
                    self.read_regex()?
                } else {
                    self.advance();
                    if self.peek() == Some(b'=') {
                        self.advance();
                        TokenKind::SlashAssign
                    } else {
                        TokenKind::Slash
                    }
                }
            }
            b'%' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::PercentAssign
                } else {
                    TokenKind::Percent
                }
            }
            b'=' => {
                self.advance();
                match self.peek() {
                    Some(b'=') => {
                        self.advance();
                        if self.peek() == Some(b'=') {
                            self.advance();
                            TokenKind::StrictEq
                        } else {
                            TokenKind::Eq
                        }
                    }
                    Some(b'>') => {
                        self.advance();
                        TokenKind::Arrow
                    }
                    _ => TokenKind::Assign,
                }
            }
            b'!' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    if self.peek() == Some(b'=') {
                        self.advance();
                        TokenKind::StrictNeq
                    } else {
                        TokenKind::Neq
                    }
                } else {
                    TokenKind::Bang
                }
            }
            b'<' => {
                self.advance();
                match self.peek() {
                    Some(b'<') => {
                        self.advance();
                        if self.peek() == Some(b'=') {
                            self.advance();
                            TokenKind::ShlAssign
                        } else {
                            TokenKind::Shl
                        }
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::Lte
                    }
                    _ => TokenKind::Lt,
                }
            }
            b'>' => {
                self.advance();
                match self.peek() {
                    Some(b'>') => {
                        self.advance();
                        match self.peek() {
                            Some(b'>') => {
                                self.advance();
                                if self.peek() == Some(b'=') {
                                    self.advance();
                                    TokenKind::UshrAssign
                                } else {
                                    TokenKind::Ushr
                                }
                            }
                            Some(b'=') => {
                                self.advance();
                                TokenKind::ShrAssign
                            }
                            _ => TokenKind::Shr,
                        }
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::Gte
                    }
                    _ => TokenKind::Gt,
                }
            }
            b'&' => {
                self.advance();
                match self.peek() {
                    Some(b'&') => {
                        self.advance();
                        if self.peek() == Some(b'=') {
                            self.advance();
                            TokenKind::AndAssign
                        } else {
                            TokenKind::And
                        }
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::BitAndAssign
                    }
                    _ => TokenKind::BitAnd,
                }
            }
            b'|' => {
                self.advance();
                match self.peek() {
                    Some(b'|') => {
                        self.advance();
                        if self.peek() == Some(b'=') {
                            self.advance();
                            TokenKind::OrAssign
                        } else {
                            TokenKind::Or
                        }
                    }
                    Some(b'=') => {
                        self.advance();
                        TokenKind::BitOrAssign
                    }
                    _ => TokenKind::BitOr,
                }
            }
            b'^' => {
                self.advance();
                if self.peek() == Some(b'=') {
                    self.advance();
                    TokenKind::BitXorAssign
                } else {
                    TokenKind::BitXor
                }
            }
            b'#' => {
                self.advance();
                let mut name = String::from("#");
                while let Some(c) = self.peek() {
                    if is_ident_continue(c) {
                        name.push(c as char);
                        self.advance();
                    } else {
                        break;
                    }
                }
                if name.len() == 1 {
                    return Err(self.err("Expected identifier after '#'"));
                }
                TokenKind::Ident(name)
            }
            b'0'..=b'9' => self.read_number()?,
            _ if is_ident_start(b) => self.read_ident()?,
            other => {
                return Err(self.err(format!("Unexpected character '{}'", other as char)));
            }
        };

        self.update_regex_context(&kind);
        Ok(Token {
            kind,
            line,
            col,
            had_newline,
        })
    }

    fn read_number(&mut self) -> Result<TokenKind, LexError> {
        let start = self.pos;
        if self.peek() == Some(b'0') {
            match self.peek_at(1) {
                Some(b'x' | b'X') => {
                    self.advance();
                    self.advance();
                    let mut buf = String::new();
                    while let Some(c) = self.peek() {
                        if c.is_ascii_hexdigit() {
                            buf.push(c as char);
                            self.advance();
                        } else if c == b'_' {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    let val = u64::from_str_radix(&buf, 16)
                        .map_err(|_| self.err("Invalid hex literal"))?;
                    return Ok(TokenKind::Number(val as f64));
                }
                Some(b'b' | b'B') => {
                    self.advance();
                    self.advance();
                    let mut buf = String::new();
                    while let Some(c) = self.peek() {
                        if c == b'0' || c == b'1' {
                            buf.push(c as char);
                            self.advance();
                        } else if c == b'_' {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    let val = u64::from_str_radix(&buf, 2)
                        .map_err(|_| self.err("Invalid binary literal"))?;
                    return Ok(TokenKind::Number(val as f64));
                }
                Some(b'o' | b'O') => {
                    self.advance();
                    self.advance();
                    let mut buf = String::new();
                    while let Some(c) = self.peek() {
                        if (b'0'..=b'7').contains(&c) {
                            buf.push(c as char);
                            self.advance();
                        } else if c == b'_' {
                            self.advance();
                        } else {
                            break;
                        }
                    }
                    let val = u64::from_str_radix(&buf, 8)
                        .map_err(|_| self.err("Invalid octal literal"))?;
                    return Ok(TokenKind::Number(val as f64));
                }
                _ => {}
            }
        }

        let mut buf = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                buf.push(c as char);
                self.advance();
            } else if c == b'_' {
                self.advance();
            } else {
                break;
            }
        }
        if self.peek() == Some(b'.') {
            buf.push('.');
            self.advance();
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    buf.push(c as char);
                    self.advance();
                } else if c == b'_' {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            buf.push('e');
            self.advance();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                buf.push(self.advance().unwrap() as char);
            }
            while let Some(c) = self.peek() {
                if c.is_ascii_digit() {
                    buf.push(c as char);
                    self.advance();
                } else if c == b'_' {
                    self.advance();
                } else {
                    break;
                }
            }
        }
        // Optional BigInt `n` suffix (stored as f64 approximation for now)
        if self.peek() == Some(b'n') {
            self.advance();
        }
        if buf.is_empty() {
            return Err(self.err(format!("Invalid number at byte {start}")));
        }
        let val = buf
            .parse::<f64>()
            .map_err(|_| self.err(format!("Invalid number literal '{buf}'")))?;
        Ok(TokenKind::Number(val))
    }

    fn read_escape(&mut self) -> Result<Option<char>, LexError> {
        let Some(esc) = self.advance() else {
            return Err(self.err("Unterminated escape sequence"));
        };
        let ch = match esc {
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'b' => '\u{0008}',
            b'f' => '\u{000C}',
            b'v' => '\u{000B}',
            b'0' => '\0',
            b'\\' => '\\',
            b'\'' => '\'',
            b'"' => '"',
            b'`' => '`',
            b'$' => '$',
            b'\n' => return Ok(None),
            b'\r' => {
                if self.peek() == Some(b'\n') {
                    self.advance();
                }
                return Ok(None);
            }
            b'x' => {
                let hex = self.read_hex_digits(2)?;
                char::from_u32(hex).unwrap_or('\u{FFFD}')
            }
            b'u' => {
                if self.peek() == Some(b'{') {
                    self.advance();
                    let mut code = 0u32;
                    let mut count = 0;
                    while let Some(c) = self.peek() {
                        if c == b'}' {
                            self.advance();
                            break;
                        }
                        let d = (c as char)
                            .to_digit(16)
                            .ok_or_else(|| self.err("Invalid unicode escape"))?;
                        code = code.wrapping_mul(16).wrapping_add(d);
                        count += 1;
                        self.advance();
                    }
                    if count == 0 {
                        return Err(self.err("Empty unicode escape"));
                    }
                    char::from_u32(code).unwrap_or('\u{FFFD}')
                } else {
                    let hex = self.read_hex_digits(4)?;
                    char::from_u32(hex).unwrap_or('\u{FFFD}')
                }
            }
            other => other as char,
        };
        Ok(Some(ch))
    }

    fn read_hex_digits(&mut self, count: usize) -> Result<u32, LexError> {
        let mut val = 0u32;
        for _ in 0..count {
            let b = self
                .advance()
                .ok_or_else(|| self.err("Incomplete hex escape"))?;
            let d = (b as char)
                .to_digit(16)
                .ok_or_else(|| self.err("Invalid hex digit"))?;
            val = (val << 4) | d;
        }
        Ok(val)
    }

    fn read_string(&mut self, quote: u8) -> Result<TokenKind, LexError> {
        self.advance(); // consume opening quote
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == quote {
                self.advance();
                return Ok(TokenKind::String(out));
            }
            if b == b'\n' || b == b'\r' {
                return Err(self.err("Unterminated string literal"));
            }
            if b == b'\\' {
                self.advance();
                if let Some(ch) = self.read_escape()? {
                    out.push(ch);
                }
                continue;
            }
            let ch = self.next_utf8_char()?;
            out.push(ch);
        }
        Err(self.err("Unterminated string literal"))
    }

    fn read_template_chunk(&mut self, is_start: bool) -> Result<TokenKind, LexError> {
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'`' {
                self.advance();
                return Ok(if is_start {
                    TokenKind::TemplateNoSub(out)
                } else {
                    TokenKind::TemplateTail(out)
                });
            }
            if b == b'$' && self.peek_at(1) == Some(b'{') {
                self.advance();
                self.advance();
                self.template_brace_depth.push(0);
                return Ok(if is_start {
                    TokenKind::TemplateHead(out)
                } else {
                    TokenKind::TemplateMiddle(out)
                });
            }
            if b == b'\\' {
                self.advance();
                if let Some(ch) = self.read_escape()? {
                    out.push(ch);
                }
                continue;
            }
            if b == b'\r' {
                self.advance();
                if self.peek() == Some(b'\n') {
                    self.advance();
                }
                out.push('\n');
                continue;
            }
            let ch = self.next_utf8_char()?;
            out.push(ch);
        }
        Err(self.err("Unterminated template literal"))
    }

    fn read_regex(&mut self) -> Result<TokenKind, LexError> {
        self.advance(); // consume opening '/'
        let mut pattern = String::new();
        let mut in_class = false;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'\n' || b == b'\r' {
                return Err(self.err("Unterminated RegExp literal"));
            }
            if b == b'\\' {
                self.advance();
                pattern.push('\\');
                if self.pos < self.src.len() {
                    let ch = self.next_utf8_char()?;
                    pattern.push(ch);
                }
                continue;
            }
            if b == b'[' {
                in_class = true;
            } else if b == b']' {
                in_class = false;
            } else if b == b'/' && !in_class {
                self.advance();
                let mut flags = String::new();
                while let Some(fc) = self.peek() {
                    if fc.is_ascii_alphabetic() {
                        flags.push(fc as char);
                        self.advance();
                    } else {
                        break;
                    }
                }
                return Ok(TokenKind::RegExp { pattern, flags });
            }
            let ch = self.next_utf8_char()?;
            pattern.push(ch);
        }
        Err(self.err("Unterminated RegExp literal"))
    }

    fn read_ident(&mut self) -> Result<TokenKind, LexError> {
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if is_ident_continue(b) {
                if b < 0x80 {
                    out.push(b as char);
                    self.advance();
                } else {
                    let ch = self.next_utf8_char()?;
                    if ch.is_alphanumeric() || ch == '_' || ch == '$' {
                        out.push(ch);
                    } else {
                        // Backtrack one UTF-8 char
                        self.pos -= ch.len_utf8();
                        self.col = self.col.saturating_sub(1);
                        break;
                    }
                }
            } else {
                break;
            }
        }
        if out.is_empty() {
            let ch = self.next_utf8_char()?;
            return Err(self.err(format!("Unexpected character '{ch}'")));
        }
        let kind = match out.as_str() {
            "var" => TokenKind::Var,
            "let" => TokenKind::Let,
            "const" => TokenKind::Const,
            "function" => TokenKind::Function,
            "return" => TokenKind::Return,
            "if" => TokenKind::If,
            "else" => TokenKind::Else,
            "while" => TokenKind::While,
            "do" => TokenKind::Do,
            "for" => TokenKind::For,
            "in" => TokenKind::In,
            "of" => TokenKind::Of,
            "break" => TokenKind::Break,
            "continue" => TokenKind::Continue,
            "switch" => TokenKind::Switch,
            "case" => TokenKind::Case,
            "default" => TokenKind::Default,
            "try" => TokenKind::Try,
            "catch" => TokenKind::Catch,
            "finally" => TokenKind::Finally,
            "throw" => TokenKind::Throw,
            "new" => TokenKind::New,
            "this" => TokenKind::This,
            "super" => TokenKind::Super,
            "class" => TokenKind::Class,
            "extends" => TokenKind::Extends,
            "static" => TokenKind::Static,
            "async" => TokenKind::Async,
            "await" => TokenKind::Await,
            "typeof" => TokenKind::Typeof,
            "void" => TokenKind::Void,
            "delete" => TokenKind::Delete,
            "instanceof" => TokenKind::InstanceOf,
            "true" => TokenKind::True,
            "false" => TokenKind::False,
            "null" => TokenKind::Null,
            "export" => TokenKind::Export,
            "import" => TokenKind::Import,
            "from" => TokenKind::From,
            "as" => TokenKind::As,
            _ => TokenKind::Ident(out),
        };
        Ok(kind)
    }

    fn next_utf8_char(&mut self) -> Result<char, LexError> {
        let rest = std::str::from_utf8(&self.src[self.pos..])
            .map_err(|_| self.err("Invalid UTF-8 in source"))?;
        let ch = rest.chars().next().ok_or_else(|| self.err("Unexpected EOF"))?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Ok(ch)
    }
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$' || b >= 0x80
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}
