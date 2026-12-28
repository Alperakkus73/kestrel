//! Full ES2024 Pratt + Recursive Descent Parser with proper ASI, destructuring,
//! arrow functions, classes, optional chaining, template literals, and error locations.

use thiserror::Error;

use crate::ast::*;
use crate::lexer::{LexError, Lexer, Token, TokenKind};

#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("SyntaxError at line {line}, col {col}: {message}")]
pub struct ParseError {
    pub line: u32,
    pub col: u32,
    pub message: String,
}

impl From<LexError> for ParseError {
    fn from(e: LexError) -> Self {
        Self {
            line: e.line,
            col: e.col,
            message: e.message,
        }
    }
}

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    is_module: bool,
}

impl Parser {
    pub fn parse(source: &str) -> Result<Program, ParseError> {
        let tokens = Lexer::tokenize_all(source)?;
        let mut p = Self {
            tokens,
            pos: 0,
            is_module: false,
        };
        p.parse_program()
    }

    pub fn parse_module(source: &str) -> Result<Program, ParseError> {
        let tokens = Lexer::tokenize_all(source)?;
        let mut p = Self {
            tokens,
            pos: 0,
            is_module: true,
        };
        p.parse_program()
    }

    #[inline]
    fn cur(&self) -> &Token {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("EOF token"))
    }

    #[inline]
    fn peek_kind(&self) -> &TokenKind {
        &self.cur().kind
    }

    #[inline]
    fn peek_at(&self, offset: usize) -> &TokenKind {
        self.tokens
            .get(self.pos + offset)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    #[inline]
    fn advance(&mut self) -> Token {
        let tok = self.cur().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn err(&self, msg: impl Into<String>) -> ParseError {
        let t = self.cur();
        ParseError {
            line: t.line,
            col: t.col,
            message: msg.into(),
        }
    }

    fn expect(&mut self, expected: &TokenKind) -> Result<Token, ParseError> {
        if self.peek_kind() == expected {
            Ok(self.advance())
        } else {
            Err(self.err(format!(
                "Expected {:?}, found {:?}",
                expected,
                self.peek_kind()
            )))
        }
    }

    /// Consume optional semicolon or apply JS Automatic Semicolon Insertion (ASI).
    fn consume_semi(&mut self) -> Result<(), ParseError> {
        if matches!(self.peek_kind(), TokenKind::Semi) {
            self.advance();
            return Ok(());
        }
        if matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) || self.cur().had_newline
        {
            return Ok(());
        }
        Err(self.err(format!(
            "Expected ';', found {:?}",
            self.peek_kind()
        )))
    }

    fn expect_ident_name(&mut self) -> Result<String, ParseError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => Ok(s),
            TokenKind::Var => Ok("var".into()),
            TokenKind::Let => Ok("let".into()),
            TokenKind::Const => Ok("const".into()),
            TokenKind::Function => Ok("function".into()),
            TokenKind::Return => Ok("return".into()),
            TokenKind::If => Ok("if".into()),
            TokenKind::Else => Ok("else".into()),
            TokenKind::While => Ok("while".into()),
            TokenKind::Do => Ok("do".into()),
            TokenKind::For => Ok("for".into()),
            TokenKind::In => Ok("in".into()),
            TokenKind::Of => Ok("of".into()),
            TokenKind::Break => Ok("break".into()),
            TokenKind::Continue => Ok("continue".into()),
            TokenKind::Switch => Ok("switch".into()),
            TokenKind::Case => Ok("case".into()),
            TokenKind::Default => Ok("default".into()),
            TokenKind::Try => Ok("try".into()),
            TokenKind::Catch => Ok("catch".into()),
            TokenKind::Finally => Ok("finally".into()),
            TokenKind::Throw => Ok("throw".into()),
            TokenKind::New => Ok("new".into()),
            TokenKind::This => Ok("this".into()),
            TokenKind::Super => Ok("super".into()),
            TokenKind::Class => Ok("class".into()),
            TokenKind::Extends => Ok("extends".into()),
            TokenKind::Static => Ok("static".into()),
            TokenKind::Async => Ok("async".into()),
            TokenKind::Await => Ok("await".into()),
            TokenKind::Typeof => Ok("typeof".into()),
            TokenKind::Void => Ok("void".into()),
            TokenKind::Delete => Ok("delete".into()),
            TokenKind::InstanceOf => Ok("instanceof".into()),
            TokenKind::True => Ok("true".into()),
            TokenKind::False => Ok("false".into()),
            TokenKind::Null => Ok("null".into()),
            TokenKind::Export => Ok("export".into()),
            TokenKind::Import => Ok("import".into()),
            TokenKind::From => Ok("from".into()),
            TokenKind::As => Ok("as".into()),
            other => Err(ParseError {
                line: tok.line,
                col: tok.col,
                message: format!("Expected identifier name, found {other:?}"),
            }),
        }
    }

    fn expect_binding_ident(&mut self) -> Result<String, ParseError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => Ok(s),
            // Contextual keywords allowed as variable names in JS
            TokenKind::Async => Ok("async".into()),
            TokenKind::Of => Ok("of".into()),
            TokenKind::From => Ok("from".into()),
            TokenKind::As => Ok("as".into()),
            TokenKind::Static => Ok("static".into()),
            other => Err(ParseError {
                line: tok.line,
                col: tok.col,
                message: format!("Expected binding identifier, found {other:?}"),
            }),
        }
    }

    fn parse_program(&mut self) -> Result<Program, ParseError> {
        let mut body = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::Eof) {
            body.push(self.parse_stmt()?);
        }
        let strict = self.is_module
            || matches!(
                body.first(),
                Some(Stmt::Expr(Expr::String(s))) if s == "use strict"
            );
        Ok(Program { body, strict })
    }

    fn parse_stmt(&mut self) -> Result<Stmt, ParseError> {
        match self.peek_kind() {
            TokenKind::Semi => {
                self.advance();
                Ok(Stmt::Empty)
            }
            TokenKind::LBrace => self.parse_block_stmt(),
            TokenKind::Var => self.parse_var_stmt(VarKind::Var),
            TokenKind::Let => self.parse_var_stmt(VarKind::Let),
            TokenKind::Const => self.parse_var_stmt(VarKind::Const),
            TokenKind::Function => {
                let func = self.parse_function_decl(false, true)?;
                Ok(Stmt::Function(func))
            }
            TokenKind::Async
                if matches!(self.peek_at(1), TokenKind::Function)
                    && !self.tokens.get(self.pos + 1).is_some_and(|t| t.had_newline) =>
            {
                self.advance();
                let func = self.parse_function_decl(true, true)?;
                Ok(Stmt::Function(func))
            }
            TokenKind::Class => {
                let cls = self.parse_class(true)?;
                Ok(Stmt::Class(cls))
            }
            TokenKind::If => self.parse_if_stmt(),
            TokenKind::While => self.parse_while_stmt(),
            TokenKind::Do => self.parse_do_while_stmt(),
            TokenKind::For => self.parse_for_stmt(),
            TokenKind::Switch => self.parse_switch_stmt(),
            TokenKind::Return => self.parse_return_stmt(),
            TokenKind::Break => self.parse_break_stmt(),
            TokenKind::Continue => self.parse_continue_stmt(),
            TokenKind::Throw => self.parse_throw_stmt(),
            TokenKind::Try => self.parse_try_stmt(),
            // Labeled statement: `outer: for (...)`
            TokenKind::Ident(_) if matches!(self.peek_at(1), TokenKind::Colon) => {
                let label = self.expect_binding_ident()?;
                self.advance(); // ':'
                let body = Box::new(self.parse_stmt()?);
                Ok(Stmt::Labeled { label, body })
            }
            // ES2024 static `import` declaration (excluding `import(...)` and `import.meta`)
            TokenKind::Import if !matches!(self.peek_at(1), TokenKind::LParen | TokenKind::Dot) => {
                self.parse_import_stmt()
            }
            // ES2024 `export` declaration
            TokenKind::Export => self.parse_export_stmt(),
            _ => {
                let expr = self.parse_expr()?;
                self.consume_semi()?;
                Ok(Stmt::Expr(expr))
            }
        }
    }

    fn expect_string_literal(&mut self) -> Result<String, ParseError> {
        match self.advance().kind {
            TokenKind::String(s) => Ok(s),
            other => Err(self.err(format!("Expected module specifier string, found {other:?}"))),
        }
    }

    fn parse_import_stmt(&mut self) -> Result<Stmt, ParseError> {
        if !self.is_module {
            return Err(self.err("Cannot use import statement outside a module"));
        }
        self.advance(); // 'import'
        // Side-effect import: `import "mod";`
        if matches!(self.peek_kind(), TokenKind::String(_)) {
            let source = self.expect_string_literal()?;
            self.consume_semi()?;
            return Ok(Stmt::Import {
                specifiers: Vec::new(),
                source,
            });
        }

        let mut specifiers = Vec::new();
        // Optional default binding: `import foo from "mod"` or `import foo, { ... } from "mod"`
        if !matches!(self.peek_kind(), TokenKind::Star | TokenKind::LBrace) {
            let local = self.expect_binding_ident()?;
            specifiers.push(ImportSpecifier::Default(local));
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            }
        }

        // Namespace import: `* as ns`
        if matches!(self.peek_kind(), TokenKind::Star) {
            self.advance();
            self.expect(&TokenKind::As)?;
            let local = self.expect_binding_ident()?;
            specifiers.push(ImportSpecifier::Namespace(local));
        } else if matches!(self.peek_kind(), TokenKind::LBrace) {
            // Named imports: `{ a, b as c, default as d }`
            self.advance(); // '{'
            while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
                let imported = if matches!(self.peek_kind(), TokenKind::String(_)) {
                    self.expect_string_literal()?
                } else {
                    self.expect_ident_name()?
                };
                let local = if matches!(self.peek_kind(), TokenKind::As) {
                    self.advance();
                    self.expect_binding_ident()?
                } else {
                    imported.clone()
                };
                specifiers.push(ImportSpecifier::Named { imported, local });
                if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                } else {
                    break;
                }
            }
            self.expect(&TokenKind::RBrace)?;
        }

        self.expect(&TokenKind::From)?;
        let source = self.expect_string_literal()?;
        self.consume_semi()?;
        Ok(Stmt::Import { specifiers, source })
    }

    fn parse_export_stmt(&mut self) -> Result<Stmt, ParseError> {
        if !self.is_module {
            return Err(self.err("Cannot use export statement outside a module"));
        }
        self.advance(); // 'export'
        match self.peek_kind() {
            // `export default ...`
            TokenKind::Default => {
                self.advance();
                if matches!(self.peek_kind(), TokenKind::Function) {
                    let func = self.parse_function_decl(false, false)?;
                    Ok(Stmt::ExportDefaultDecl(Box::new(Stmt::Function(func))))
                } else if matches!(self.peek_kind(), TokenKind::Async)
                    && matches!(self.peek_at(1), TokenKind::Function)
                    && !self.tokens.get(self.pos + 1).is_some_and(|t| t.had_newline)
                {
                    self.advance();
                    let func = self.parse_function_decl(true, false)?;
                    Ok(Stmt::ExportDefaultDecl(Box::new(Stmt::Function(func))))
                } else if matches!(self.peek_kind(), TokenKind::Class) {
                    let cls = self.parse_class(false)?;
                    Ok(Stmt::ExportDefaultDecl(Box::new(Stmt::Class(cls))))
                } else {
                    let expr = self.parse_assignment_expr(true)?;
                    self.consume_semi()?;
                    Ok(Stmt::ExportDefaultExpr(expr))
                }
            }
            // `export * [as ns] from "mod";`
            TokenKind::Star => {
                self.advance();
                let exported = if matches!(self.peek_kind(), TokenKind::As) {
                    self.advance();
                    Some(self.expect_ident_name()?)
                } else {
                    None
                };
                self.expect(&TokenKind::From)?;
                let source = self.expect_string_literal()?;
                self.consume_semi()?;
                Ok(Stmt::ExportAll { exported, source })
            }
            // `export { a, b as c } [from "mod"];`
            TokenKind::LBrace => {
                self.advance(); // '{'
                let mut specifiers = Vec::new();
                while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
                    let local = if matches!(self.peek_kind(), TokenKind::String(_)) {
                        self.expect_string_literal()?
                    } else {
                        self.expect_ident_name()?
                    };
                    let exported = if matches!(self.peek_kind(), TokenKind::As) {
                        self.advance();
                        if matches!(self.peek_kind(), TokenKind::String(_)) {
                            self.expect_string_literal()?
                        } else {
                            self.expect_ident_name()?
                        }
                    } else {
                        local.clone()
                    };
                    specifiers.push(ExportSpecifier { local, exported });
                    if matches!(self.peek_kind(), TokenKind::Comma) {
                        self.advance();
                    } else {
                        break;
                    }
                }
                self.expect(&TokenKind::RBrace)?;
                let source = if matches!(self.peek_kind(), TokenKind::From) {
                    self.advance();
                    Some(self.expect_string_literal()?)
                } else {
                    None
                };
                self.consume_semi()?;
                Ok(Stmt::ExportNamed { specifiers, source })
            }
            // `export const/let/var/function/async function/class ...`
            TokenKind::Var | TokenKind::Let | TokenKind::Const => {
                let kind = match self.peek_kind() {
                    TokenKind::Var => VarKind::Var,
                    TokenKind::Let => VarKind::Let,
                    _ => VarKind::Const,
                };
                let decl = self.parse_var_stmt(kind)?;
                Ok(Stmt::ExportDecl(Box::new(decl)))
            }
            TokenKind::Function => {
                let func = self.parse_function_decl(false, true)?;
                Ok(Stmt::ExportDecl(Box::new(Stmt::Function(func))))
            }
            TokenKind::Async
                if matches!(self.peek_at(1), TokenKind::Function)
                    && !self.tokens.get(self.pos + 1).is_some_and(|t| t.had_newline) =>
            {
                self.advance();
                let func = self.parse_function_decl(true, true)?;
                Ok(Stmt::ExportDecl(Box::new(Stmt::Function(func))))
            }
            TokenKind::Class => {
                let cls = self.parse_class(true)?;
                Ok(Stmt::ExportDecl(Box::new(Stmt::Class(cls))))
            }
            other => Err(self.err(format!("Unexpected token {other:?} after 'export'"))),
        }
    }

    fn parse_block_stmt(&mut self) -> Result<Stmt, ParseError> {
        Ok(Stmt::Block(self.parse_block_body()?))
    }

    fn parse_block_body(&mut self) -> Result<Vec<Stmt>, ParseError> {
        self.expect(&TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            stmts.push(self.parse_stmt()?);
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(stmts)
    }

    fn parse_var_stmt(&mut self, kind: VarKind) -> Result<Stmt, ParseError> {
        self.advance();
        let decls = self.parse_var_declarators(true)?;
        self.consume_semi()?;
        Ok(Stmt::VarDecl { kind, decls })
    }

    fn parse_var_declarators(&mut self, allow_in: bool) -> Result<Vec<VarDeclarator>, ParseError> {
        let mut decls = Vec::new();
        loop {
            let pattern = self.parse_pattern()?;
            let init = if matches!(self.peek_kind(), TokenKind::Assign) {
                self.advance();
                Some(self.parse_assignment_expr(allow_in)?)
            } else {
                None
            };
            decls.push(VarDeclarator { pattern, init });
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        Ok(decls)
    }

    fn parse_pattern(&mut self) -> Result<Pattern, ParseError> {
        let pat = match self.peek_kind() {
            TokenKind::LBracket => self.parse_array_pattern()?,
            TokenKind::LBrace => self.parse_object_pattern()?,
            _ => Pattern::Ident(self.expect_binding_ident()?),
        };
        if matches!(self.peek_kind(), TokenKind::Assign) {
            self.advance();
            let default = Box::new(self.parse_assignment_expr(true)?);
            Ok(Pattern::Assign {
                left: Box::new(pat),
                default,
            })
        } else {
            Ok(pat)
        }
    }

    fn parse_array_pattern(&mut self) -> Result<Pattern, ParseError> {
        self.expect(&TokenKind::LBracket)?;
        let mut elements = Vec::new();
        let mut rest = None;
        while !matches!(self.peek_kind(), TokenKind::RBracket | TokenKind::Eof) {
            if matches!(self.peek_kind(), TokenKind::Comma) {
                elements.push(None);
                self.advance();
                continue;
            }
            if matches!(self.peek_kind(), TokenKind::Spread) {
                self.advance();
                rest = Some(Box::new(self.parse_pattern()?));
                if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                }
                break;
            }
            elements.push(Some(self.parse_pattern()?));
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RBracket)?;
        Ok(Pattern::Array { elements, rest })
    }

    fn parse_object_pattern(&mut self) -> Result<Pattern, ParseError> {
        self.expect(&TokenKind::LBrace)?;
        let mut properties = Vec::new();
        let mut rest = None;
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            if matches!(self.peek_kind(), TokenKind::Spread) {
                self.advance();
                rest = Some(Box::new(self.parse_pattern()?));
                if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                }
                break;
            }
            let key = self.parse_prop_key()?;
            let value = if matches!(self.peek_kind(), TokenKind::Colon) {
                self.advance();
                self.parse_pattern()?
            } else {
                let name = match &key {
                    PropKey::Ident(s) => s.clone(),
                    _ => return Err(self.err("Shorthand object destructuring requires identifier")),
                };
                if matches!(self.peek_kind(), TokenKind::Assign) {
                    self.advance();
                    let default = Box::new(self.parse_assignment_expr(true)?);
                    Pattern::Assign {
                        left: Box::new(Pattern::Ident(name)),
                        default,
                    }
                } else {
                    Pattern::Ident(name)
                }
            };
            properties.push(ObjPatProp { key, value });
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(Pattern::Object { properties, rest })
    }

    fn parse_prop_key(&mut self) -> Result<PropKey, ParseError> {
        match self.peek_kind() {
            TokenKind::LBracket => {
                self.advance();
                let expr = Box::new(self.parse_assignment_expr(true)?);
                self.expect(&TokenKind::RBracket)?;
                Ok(PropKey::Computed(expr))
            }
            TokenKind::String(_) => {
                if let TokenKind::String(s) = self.advance().kind {
                    Ok(PropKey::String(s))
                } else {
                    unreachable!()
                }
            }
            TokenKind::Number(_) => {
                if let TokenKind::Number(n) = self.advance().kind {
                    Ok(PropKey::Number(n))
                } else {
                    unreachable!()
                }
            }
            _ => Ok(PropKey::Ident(self.expect_ident_name()?)),
        }
    }

    fn parse_function_decl(
        &mut self,
        is_async: bool,
        require_name: bool,
    ) -> Result<FunctionDecl, ParseError> {
        self.expect(&TokenKind::Function)?;
        // Tolerate generator `*` token syntax cleanly
        if matches!(self.peek_kind(), TokenKind::Star) {
            self.advance();
        }
        let name = if matches!(self.peek_kind(), TokenKind::LParen) {
            if require_name {
                return Err(self.err("Function declaration requires a name"));
            }
            None
        } else {
            Some(self.expect_binding_ident()?)
        };
        let params = self.parse_params()?;
        let body = self.parse_block_body()?;
        Ok(FunctionDecl {
            name,
            params,
            body,
            is_async,
            is_arrow: false,
        })
    }

    fn parse_params(&mut self) -> Result<Vec<Param>, ParseError> {
        self.expect(&TokenKind::LParen)?;
        let mut params = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            let rest = if matches!(self.peek_kind(), TokenKind::Spread) {
                self.advance();
                true
            } else {
                false
            };
            let pattern = self.parse_pattern()?;
            params.push(Param { pattern, rest });
            if rest {
                if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                }
                break;
            }
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(params)
    }

    fn parse_class(&mut self, require_name: bool) -> Result<ClassDecl, ParseError> {
        self.expect(&TokenKind::Class)?;
        let name = if matches!(self.peek_kind(), TokenKind::Extends | TokenKind::LBrace) {
            if require_name {
                return Err(self.err("Class declaration requires a name"));
            }
            None
        } else {
            Some(self.expect_binding_ident()?)
        };
        let super_class = if matches!(self.peek_kind(), TokenKind::Extends) {
            self.advance();
            Some(Box::new(self.parse_left_hand_side(true)?))
        } else {
            None
        };
        self.expect(&TokenKind::LBrace)?;
        let mut methods = Vec::new();
        let mut fields = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            if matches!(self.peek_kind(), TokenKind::Semi) {
                self.advance();
                continue;
            }
            let is_static = if matches!(self.peek_kind(), TokenKind::Static)
                && !matches!(self.peek_at(1), TokenKind::LParen | TokenKind::Assign | TokenKind::Semi)
            {
                self.advance();
                true
            } else {
                false
            };
            let is_async = if matches!(self.peek_kind(), TokenKind::Async)
                && !matches!(self.peek_at(1), TokenKind::LParen | TokenKind::Assign | TokenKind::Semi)
            {
                self.advance();
                true
            } else {
                false
            };
            let mut kind = MethodKind::Method;
            if !is_async
                && matches!(self.peek_kind(), TokenKind::Ident(s) if s == "get" || s == "set")
                && !matches!(self.peek_at(1), TokenKind::LParen | TokenKind::Assign | TokenKind::Semi)
            {
                if let TokenKind::Ident(gs) = self.advance().kind {
                    kind = if gs == "get" {
                        MethodKind::Get
                    } else {
                        MethodKind::Set
                    };
                }
            }
            let key = self.parse_prop_key()?;
            if matches!(self.peek_kind(), TokenKind::LParen) {
                if !is_static && kind == MethodKind::Method {
                    if let PropKey::Ident(ref s) = key {
                        if s == "constructor" {
                            kind = MethodKind::Constructor;
                        }
                    }
                }
                let params = self.parse_params()?;
                let body = self.parse_block_body()?;
                methods.push(ClassMethod {
                    key,
                    kind,
                    is_static,
                    func: FunctionDecl {
                        name: None,
                        params,
                        body,
                        is_async,
                        is_arrow: false,
                    },
                });
            } else {
                let init = if matches!(self.peek_kind(), TokenKind::Assign) {
                    self.advance();
                    Some(self.parse_assignment_expr(true)?)
                } else {
                    None
                };
                self.consume_semi()?;
                fields.push(ClassField {
                    key,
                    is_static,
                    init,
                });
            }
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(ClassDecl {
            name,
            super_class,
            methods,
            fields,
        })
    }

    fn parse_if_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::If)?;
        self.expect(&TokenKind::LParen)?;
        let test = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        let consequent = Box::new(self.parse_stmt()?);
        let alternate = if matches!(self.peek_kind(), TokenKind::Else) {
            self.advance();
            Some(Box::new(self.parse_stmt()?))
        } else {
            None
        };
        Ok(Stmt::If {
            test,
            consequent,
            alternate,
        })
    }

    fn parse_while_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::While)?;
        self.expect(&TokenKind::LParen)?;
        let test = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::While { test, body })
    }

    fn parse_do_while_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Do)?;
        let body = Box::new(self.parse_stmt()?);
        self.expect(&TokenKind::While)?;
        self.expect(&TokenKind::LParen)?;
        let test = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        if matches!(self.peek_kind(), TokenKind::Semi) {
            self.advance();
        }
        Ok(Stmt::DoWhile { body, test })
    }

    fn parse_for_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::For)?;
        // Optional `for await (...)`
        if matches!(self.peek_kind(), TokenKind::Await) {
            self.advance();
        }
        self.expect(&TokenKind::LParen)?;

        if matches!(self.peek_kind(), TokenKind::Semi) {
            self.advance();
            let test = if !matches!(self.peek_kind(), TokenKind::Semi) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&TokenKind::Semi)?;
            let update = if !matches!(self.peek_kind(), TokenKind::RParen) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&TokenKind::RParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::For {
                init: None,
                test,
                update,
                body,
            });
        }

        if matches!(self.peek_kind(), TokenKind::Var | TokenKind::Let | TokenKind::Const) {
            let kind = match self.advance().kind {
                TokenKind::Var => VarKind::Var,
                TokenKind::Let => VarKind::Let,
                TokenKind::Const => VarKind::Const,
                _ => unreachable!(),
            };
            let first_pat = self.parse_pattern()?;
            if matches!(self.peek_kind(), TokenKind::In) {
                self.advance();
                let right = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                let body = Box::new(self.parse_stmt()?);
                return Ok(Stmt::ForIn {
                    left: ForLeft::Var(kind, first_pat),
                    right,
                    body,
                });
            }
            if matches!(self.peek_kind(), TokenKind::Of) {
                self.advance();
                let right = self.parse_assignment_expr(true)?;
                self.expect(&TokenKind::RParen)?;
                let body = Box::new(self.parse_stmt()?);
                return Ok(Stmt::ForOf {
                    left: ForLeft::Var(kind, first_pat),
                    right,
                    body,
                });
            }
            let first_init = if matches!(self.peek_kind(), TokenKind::Assign) {
                self.advance();
                Some(self.parse_assignment_expr(false)?)
            } else {
                None
            };
            let mut decls = vec![VarDeclarator {
                pattern: first_pat,
                init: first_init,
            }];
            while matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
                let p = self.parse_pattern()?;
                let i = if matches!(self.peek_kind(), TokenKind::Assign) {
                    self.advance();
                    Some(self.parse_assignment_expr(false)?)
                } else {
                    None
                };
                decls.push(VarDeclarator {
                    pattern: p,
                    init: i,
                });
            }
            self.expect(&TokenKind::Semi)?;
            let test = if !matches!(self.peek_kind(), TokenKind::Semi) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&TokenKind::Semi)?;
            let update = if !matches!(self.peek_kind(), TokenKind::RParen) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&TokenKind::RParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::For {
                init: Some(ForInit::Var(kind, decls)),
                test,
                update,
                body,
            });
        }

        let expr = self.parse_expr_no_in()?;
        if matches!(self.peek_kind(), TokenKind::In) {
            self.advance();
            let right = self.parse_expr()?;
            self.expect(&TokenKind::RParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::ForIn {
                left: ForLeft::Target(expr),
                right,
                body,
            });
        }
        if matches!(self.peek_kind(), TokenKind::Of) {
            self.advance();
            let right = self.parse_assignment_expr(true)?;
            self.expect(&TokenKind::RParen)?;
            let body = Box::new(self.parse_stmt()?);
            return Ok(Stmt::ForOf {
                left: ForLeft::Target(expr),
                right,
                body,
            });
        }
        self.expect(&TokenKind::Semi)?;
        let test = if !matches!(self.peek_kind(), TokenKind::Semi) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect(&TokenKind::Semi)?;
        let update = if !matches!(self.peek_kind(), TokenKind::RParen) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect(&TokenKind::RParen)?;
        let body = Box::new(self.parse_stmt()?);
        Ok(Stmt::For {
            init: Some(ForInit::Expr(expr)),
            test,
            update,
            body,
        })
    }

    fn parse_switch_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Switch)?;
        self.expect(&TokenKind::LParen)?;
        let discriminant = self.parse_expr()?;
        self.expect(&TokenKind::RParen)?;
        self.expect(&TokenKind::LBrace)?;
        let mut cases = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            let test = if matches!(self.peek_kind(), TokenKind::Case) {
                self.advance();
                let t = self.parse_expr()?;
                self.expect(&TokenKind::Colon)?;
                Some(t)
            } else if matches!(self.peek_kind(), TokenKind::Default) {
                self.advance();
                self.expect(&TokenKind::Colon)?;
                None
            } else {
                return Err(self.err("Expected 'case' or 'default' inside switch"));
            };
            let mut consequent = Vec::new();
            while !matches!(
                self.peek_kind(),
                TokenKind::Case | TokenKind::Default | TokenKind::RBrace | TokenKind::Eof
            ) {
                consequent.push(self.parse_stmt()?);
            }
            cases.push(SwitchCase { test, consequent });
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(Stmt::Switch {
            discriminant,
            cases,
        })
    }

    fn parse_return_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Return)?;
        if matches!(
            self.peek_kind(),
            TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
        ) || self.cur().had_newline
        {
            if matches!(self.peek_kind(), TokenKind::Semi) {
                self.advance();
            }
            return Ok(Stmt::Return(None));
        }
        let expr = self.parse_expr()?;
        self.consume_semi()?;
        Ok(Stmt::Return(Some(expr)))
    }

    fn parse_break_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Break)?;
        let label = if !self.cur().had_newline && matches!(self.peek_kind(), TokenKind::Ident(_)) {
            Some(self.expect_binding_ident()?)
        } else {
            None
        };
        self.consume_semi()?;
        Ok(Stmt::Break(label))
    }

    fn parse_continue_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Continue)?;
        let label = if !self.cur().had_newline && matches!(self.peek_kind(), TokenKind::Ident(_)) {
            Some(self.expect_binding_ident()?)
        } else {
            None
        };
        self.consume_semi()?;
        Ok(Stmt::Continue(label))
    }

    fn parse_throw_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Throw)?;
        if self.cur().had_newline {
            return Err(self.err("Illegal newline after throw"));
        }
        let expr = self.parse_expr()?;
        self.consume_semi()?;
        Ok(Stmt::Throw(expr))
    }

    fn parse_try_stmt(&mut self) -> Result<Stmt, ParseError> {
        self.expect(&TokenKind::Try)?;
        let block = self.parse_block_body()?;
        let (catch_param, catch_block) = if matches!(self.peek_kind(), TokenKind::Catch) {
            self.advance();
            let param = if matches!(self.peek_kind(), TokenKind::LParen) {
                self.advance();
                let p = self.parse_pattern()?;
                self.expect(&TokenKind::RParen)?;
                Some(p)
            } else {
                None
            };
            (param, Some(self.parse_block_body()?))
        } else {
            (None, None)
        };
        let finally_block = if matches!(self.peek_kind(), TokenKind::Finally) {
            self.advance();
            Some(self.parse_block_body()?)
        } else {
            None
        };
        if catch_block.is_none() && finally_block.is_none() {
            return Err(self.err("Missing catch or finally after try"));
        }
        Ok(Stmt::Try {
            block,
            catch_param,
            catch_block,
            finally_block,
        })
    }

    // ---- Expressions ----

    pub fn parse_expr(&mut self) -> Result<Expr, ParseError> {
        let first = self.parse_assignment_expr(true)?;
        if !matches!(self.peek_kind(), TokenKind::Comma) {
            return Ok(first);
        }
        let mut list = vec![first];
        while matches!(self.peek_kind(), TokenKind::Comma) {
            self.advance();
            list.push(self.parse_assignment_expr(true)?);
        }
        Ok(Expr::Sequence(list))
    }

    fn parse_expr_no_in(&mut self) -> Result<Expr, ParseError> {
        let first = self.parse_assignment_expr(false)?;
        if !matches!(self.peek_kind(), TokenKind::Comma) {
            return Ok(first);
        }
        let mut list = vec![first];
        while matches!(self.peek_kind(), TokenKind::Comma) {
            self.advance();
            list.push(self.parse_assignment_expr(false)?);
        }
        Ok(Expr::Sequence(list))
    }

    fn parse_assignment_expr(&mut self, allow_in: bool) -> Result<Expr, ParseError> {
        // Check for arrow function first via lightweight lookahead checkpoint.
        if let Some(arrow) = self.try_parse_arrow_fn()? {
            return Ok(arrow);
        }

        let left = self.parse_conditional_expr(allow_in)?;
        let op = match self.peek_kind() {
            TokenKind::Assign => Some(AssignOp::Assign),
            TokenKind::PlusAssign => Some(AssignOp::Add),
            TokenKind::MinusAssign => Some(AssignOp::Sub),
            TokenKind::StarAssign => Some(AssignOp::Mul),
            TokenKind::SlashAssign => Some(AssignOp::Div),
            TokenKind::PercentAssign => Some(AssignOp::Rem),
            TokenKind::StarStarAssign => Some(AssignOp::Pow),
            TokenKind::ShlAssign => Some(AssignOp::Shl),
            TokenKind::ShrAssign => Some(AssignOp::Shr),
            TokenKind::UshrAssign => Some(AssignOp::Ushr),
            TokenKind::BitAndAssign => Some(AssignOp::BitAnd),
            TokenKind::BitOrAssign => Some(AssignOp::BitOr),
            TokenKind::BitXorAssign => Some(AssignOp::BitXor),
            TokenKind::AndAssign => Some(AssignOp::And),
            TokenKind::OrAssign => Some(AssignOp::Or),
            TokenKind::NullishAssign => Some(AssignOp::Nullish),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            let right = self.parse_assignment_expr(allow_in)?;
            return Ok(Expr::Assign {
                op,
                left: Box::new(left),
                right: Box::new(right),
            });
        }
        Ok(left)
    }

    fn try_parse_arrow_fn(&mut self) -> Result<Option<Expr>, ParseError> {
        let saved = self.pos;
        let is_async = if matches!(self.peek_kind(), TokenKind::Async)
            && !self.tokens.get(self.pos + 1).is_some_and(|t| t.had_newline)
            && matches!(self.peek_at(1), TokenKind::LParen | TokenKind::Ident(_))
        {
            self.advance();
            true
        } else {
            false
        };

        // Single identifier: `x => ...`
        if matches!(self.peek_kind(), TokenKind::Ident(_))
            && matches!(self.peek_at(1), TokenKind::Arrow)
            && !self.tokens.get(self.pos + 1).is_some_and(|t| t.had_newline)
        {
            let name = self.expect_binding_ident()?;
            self.advance(); // '=>'
            let body = self.parse_arrow_body()?;
            return Ok(Some(Expr::Function(FunctionDecl {
                name: None,
                params: vec![Param {
                    pattern: Pattern::Ident(name),
                    rest: false,
                }],
                body,
                is_async,
                is_arrow: true,
            })));
        }

        // Parenthesized params: `(a, b = 1, ...rest) => ...`
        if matches!(self.peek_kind(), TokenKind::LParen) {
            if let Ok(params) = self.parse_params() {
                if matches!(self.peek_kind(), TokenKind::Arrow) && !self.cur().had_newline {
                    self.advance(); // '=>'
                    let body = self.parse_arrow_body()?;
                    return Ok(Some(Expr::Function(FunctionDecl {
                        name: None,
                        params,
                        body,
                        is_async,
                        is_arrow: true,
                    })));
                }
            }
        }

        self.pos = saved;
        Ok(None)
    }

    fn parse_arrow_body(&mut self) -> Result<Vec<Stmt>, ParseError> {
        if matches!(self.peek_kind(), TokenKind::LBrace) {
            self.parse_block_body()
        } else {
            let expr = self.parse_assignment_expr(true)?;
            Ok(vec![Stmt::Return(Some(expr))])
        }
    }

    fn parse_conditional_expr(&mut self, allow_in: bool) -> Result<Expr, ParseError> {
        let test = self.parse_binary_expr(1, allow_in)?;
        if matches!(self.peek_kind(), TokenKind::Question) {
            self.advance();
            let consequent = self.parse_assignment_expr(true)?;
            self.expect(&TokenKind::Colon)?;
            let alternate = self.parse_assignment_expr(allow_in)?;
            return Ok(Expr::Conditional {
                test: Box::new(test),
                consequent: Box::new(consequent),
                alternate: Box::new(alternate),
            });
        }
        Ok(test)
    }

    fn binary_prec(kind: &TokenKind, allow_in: bool) -> Option<u8> {
        match kind {
            TokenKind::Nullish => Some(1),
            TokenKind::Or => Some(2),
            TokenKind::And => Some(3),
            TokenKind::BitOr => Some(4),
            TokenKind::BitXor => Some(5),
            TokenKind::BitAnd => Some(6),
            TokenKind::Eq | TokenKind::Neq | TokenKind::StrictEq | TokenKind::StrictNeq => Some(7),
            TokenKind::Lt | TokenKind::Lte | TokenKind::Gt | TokenKind::Gte | TokenKind::InstanceOf => {
                Some(8)
            }
            TokenKind::In if allow_in => Some(8),
            TokenKind::Shl | TokenKind::Shr | TokenKind::Ushr => Some(9),
            TokenKind::Plus | TokenKind::Minus => Some(10),
            TokenKind::Star | TokenKind::Slash | TokenKind::Percent => Some(11),
            TokenKind::StarStar => Some(12),
            _ => None,
        }
    }

    fn parse_binary_expr(&mut self, min_prec: u8, allow_in: bool) -> Result<Expr, ParseError> {
        let mut left = self.parse_unary_expr()?;
        while let Some(prec) = Self::binary_prec(self.peek_kind(), allow_in) {
            if prec < min_prec {
                break;
            }
            let op_tok = self.advance().kind;
            // Right-associative exponentiation `**`
            let next_min = if matches!(op_tok, TokenKind::StarStar) {
                prec
            } else {
                prec + 1
            };
            let right = self.parse_binary_expr(next_min, allow_in)?;
            left = match op_tok {
                TokenKind::And => Expr::Logical {
                    op: LogicalOp::And,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                TokenKind::Or => Expr::Logical {
                    op: LogicalOp::Or,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                TokenKind::Nullish => Expr::Logical {
                    op: LogicalOp::Nullish,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                _ => {
                    let op = match op_tok {
                        TokenKind::Plus => BinOp::Add,
                        TokenKind::Minus => BinOp::Sub,
                        TokenKind::Star => BinOp::Mul,
                        TokenKind::Slash => BinOp::Div,
                        TokenKind::Percent => BinOp::Rem,
                        TokenKind::StarStar => BinOp::Pow,
                        TokenKind::Eq => BinOp::Eq,
                        TokenKind::Neq => BinOp::Neq,
                        TokenKind::StrictEq => BinOp::StrictEq,
                        TokenKind::StrictNeq => BinOp::StrictNeq,
                        TokenKind::Lt => BinOp::Lt,
                        TokenKind::Lte => BinOp::Lte,
                        TokenKind::Gt => BinOp::Gt,
                        TokenKind::Gte => BinOp::Gte,
                        TokenKind::BitAnd => BinOp::BitAnd,
                        TokenKind::BitOr => BinOp::BitOr,
                        TokenKind::BitXor => BinOp::BitXor,
                        TokenKind::Shl => BinOp::Shl,
                        TokenKind::Shr => BinOp::Shr,
                        TokenKind::Ushr => BinOp::Ushr,
                        TokenKind::In => BinOp::In,
                        TokenKind::InstanceOf => BinOp::InstanceOf,
                        _ => unreachable!(),
                    };
                    Expr::Binary {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    }
                }
            };
        }
        Ok(left)
    }

    fn parse_unary_expr(&mut self) -> Result<Expr, ParseError> {
        match self.peek_kind() {
            TokenKind::Await => {
                self.advance();
                Ok(Expr::Await(Box::new(self.parse_unary_expr()?)))
            }
            TokenKind::PlusPlus => {
                self.advance();
                Ok(Expr::Update {
                    op: UpdateOp::Inc,
                    prefix: true,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::MinusMinus => {
                self.advance();
                Ok(Expr::Update {
                    op: UpdateOp::Dec,
                    prefix: true,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::Minus => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::Plus => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Pos,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::Bang => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::BitNot => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::BitNot,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::Typeof => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Typeof,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::Void => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Void,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            TokenKind::Delete => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Delete,
                    arg: Box::new(self.parse_unary_expr()?),
                })
            }
            _ => {
                let expr = self.parse_left_hand_side(true)?;
                if !self.cur().had_newline {
                    if matches!(self.peek_kind(), TokenKind::PlusPlus) {
                        self.advance();
                        return Ok(Expr::Update {
                            op: UpdateOp::Inc,
                            prefix: false,
                            arg: Box::new(expr),
                        });
                    }
                    if matches!(self.peek_kind(), TokenKind::MinusMinus) {
                        self.advance();
                        return Ok(Expr::Update {
                            op: UpdateOp::Dec,
                            prefix: false,
                            arg: Box::new(expr),
                        });
                    }
                }
                Ok(expr)
            }
        }
    }

    fn parse_left_hand_side(&mut self, allow_call: bool) -> Result<Expr, ParseError> {
        let mut expr = if matches!(self.peek_kind(), TokenKind::New) {
            self.advance();
            let callee = self.parse_left_hand_side(false)?;
            let args = if matches!(self.peek_kind(), TokenKind::LParen) {
                self.parse_call_args()?
            } else {
                Vec::new()
            };
            Expr::New {
                callee: Box::new(callee),
                args,
            }
        } else {
            self.parse_primary_expr()?
        };

        loop {
            match self.peek_kind() {
                TokenKind::Dot => {
                    self.advance();
                    let property = self.expect_ident_name()?;
                    expr = Expr::Member {
                        object: Box::new(expr),
                        property,
                        optional: false,
                    };
                }
                TokenKind::LBracket => {
                    self.advance();
                    let index = self.parse_expr()?;
                    self.expect(&TokenKind::RBracket)?;
                    expr = Expr::ComputedMember {
                        object: Box::new(expr),
                        index: Box::new(index),
                        optional: false,
                    };
                }
                TokenKind::QuestionDot => {
                    self.advance();
                    if matches!(self.peek_kind(), TokenKind::LBracket) {
                        self.advance();
                        let index = self.parse_expr()?;
                        self.expect(&TokenKind::RBracket)?;
                        expr = Expr::ComputedMember {
                            object: Box::new(expr),
                            index: Box::new(index),
                            optional: true,
                        };
                    } else if matches!(self.peek_kind(), TokenKind::LParen) && allow_call {
                        let args = self.parse_call_args()?;
                        expr = Expr::Call {
                            callee: Box::new(expr),
                            args,
                            optional: true,
                        };
                    } else {
                        let property = self.expect_ident_name()?;
                        expr = Expr::Member {
                            object: Box::new(expr),
                            property,
                            optional: true,
                        };
                    }
                }
                TokenKind::LParen if allow_call => {
                    let args = self.parse_call_args()?;
                    expr = Expr::Call {
                        callee: Box::new(expr),
                        args,
                        optional: false,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_call_args(&mut self) -> Result<Vec<CallArg>, ParseError> {
        self.expect(&TokenKind::LParen)?;
        let mut args = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RParen | TokenKind::Eof) {
            if matches!(self.peek_kind(), TokenKind::Spread) {
                self.advance();
                args.push(CallArg::Spread(self.parse_assignment_expr(true)?));
            } else {
                args.push(CallArg::Expr(self.parse_assignment_expr(true)?));
            }
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RParen)?;
        Ok(args)
    }

    fn parse_primary_expr(&mut self) -> Result<Expr, ParseError> {
        match self.peek_kind().clone() {
            TokenKind::Null => {
                self.advance();
                Ok(Expr::Null)
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr::Bool(true))
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr::Bool(false))
            }
            TokenKind::Number(n) => {
                self.advance();
                Ok(Expr::Number(n))
            }
            TokenKind::String(s) => {
                self.advance();
                Ok(Expr::String(s))
            }
            TokenKind::RegExp { pattern, flags } => {
                self.advance();
                Ok(Expr::RegExp { pattern, flags })
            }
            TokenKind::TemplateNoSub(s) => {
                self.advance();
                Ok(Expr::String(s))
            }
            TokenKind::TemplateHead(head) => {
                self.advance();
                let mut quasis = vec![head];
                let mut exprs = Vec::new();
                loop {
                    exprs.push(self.parse_expr()?);
                    match self.advance().kind {
                        TokenKind::TemplateMiddle(mid) => quasis.push(mid),
                        TokenKind::TemplateTail(tail) => {
                            quasis.push(tail);
                            break;
                        }
                        other => {
                            return Err(self.err(format!(
                                "Expected template continuation, found {other:?}"
                            )));
                        }
                    }
                }
                Ok(Expr::Template { quasis, exprs })
            }
            TokenKind::This => {
                self.advance();
                Ok(Expr::This)
            }
            TokenKind::Super => {
                self.advance();
                if matches!(self.peek_kind(), TokenKind::Dot) {
                    self.advance();
                    Ok(Expr::SuperProp(self.expect_ident_name()?))
                } else {
                    Ok(Expr::SuperProp("constructor".into()))
                }
            }
            TokenKind::Ident(s) => {
                self.advance();
                Ok(Expr::Ident(s))
            }
            TokenKind::Async
                if matches!(self.peek_at(1), TokenKind::Function)
                    && !self.tokens.get(self.pos + 1).is_some_and(|t| t.had_newline) =>
            {
                self.advance();
                Ok(Expr::Function(self.parse_function_decl(true, false)?))
            }
            TokenKind::Async | TokenKind::Of | TokenKind::From | TokenKind::As | TokenKind::Static => {
                Ok(Expr::Ident(self.expect_binding_ident()?))
            }
            TokenKind::Function => Ok(Expr::Function(self.parse_function_decl(false, false)?)),
            TokenKind::Class => Ok(Expr::Class(self.parse_class(false)?)),
            TokenKind::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            TokenKind::Import if matches!(self.peek_at(1), TokenKind::LParen) => {
                self.advance(); // 'import'
                self.advance(); // '('
                let spec = self.parse_assignment_expr(true)?;
                // Allow optional trailing comma or import attributes second arg
                if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                    if !matches!(self.peek_kind(), TokenKind::RParen) {
                        let _ = self.parse_assignment_expr(true)?;
                        if matches!(self.peek_kind(), TokenKind::Comma) {
                            self.advance();
                        }
                    }
                }
                self.expect(&TokenKind::RParen)?;
                Ok(Expr::DynamicImport(Box::new(spec)))
            }
            TokenKind::Import if matches!(self.peek_at(1), TokenKind::Dot) => {
                if !self.is_module {
                    return Err(self.err("'import.meta' is only valid inside an ES module"));
                }
                self.advance(); // 'import'
                self.advance(); // '.'
                let prop = self.expect_ident_name()?;
                if prop != "meta" {
                    return Err(self.err(format!("Unexpected meta property 'import.{prop}'")));
                }
                Ok(Expr::ImportMeta)
            }
            TokenKind::LBracket => self.parse_array_literal(),
            TokenKind::LBrace => self.parse_object_literal(),
            other => Err(self.err(format!("Unexpected token {other:?} in expression"))),
        }
    }

    fn parse_array_literal(&mut self) -> Result<Expr, ParseError> {
        self.expect(&TokenKind::LBracket)?;
        let mut elems = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBracket | TokenKind::Eof) {
            if matches!(self.peek_kind(), TokenKind::Comma) {
                elems.push(ArrayElement::Hole);
                self.advance();
                continue;
            }
            if matches!(self.peek_kind(), TokenKind::Spread) {
                self.advance();
                elems.push(ArrayElement::Spread(self.parse_assignment_expr(true)?));
            } else {
                elems.push(ArrayElement::Expr(self.parse_assignment_expr(true)?));
            }
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RBracket)?;
        Ok(Expr::Array(elems))
    }

    fn parse_object_literal(&mut self) -> Result<Expr, ParseError> {
        self.expect(&TokenKind::LBrace)?;
        let mut props = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            if matches!(self.peek_kind(), TokenKind::Spread) {
                self.advance();
                props.push(ObjProp::Spread(self.parse_assignment_expr(true)?));
            } else {
                let is_async = matches!(self.peek_kind(), TokenKind::Async)
                    && !matches!(
                        self.peek_at(1),
                        TokenKind::Colon | TokenKind::Comma | TokenKind::RBrace | TokenKind::LParen
                    );
                if is_async {
                    self.advance();
                }
                let accessor_kind = if !is_async
                    && matches!(self.peek_kind(), TokenKind::Ident(s) if s == "get" || s == "set")
                    && !matches!(
                        self.peek_at(1),
                        TokenKind::Colon | TokenKind::Comma | TokenKind::RBrace | TokenKind::LParen
                    ) {
                    if let TokenKind::Ident(s) = self.advance().kind {
                        Some(s)
                    } else {
                        None
                    }
                } else {
                    None
                };

                let key = self.parse_prop_key()?;
                if let Some(acc) = accessor_kind {
                    let params = self.parse_params()?;
                    let body = self.parse_block_body()?;
                    let func = FunctionDecl {
                        name: None,
                        params,
                        body,
                        is_async: false,
                        is_arrow: false,
                    };
                    if acc == "get" {
                        props.push(ObjProp::Getter { key, func });
                    } else {
                        props.push(ObjProp::Setter { key, func });
                    }
                } else if matches!(self.peek_kind(), TokenKind::LParen) {
                    let params = self.parse_params()?;
                    let body = self.parse_block_body()?;
                    props.push(ObjProp::Property {
                        key,
                        value: Expr::Function(FunctionDecl {
                            name: None,
                            params,
                            body,
                            is_async,
                            is_arrow: false,
                        }),
                    });
                } else if matches!(self.peek_kind(), TokenKind::Colon) {
                    self.advance();
                    let value = self.parse_assignment_expr(true)?;
                    props.push(ObjProp::Property { key, value });
                } else if let PropKey::Ident(ref name) = key {
                    props.push(ObjProp::Property {
                        key: PropKey::Ident(name.clone()),
                        value: Expr::Ident(name.clone()),
                    });
                } else {
                    return Err(self.err("Expected ':' after property key"));
                }
            }
            if matches!(self.peek_kind(), TokenKind::Comma) {
                self.advance();
            } else {
                break;
            }
        }
        self.expect(&TokenKind::RBrace)?;
        Ok(Expr::Object(props))
    }
}
