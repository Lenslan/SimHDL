use crate::ast::*;
use crate::diag::{Diagnostic, DiagnosticBag};
use crate::lexer::{lex, Token, TokenKind};
use crate::span::{FileId, Span};

pub fn parse(tokens: &[Token], diags: &mut DiagnosticBag) -> FileAst {
    let eof_span = tokens
        .last()
        .map(|t| Span::new(t.span.file, t.span.end, t.span.end))
        .unwrap_or_default();
    let eof_token = Token {
        kind: TokenKind::Eof,
        span: eof_span,
    };
    let mut parser = Parser {
        tokens,
        pos: 0,
        eof_token,
        last_span: tokens.first().map(|t| t.span).unwrap_or(eof_span),
        diags,
    };
    parser.parse_file()
}

pub fn parse_str(file: FileId, src: &str, diags: &mut DiagnosticBag) -> FileAst {
    let tokens = lex(file, src, diags);
    parse(&tokens, diags)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    eof_token: Token,
    last_span: Span,
    diags: &'a mut DiagnosticBag,
}

impl<'a> Parser<'a> {
    // -------------------------------------------------------------------------
    // Token navigation & comment trivia helpers
    // -------------------------------------------------------------------------

    fn is_comment_token(kind: &TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Comment(_) | TokenKind::TrailingComment(_)
        )
    }

    /// Drain consecutive leading `//` comments (and any stray unconsumed trailing comments)
    /// at the exact current token position.
    fn take_comments(&mut self) -> Vec<String> {
        let mut comments = Vec::new();
        while let Some(tok) = self.tokens.get(self.pos) {
            match &tok.kind {
                TokenKind::Comment(s) | TokenKind::TrailingComment(s) => {
                    comments.push(s.clone());
                    self.pos += 1;
                }
                _ => break,
            }
        }
        comments
    }

    /// Consume a single same-line trailing comment at the exact current token position.
    /// Never consumes standalone `TokenKind::Comment` (which belongs to the next item).
    fn take_trailing_comment(&mut self) -> Option<String> {
        if let Some(Token {
            kind: TokenKind::TrailingComment(s),
            ..
        }) = self.tokens.get(self.pos)
        {
            let s = s.clone();
            self.pos += 1;
            Some(s)
        } else {
            None
        }
    }

    /// Skip inline comments transparently without collecting them.
    fn skip_comments(&mut self) {
        while let Some(tok) = self.tokens.get(self.pos) {
            if Self::is_comment_token(&tok.kind) {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    /// Peek the `offset`-th non-comment token at or after `self.pos` without mutating `self.pos`.
    fn peek_non_comment(&self, mut offset: usize) -> &Token {
        let mut idx = self.pos;
        while let Some(tok) = self.tokens.get(idx) {
            if !Self::is_comment_token(&tok.kind) {
                if offset == 0 {
                    return tok;
                }
                offset -= 1;
            }
            idx += 1;
        }
        &self.eof_token
    }

    fn peek_kind(&self) -> &TokenKind {
        &self.peek_non_comment(0).kind
    }

    fn peek_kind_at(&self, offset: usize) -> &TokenKind {
        &self.peek_non_comment(offset).kind
    }

    fn peek_span(&self) -> Span {
        self.peek_non_comment(0).span
    }

    fn at(&self, kind: &TokenKind) -> bool {
        self.peek_kind() == kind
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek_kind(), TokenKind::Eof)
    }

    /// Advance past any inline comments and consume one token.
    /// Does NOT skip comments that appear *after* the consumed token.
    fn bump(&mut self) -> Token {
        self.skip_comments();
        if let Some(tok) = self.tokens.get(self.pos) {
            let tok = tok.clone();
            if !matches!(tok.kind, TokenKind::Eof) {
                self.pos += 1;
            }
            self.last_span = tok.span;
            tok
        } else {
            self.last_span = self.eof_token.span;
            self.eof_token.clone()
        }
    }

    fn eat(&mut self, expected: &TokenKind) -> Option<Span> {
        if self.at(expected) {
            Some(self.bump().span)
        } else {
            None
        }
    }

    fn error(&mut self, msg: impl Into<String>, span: Span) {
        self.diags.push(Diagnostic::error("E002", msg, span));
    }

    fn expect(&mut self, expected: &TokenKind) -> Option<Span> {
        if let Some(sp) = self.eat(expected) {
            Some(sp)
        } else {
            let found = describe_token(self.peek_kind());
            let span = self.peek_span();
            self.error(
                format!("expected {}, found {}", describe_token(expected), found),
                span,
            );
            None
        }
    }

    fn expect_ident(&mut self) -> Option<(String, Span)> {
        if matches!(self.peek_kind(), TokenKind::Ident(_)) {
            let tok = self.bump();
            if let TokenKind::Ident(name) = tok.kind {
                return Some((name, tok.span));
            }
        }
        let found = describe_token(self.peek_kind());
        let span = self.peek_span();
        self.error(format!("expected identifier, found {found}"), span);
        None
    }

    fn expect_str(&mut self) -> Option<(String, Span)> {
        if matches!(self.peek_kind(), TokenKind::Str(_)) {
            let tok = self.bump();
            if let TokenKind::Str(s) = tok.kind {
                return Some((s, tok.span));
            }
        }
        let found = describe_token(self.peek_kind());
        let span = self.peek_span();
        self.error(format!("expected string literal, found {found}"), span);
        None
    }

    // -------------------------------------------------------------------------
    // Error recovery synchronization
    // -------------------------------------------------------------------------

    fn sync_to_stmt_end(&mut self) {
        while !self.at_eof() {
            match self.peek_kind() {
                TokenKind::Semi => {
                    self.bump();
                    return;
                }
                TokenKind::RBrace => return,
                _ => {
                    self.bump();
                }
            }
        }
    }

    fn sync_to_top_item(&mut self) {
        while !self.at_eof() {
            match self.peek_kind() {
                TokenKind::KwImport
                | TokenKind::KwConst
                | TokenKind::KwEnum
                | TokenKind::KwBundle
                | TokenKind::KwModule => return,
                TokenKind::Semi | TokenKind::RBrace => {
                    self.bump();
                    return;
                }
                _ => {
                    self.bump();
                }
            }
        }
    }

    fn sync_in_delim_list(&mut self, close: &TokenKind) {
        while !self.at_eof() {
            if self.at(close) || self.at(&TokenKind::RBrace) {
                return;
            }
            if self.at(&TokenKind::Comma) {
                self.bump();
                return;
            }
            if self.at(&TokenKind::Semi) {
                return;
            }
            self.bump();
        }
    }

    // -------------------------------------------------------------------------
    // File & Top-level items
    // -------------------------------------------------------------------------

    fn parse_file(&mut self) -> FileAst {
        let mut imports = Vec::new();
        let mut items = Vec::new();

        while !self.at_eof() {
            let before = self.pos;
            let comments = self.take_comments();
            if self.at_eof() {
                break;
            }
            match self.peek_kind() {
                TokenKind::KwImport => {
                    if let Some(imp) = self.parse_import_decl() {
                        imports.push(imp);
                    }
                }
                TokenKind::KwConst => {
                    if let Some(c) = self.parse_const_decl(comments) {
                        items.push(TopItem::Const(c));
                    }
                }
                TokenKind::KwEnum => {
                    if let Some(e) = self.parse_enum_decl(comments) {
                        items.push(TopItem::Enum(e));
                    }
                }
                TokenKind::KwBundle => {
                    if let Some(b) = self.parse_bundle_decl(comments) {
                        items.push(TopItem::Bundle(b));
                    }
                }
                TokenKind::KwModule => {
                    if let Some(m) = self.parse_module_decl(comments) {
                        items.push(TopItem::Module(m));
                    }
                }
                _ => {
                    let found = describe_token(self.peek_kind());
                    let span = self.peek_span();
                    self.error(
                        format!(
                            "expected top-level declaration (`import`, `const`, `enum`, `bundle`, or `module`), found {found}"
                        ),
                        span,
                    );
                    self.bump();
                    self.sync_to_top_item();
                }
            }
            if self.pos == before {
                self.bump();
            }
        }

        FileAst { imports, items }
    }

    fn parse_import_decl(&mut self) -> Option<ImportDecl> {
        let start = self.bump().span; // KwImport
        let Some((path, _)) = self.expect_str() else {
            self.sync_to_stmt_end();
            return None;
        };
        let alias = if self.eat(&TokenKind::KwAs).is_some() {
            match self.expect_ident() {
                Some((a, _)) => Some(a),
                None => {
                    self.sync_to_stmt_end();
                    return None;
                }
            }
        } else {
            None
        };
        let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
            self.sync_to_stmt_end();
            self.last_span
        });
        Some(ImportDecl {
            path,
            alias,
            span: start.merge(end),
        })
    }

    fn parse_const_decl(&mut self, comments: Vec<String>) -> Option<ConstDecl> {
        let start = self.bump().span; // KwConst
        let Some((name, _)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        if self.eat(&TokenKind::Colon).is_some() {
            match self.peek_kind() {
                TokenKind::KwUsize | TokenKind::KwBool => {
                    self.bump();
                }
                _ => {
                    let found = describe_token(self.peek_kind());
                    let span = self.peek_span();
                    self.error(
                        format!("expected `usize` or `Bool` in `const` type annotation, found {found}"),
                        span,
                    );
                    self.sync_to_stmt_end();
                    return None;
                }
            }
        }
        if self.expect(&TokenKind::Eq).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let Some(value) = self.parse_expr(false) else {
            self.sync_to_stmt_end();
            return None;
        };
        let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
            self.sync_to_stmt_end();
            self.last_span
        });
        let trailing_comment = self.take_trailing_comment();
        Some(ConstDecl {
            name,
            value,
            comments,
            trailing_comment,
            span: start.merge(end),
        })
    }

    fn parse_enum_decl(&mut self, comments: Vec<String>) -> Option<EnumDecl> {
        let start = self.bump().span; // KwEnum
        let Some((name, _)) = self.expect_ident() else {
            self.sync_to_top_item();
            return None;
        };
        let width = if self.eat(&TokenKind::Colon).is_some() {
            if self.expect(&TokenKind::KwUInt).is_none() || self.expect(&TokenKind::Lt).is_none() {
                self.sync_to_top_item();
                return None;
            }
            let Some(w) = self.parse_expr(true) else {
                self.sync_to_top_item();
                return None;
            };
            if self.expect(&TokenKind::Gt).is_none() {
                self.sync_to_top_item();
                return None;
            }
            Some(w)
        } else {
            None
        };

        if self.expect(&TokenKind::LBrace).is_none() {
            self.sync_to_top_item();
            return None;
        }

        let mut variants = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let before = self.pos;
            let var_comments = self.take_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let Some((var_name, var_start)) = self.expect_ident() else {
                self.sync_in_delim_list(&TokenKind::RBrace);
                if self.pos == before {
                    self.bump();
                }
                continue;
            };
            let value = if self.eat(&TokenKind::Eq).is_some() {
                self.parse_expr(false)
            } else {
                None
            };
            let var_end = value.as_ref().map(|e| e.span).unwrap_or(var_start);
            let mut trailing_comment = self.take_trailing_comment();
            let had_comma = self.eat(&TokenKind::Comma).is_some();
            if had_comma && trailing_comment.is_none() {
                trailing_comment = self.take_trailing_comment();
            }
            variants.push(EnumVariant {
                name: var_name,
                value,
                comments: var_comments,
                trailing_comment,
                span: var_start.merge(var_end),
            });
            if !had_comma && !self.at(&TokenKind::RBrace) {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected `,` or `}}` after enum variant, found {found}"),
                    span,
                );
                self.sync_in_delim_list(&TokenKind::RBrace);
            }
            if self.pos == before {
                self.bump();
            }
        }

        let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
        Some(EnumDecl {
            name,
            width,
            variants,
            comments,
            span: start.merge(end),
        })
    }

    fn parse_param_list(&mut self) -> Vec<ParamDecl> {
        let mut params = Vec::new();
        if self.eat(&TokenKind::Lt).is_none() {
            return params;
        }
        while !self.at(&TokenKind::Gt) && !self.at_eof() {
            let before = self.pos;
            let Some((name, p_start)) = self.expect_ident() else {
                self.sync_in_delim_list(&TokenKind::Gt);
                if self.pos == before {
                    self.bump();
                }
                continue;
            };
            if self.expect(&TokenKind::Colon).is_none() || self.expect(&TokenKind::KwUsize).is_none()
            {
                self.sync_in_delim_list(&TokenKind::Gt);
                if self.pos == before {
                    self.bump();
                }
                continue;
            }
            let default = if self.eat(&TokenKind::Eq).is_some() {
                self.parse_expr(true)
            } else {
                None
            };
            let p_end = default.as_ref().map(|e| e.span).unwrap_or(self.last_span);
            params.push(ParamDecl {
                name,
                default,
                span: p_start.merge(p_end),
            });
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
            if self.pos == before {
                self.bump();
            }
        }
        self.expect(&TokenKind::Gt);
        params
    }

    fn parse_port_dir(&mut self) -> Option<(PortDir, Span)> {
        let dir = match self.peek_kind() {
            TokenKind::KwIn => PortDir::In,
            TokenKind::KwOut => PortDir::Out,
            TokenKind::KwMaster => PortDir::Master,
            TokenKind::KwSlave => PortDir::Slave,
            _ => {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected port direction (`in`, `out`, `master`, or `slave`), found {found}"),
                    span,
                );
                return None;
            }
        };
        let span = self.bump().span;
        Some((dir, span))
    }

    fn parse_bundle_decl(&mut self, comments: Vec<String>) -> Option<BundleDecl> {
        let start = self.bump().span; // KwBundle
        let Some((name, _)) = self.expect_ident() else {
            self.sync_to_top_item();
            return None;
        };
        let params = self.parse_param_list();
        if self.expect(&TokenKind::LBrace).is_none() {
            self.sync_to_top_item();
            return None;
        }

        let mut fields = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let before = self.pos;
            let field_comments = self.take_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let Some((field_name, field_start)) = self.expect_ident() else {
                self.sync_in_delim_list(&TokenKind::RBrace);
                if self.pos == before {
                    self.bump();
                }
                continue;
            };
            if self.expect(&TokenKind::Colon).is_none() {
                self.sync_in_delim_list(&TokenKind::RBrace);
                continue;
            }
            let Some((dir, _)) = self.parse_port_dir() else {
                self.sync_in_delim_list(&TokenKind::RBrace);
                continue;
            };
            let Some((ty, ty_span)) = self.parse_type_expr() else {
                self.sync_in_delim_list(&TokenKind::RBrace);
                continue;
            };
            let mut trailing_comment = self.take_trailing_comment();
            let had_comma = self.eat(&TokenKind::Comma).is_some();
            if had_comma && trailing_comment.is_none() {
                trailing_comment = self.take_trailing_comment();
            }
            fields.push(BundleFieldDecl {
                name: field_name,
                dir,
                ty,
                ty_span,
                comments: field_comments,
                trailing_comment,
                span: field_start.merge(ty_span),
            });
            if !had_comma && !self.at(&TokenKind::RBrace) {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected `,` or `}}` after bundle field, found {found}"),
                    span,
                );
                self.sync_in_delim_list(&TokenKind::RBrace);
            }
            if self.pos == before {
                self.bump();
            }
        }

        let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
        Some(BundleDecl {
            name,
            params,
            fields,
            comments,
            span: start.merge(end),
        })
    }

    fn parse_module_decl(&mut self, comments: Vec<String>) -> Option<ModuleDecl> {
        let start = self.bump().span; // KwModule
        let Some((name, _)) = self.expect_ident() else {
            self.sync_to_top_item();
            return None;
        };
        let params = self.parse_param_list();

        if self.expect(&TokenKind::LParen).is_none() {
            self.sync_to_top_item();
            return None;
        }

        let mut ports = Vec::new();
        while !self.at(&TokenKind::RParen) && !self.at_eof() {
            let before = self.pos;
            let port_comments = self.take_comments();
            if self.at(&TokenKind::RParen) || self.at_eof() {
                break;
            }
            let Some((port_name, port_start)) = self.expect_ident() else {
                self.sync_in_delim_list(&TokenKind::RParen);
                if self.pos == before {
                    self.bump();
                }
                continue;
            };
            if self.expect(&TokenKind::Colon).is_none() {
                self.sync_in_delim_list(&TokenKind::RParen);
                continue;
            }
            let Some((dir, _)) = self.parse_port_dir() else {
                self.sync_in_delim_list(&TokenKind::RParen);
                continue;
            };
            let Some((ty, ty_span)) = self.parse_type_expr() else {
                self.sync_in_delim_list(&TokenKind::RParen);
                continue;
            };
            let mut trailing_comment = self.take_trailing_comment();
            let had_comma = self.eat(&TokenKind::Comma).is_some();
            if had_comma && trailing_comment.is_none() {
                trailing_comment = self.take_trailing_comment();
            }
            ports.push(PortDecl {
                name: port_name,
                dir,
                ty,
                ty_span,
                comments: port_comments,
                trailing_comment,
                span: port_start.merge(ty_span),
            });
            if !had_comma && !self.at(&TokenKind::RParen) {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected `,` or `)` after port declaration, found {found}"),
                    span,
                );
                self.sync_in_delim_list(&TokenKind::RParen);
            }
            if self.pos == before {
                self.bump();
            }
        }
        self.expect(&TokenKind::RParen);

        let (items, end) = self.parse_module_item_block();
        Some(ModuleDecl {
            name,
            params,
            ports,
            items,
            comments,
            span: start.merge(end),
        })
    }

    // -------------------------------------------------------------------------
    // Types
    // -------------------------------------------------------------------------

    fn parse_type_expr(&mut self) -> Option<(TypeExpr, Span)> {
        match self.peek_kind().clone() {
            TokenKind::KwBool => {
                let sp = self.bump().span;
                Some((TypeExpr::Bool, sp))
            }
            TokenKind::KwClock => {
                let sp = self.bump().span;
                Some((TypeExpr::Clock, sp))
            }
            TokenKind::KwBits => {
                let start = self.bump().span;
                self.expect(&TokenKind::Lt)?;
                let w = self.parse_expr(true)?;
                let end = self.expect(&TokenKind::Gt)?;
                Some((TypeExpr::Bits(Box::new(w)), start.merge(end)))
            }
            TokenKind::KwUInt => {
                let start = self.bump().span;
                self.expect(&TokenKind::Lt)?;
                let w = self.parse_expr(true)?;
                let end = self.expect(&TokenKind::Gt)?;
                Some((TypeExpr::UInt(Box::new(w)), start.merge(end)))
            }
            TokenKind::KwSInt => {
                let start = self.bump().span;
                self.expect(&TokenKind::Lt)?;
                let w = self.parse_expr(true)?;
                let end = self.expect(&TokenKind::Gt)?;
                Some((TypeExpr::SInt(Box::new(w)), start.merge(end)))
            }
            TokenKind::KwReset => self.parse_reset_type(),
            TokenKind::KwVec => {
                let start = self.bump().span;
                self.expect(&TokenKind::Lt)?;
                let (elem, _) = self.parse_type_expr()?;
                self.expect(&TokenKind::Comma)?;
                let len = self.parse_expr(true)?;
                let end = self.expect(&TokenKind::Gt)?;
                Some((TypeExpr::Vec(Box::new(elem), Box::new(len)), start.merge(end)))
            }
            TokenKind::Ident(name) => {
                let start = self.bump().span;
                if self.eat(&TokenKind::Lt).is_some() {
                    let (args, end) = self.parse_angle_expr_args();
                    Some((TypeExpr::Named { name, args }, start.merge(end)))
                } else {
                    Some((TypeExpr::Named { name, args: Vec::new() }, start))
                }
            }
            _ => {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(format!("expected type expression, found {found}"), span);
                None
            }
        }
    }

    fn parse_reset_type(&mut self) -> Option<(TypeExpr, Span)> {
        let start = self.bump().span; // KwReset
        self.expect(&TokenKind::LParen)?;

        let mut sync: Option<bool> = None;
        let mut active_high: Option<bool> = None;

        for idx in 0..2 {
            if idx == 1 {
                self.expect(&TokenKind::Comma)?;
            }
            match self.peek_kind() {
                TokenKind::KwAsync => {
                    let sp = self.bump().span;
                    if sync.is_some() {
                        self.error("duplicate sync/async specifier in `Reset(...)`", sp);
                        return None;
                    }
                    sync = Some(false);
                }
                TokenKind::KwSync => {
                    let sp = self.bump().span;
                    if sync.is_some() {
                        self.error("duplicate sync/async specifier in `Reset(...)`", sp);
                        return None;
                    }
                    sync = Some(true);
                }
                TokenKind::KwHigh => {
                    let sp = self.bump().span;
                    if active_high.is_some() {
                        self.error("duplicate polarity specifier in `Reset(...)`", sp);
                        return None;
                    }
                    active_high = Some(true);
                }
                TokenKind::KwLow => {
                    let sp = self.bump().span;
                    if active_high.is_some() {
                        self.error("duplicate polarity specifier in `Reset(...)`", sp);
                        return None;
                    }
                    active_high = Some(false);
                }
                _ => {
                    let found = describe_token(self.peek_kind());
                    let span = self.peek_span();
                    self.error(
                        format!(
                            "expected `async`, `sync`, `high`, or `low` in `Reset(...)`, found {found}"
                        ),
                        span,
                    );
                    return None;
                }
            }
        }

        let end = self.expect(&TokenKind::RParen)?;
        Some((
            TypeExpr::Reset {
                sync: sync.unwrap_or(false),
                active_high: active_high.unwrap_or(true),
            },
            start.merge(end),
        ))
    }

    fn parse_angle_expr_args(&mut self) -> (Vec<Expr>, Span) {
        let mut args = Vec::new();
        while !self.at(&TokenKind::Gt) && !self.at_eof() {
            let before = self.pos;
            if let Some(expr) = self.parse_expr(true) {
                args.push(expr);
            } else {
                self.sync_in_delim_list(&TokenKind::Gt);
                if self.pos == before {
                    self.bump();
                }
                continue;
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
            if self.pos == before {
                self.bump();
            }
        }
        let end = self.expect(&TokenKind::Gt).unwrap_or(self.last_span);
        (args, end)
    }

    // -------------------------------------------------------------------------
    // Module items
    // -------------------------------------------------------------------------

    fn parse_module_item_block(&mut self) -> (Vec<ModuleItem>, Span) {
        if self.expect(&TokenKind::LBrace).is_none() {
            return (Vec::new(), self.last_span);
        }
        let mut items = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let before = self.pos;
            let comments = self.take_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            if let Some(item) = self.parse_module_item(comments) {
                items.push(item);
            }
            if self.pos == before {
                self.bump();
            }
        }
        let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
        (items, end)
    }

    fn parse_module_item(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        match self.peek_kind() {
            TokenKind::KwDomain => self.parse_domain_decl(comments),
            TokenKind::KwOn => self.parse_on_domain(comments),
            TokenKind::KwConst => self.parse_const_decl(comments).map(ModuleItem::Const),
            TokenKind::KwInst => self.parse_inst_decl(comments),
            TokenKind::KwArea => self.parse_area_item(comments),
            TokenKind::KwFor => self.parse_for_item(comments),
            TokenKind::KwGen => self.parse_gen_if_item(comments),
            TokenKind::Ident(_) if matches!(self.peek_kind_at(1), TokenKind::Colon) => {
                self.parse_signal_decl(comments)
            }
            _ => self.parse_stmt(comments).map(ModuleItem::Stmt),
        }
    }

    fn parse_domain_decl(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let start = self.bump().span; // KwDomain
        let Some((name, _)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        if self.expect(&TokenKind::LParen).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let Some((clk, _)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        let rst = if self.eat(&TokenKind::Comma).is_some() {
            match self.expect_ident() {
                Some((r, _)) => Some(r),
                None => {
                    self.sync_to_stmt_end();
                    return None;
                }
            }
        } else {
            None
        };
        if self.expect(&TokenKind::RParen).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
            self.sync_to_stmt_end();
            self.last_span
        });
        let trailing_comment = self.take_trailing_comment();
        Some(ModuleItem::Domain {
            name,
            clk,
            rst,
            comments,
            trailing_comment,
            span: start.merge(end),
        })
    }

    fn parse_on_domain(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let start = self.bump().span; // KwOn
        let Some((domain, _)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        let (items, end) = self.parse_module_item_block();
        Some(ModuleItem::OnDomain {
            domain,
            items,
            comments,
            span: start.merge(end),
        })
    }

    fn parse_signal_decl(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let Some((name, start)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        if self.expect(&TokenKind::Colon).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let Some((ty, ty_span)) = self.parse_type_expr() else {
            self.sync_to_stmt_end();
            return None;
        };

        if self.eat(&TokenKind::Eq).is_some() {
            let Some(expr) = self.parse_expr(false) else {
                self.sync_to_stmt_end();
                return None;
            };
            if matches!(
                self.peek_kind(),
                TokenKind::KwInit | TokenKind::KwNext | TokenKind::KwNextWhen
            ) || matches!(self.peek_kind(), TokenKind::Ident(s) if s == "asReg")
            {
                let span = self.peek_span();
                self.error(
                    "cannot combine combinational `= expr` binding with register clauses (`asReg`, `init`, `next`, `next_when`)",
                    span,
                );
                self.sync_to_stmt_end();
                return None;
            }
            let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
                self.sync_to_stmt_end();
                self.last_span
            });
            let trailing_comment = self.take_trailing_comment();
            return Some(ModuleItem::Signal {
                name,
                ty,
                ty_span,
                init_expr: Some(expr),
                as_reg: false,
                next: None,
                init: None,
                comments,
                trailing_comment,
                span: start.merge(end),
            });
        }

        let mut as_reg = false;
        let mut next: Option<RegNext> = None;
        let mut init: Option<Expr> = None;

        loop {
            match self.peek_kind() {
                TokenKind::KwInit => {
                    let clause_start = self.bump().span;
                    if self.expect(&TokenKind::LParen).is_none() {
                        self.sync_to_stmt_end();
                        return None;
                    }
                    let val = self.parse_expr(false);
                    let clause_end = self.expect(&TokenKind::RParen).unwrap_or(self.last_span);
                    if init.is_some() {
                        self.error(
                            "duplicate `init` clause in signal declaration",
                            clause_start.merge(clause_end),
                        );
                    } else if let Some(v) = val {
                        init = Some(v);
                    }
                }
                TokenKind::KwNext => {
                    let clause_start = self.bump().span;
                    if self.expect(&TokenKind::LParen).is_none() {
                        self.sync_to_stmt_end();
                        return None;
                    }
                    let val = self.parse_expr(false);
                    let clause_end = self.expect(&TokenKind::RParen).unwrap_or(self.last_span);
                    if next.is_some() {
                        self.error(
                            "duplicate `next`/`next_when` clause in signal declaration",
                            clause_start.merge(clause_end),
                        );
                    } else if let Some(v) = val {
                        next = Some(RegNext::Next(v));
                    }
                }
                TokenKind::KwNextWhen => {
                    let clause_start = self.bump().span;
                    if self.expect(&TokenKind::LParen).is_none() {
                        self.sync_to_stmt_end();
                        return None;
                    }
                    let cond = self.parse_expr(false);
                    let has_comma = self.expect(&TokenKind::Comma).is_some();
                    let val = if has_comma {
                        self.parse_expr(false)
                    } else {
                        None
                    };
                    let clause_end = self.expect(&TokenKind::RParen).unwrap_or(self.last_span);
                    if next.is_some() {
                        self.error(
                            "duplicate `next`/`next_when` clause in signal declaration",
                            clause_start.merge(clause_end),
                        );
                    } else if let (Some(c), Some(v)) = (cond, val) {
                        next = Some(RegNext::NextWhen { cond: c, val: v });
                    }
                }
                TokenKind::Ident(s) if s == "asReg" => {
                    let clause_start = self.bump().span;
                    if self.expect(&TokenKind::LParen).is_none() {
                        self.sync_to_stmt_end();
                        return None;
                    }
                    let clause_end = self.expect(&TokenKind::RParen).unwrap_or(self.last_span);
                    if as_reg {
                        self.error(
                            "duplicate `asReg()` clause in signal declaration",
                            clause_start.merge(clause_end),
                        );
                    } else {
                        as_reg = true;
                    }
                }
                _ => break,
            }
        }

        if self.at(&TokenKind::Eq) {
            let span = self.peek_span();
            self.error(
                "cannot combine register clauses (`asReg`, `init`, `next`, `next_when`) with combinational `= expr` binding",
                span,
            );
            self.sync_to_stmt_end();
            return None;
        }

        let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
            self.sync_to_stmt_end();
            self.last_span
        });
        let trailing_comment = self.take_trailing_comment();
        Some(ModuleItem::Signal {
            name,
            ty,
            ty_span,
            init_expr: None,
            as_reg,
            next,
            init,
            comments,
            trailing_comment,
            span: start.merge(end),
        })
    }

    fn parse_inst_decl(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let start = self.bump().span; // KwInst
        let Some((name, _)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        if self.expect(&TokenKind::Eq).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let Some((module, _)) = self.expect_ident() else {
            self.sync_to_stmt_end();
            return None;
        };
        let type_args = if self.eat(&TokenKind::Lt).is_some() {
            self.parse_angle_expr_args().0
        } else {
            Vec::new()
        };

        if self.expect(&TokenKind::LParen).is_none() {
            self.sync_to_stmt_end();
            return None;
        }

        let mut bindings = Vec::new();
        while !self.at(&TokenKind::RParen) && !self.at_eof() {
            let before = self.pos;
            let binding_comments = self.take_comments();
            if self.at(&TokenKind::RParen) || self.at_eof() {
                break;
            }
            let Some((port, b_start)) = self.expect_ident() else {
                self.sync_in_delim_list(&TokenKind::RParen);
                if self.pos == before {
                    self.bump();
                }
                continue;
            };
            let binding = match self.peek_kind() {
                TokenKind::Eq => {
                    self.bump();
                    if let Some(expr) = self.parse_expr(false) {
                        let b_span = b_start.merge(expr.span);
                        let mut trailing_comment = self.take_trailing_comment();
                        let had_comma = self.eat(&TokenKind::Comma).is_some();
                        if had_comma && trailing_comment.is_none() {
                            trailing_comment = self.take_trailing_comment();
                        }
                        (
                            PortBinding::Assign {
                                port,
                                expr,
                                comments: binding_comments,
                                trailing_comment,
                                span: b_span,
                            },
                            had_comma,
                        )
                    } else {
                        self.sync_in_delim_list(&TokenKind::RParen);
                        continue;
                    }
                }
                TokenKind::Connect => {
                    self.bump();
                    if let Some(target) = self.parse_expr(false) {
                        let b_span = b_start.merge(target.span);
                        let mut trailing_comment = self.take_trailing_comment();
                        let had_comma = self.eat(&TokenKind::Comma).is_some();
                        if had_comma && trailing_comment.is_none() {
                            trailing_comment = self.take_trailing_comment();
                        }
                        (
                            PortBinding::Connect {
                                port,
                                target,
                                comments: binding_comments,
                                trailing_comment,
                                span: b_span,
                            },
                            had_comma,
                        )
                    } else {
                        self.sync_in_delim_list(&TokenKind::RParen);
                        continue;
                    }
                }
                _ => {
                    let found = describe_token(self.peek_kind());
                    let span = self.peek_span();
                    self.error(
                        format!("expected `=` or `<>` in port binding, found {found}"),
                        span,
                    );
                    self.sync_in_delim_list(&TokenKind::RParen);
                    continue;
                }
            };
            let (binding, had_comma) = binding;
            bindings.push(binding);
            if !had_comma && !self.at(&TokenKind::RParen) {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected `,` or `)` after port binding, found {found}"),
                    span,
                );
                self.sync_in_delim_list(&TokenKind::RParen);
            }
            if self.pos == before {
                self.bump();
            }
        }
        let trailing_body_comments = self.take_comments();
        self.expect(&TokenKind::RParen);

        let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
            self.sync_to_stmt_end();
            self.last_span
        });
        let trailing_comment = self.take_trailing_comment();
        Some(ModuleItem::Inst {
            name,
            module,
            type_args,
            bindings,
            trailing_body_comments,
            comments,
            trailing_comment,
            span: start.merge(end),
        })
    }

    fn parse_area_item(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let start = self.bump().span; // KwArea
        let name = if matches!(self.peek_kind(), TokenKind::Ident(_)) {
            self.expect_ident().map(|(n, _)| n)
        } else {
            None
        };
        let (items, end) = self.parse_module_item_block();
        Some(ModuleItem::Area {
            name,
            items,
            comments,
            span: start.merge(end),
        })
    }

    fn parse_for_header(&mut self) -> Option<(Span, String, Expr, Expr, bool)> {
        let start_span = self.bump().span; // KwFor
        let (var, _) = self.expect_ident()?;
        self.expect(&TokenKind::KwIn)?;
        let start = self.parse_expr(false)?;
        let inclusive = match self.peek_kind() {
            TokenKind::DotDot => {
                self.bump();
                false
            }
            TokenKind::DotDotEq => {
                self.bump();
                true
            }
            _ => {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(format!("expected `..` or `..=` in `for` range, found {found}"), span);
                return None;
            }
        };
        let end = self.parse_expr(false)?;
        Some((start_span, var, start, end, inclusive))
    }

    fn parse_for_item(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let Some((start_span, var, start, end, inclusive)) = self.parse_for_header() else {
            self.sync_to_stmt_end();
            return None;
        };
        let (body, end_span) = self.parse_module_item_block();
        Some(ModuleItem::For {
            var,
            start,
            end,
            inclusive,
            body,
            comments,
            span: start_span.merge(end_span),
        })
    }

    fn parse_gen_if_item(&mut self, comments: Vec<String>) -> Option<ModuleItem> {
        let start = self.bump().span; // KwGen
        if self.expect(&TokenKind::KwIf).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let Some(cond) = self.parse_expr(false) else {
            self.sync_to_stmt_end();
            return None;
        };
        let (then_items, mut end) = self.parse_module_item_block();
        let mut else_comments = Vec::new();
        let else_items = if self.at(&TokenKind::KwElse) {
            let mut ec = self.take_comments();
            self.bump(); // KwElse
            ec.extend(self.take_comments());
            if self.at(&TokenKind::KwGen) {
                match self.parse_gen_if_item(ec) {
                    Some(nested) => {
                        end = self.last_span;
                        vec![nested]
                    }
                    None => Vec::new(),
                }
            } else if self.at(&TokenKind::LBrace) {
                else_comments = ec;
                let (items, else_end) = self.parse_module_item_block();
                end = else_end;
                items
            } else {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected `{{` or `gen if` after `else` in `gen if`, found {found}"),
                    span,
                );
                Vec::new()
            }
        } else {
            Vec::new()
        };

        Some(ModuleItem::GenIf {
            cond,
            then_items,
            else_items,
            else_comments,
            comments,
            span: start.merge(end),
        })
    }

    // -------------------------------------------------------------------------
    // Statements
    // -------------------------------------------------------------------------

    fn parse_stmt_block(&mut self) -> (Vec<Stmt>, Span) {
        if self.expect(&TokenKind::LBrace).is_none() {
            return (Vec::new(), self.last_span);
        }
        let mut stmts = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let before = self.pos;
            let comments = self.take_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            if let Some(stmt) = self.parse_stmt(comments) {
                stmts.push(stmt);
            }
            if self.pos == before {
                self.bump();
            }
        }
        let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
        (stmts, end)
    }

    fn parse_stmt(&mut self, comments: Vec<String>) -> Option<Stmt> {
        match self.peek_kind() {
            TokenKind::KwIf => self.parse_if_stmt(comments),
            TokenKind::KwMatch => self.parse_match_stmt(comments),
            TokenKind::KwFor => self.parse_for_stmt(comments),
            TokenKind::KwGen => self.parse_gen_if_stmt(comments),
            _ => self.parse_assign_or_connect_stmt(comments),
        }
    }

    fn parse_assign_or_connect_stmt(&mut self, comments: Vec<String>) -> Option<Stmt> {
        let Some(lhs) = self.parse_expr(false) else {
            self.sync_to_stmt_end();
            return None;
        };
        let start = lhs.span;
        match self.peek_kind() {
            TokenKind::Eq => {
                self.bump();
                let Some(rhs) = self.parse_expr(false) else {
                    self.sync_to_stmt_end();
                    return None;
                };
                let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
                    self.sync_to_stmt_end();
                    self.last_span
                });
                let trailing_comment = self.take_trailing_comment();
                Some(Stmt::Assign {
                    lhs,
                    rhs,
                    comments,
                    trailing_comment,
                    span: start.merge(end),
                })
            }
            TokenKind::Connect => {
                self.bump();
                let Some(rhs) = self.parse_expr(false) else {
                    self.sync_to_stmt_end();
                    return None;
                };
                let end = self.expect(&TokenKind::Semi).unwrap_or_else(|| {
                    self.sync_to_stmt_end();
                    self.last_span
                });
                let trailing_comment = self.take_trailing_comment();
                Some(Stmt::Connect {
                    lhs,
                    rhs,
                    comments,
                    trailing_comment,
                    span: start.merge(end),
                })
            }
            TokenKind::Semi => {
                let end = self.bump().span;
                let trailing_comment = self.take_trailing_comment();
                if matches!(
                    &lhs.kind,
                    ExprKind::MethodCall { method, .. }
                        if method == "setWhen" || method == "clearWhen"
                ) {
                    Some(Stmt::MethodAction {
                        expr: lhs,
                        comments,
                        trailing_comment,
                        span: start.merge(end),
                    })
                } else {
                    self.error("expected `=` or `<>` after expression", end);
                    None
                }
            }
            _ => {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(format!("expected `=` or `<>` in statement, found {found}"), span);
                self.sync_to_stmt_end();
                None
            }
        }
    }

    fn parse_if_stmt(&mut self, comments: Vec<String>) -> Option<Stmt> {
        let start = self.bump().span; // KwIf
        let Some(cond) = self.parse_expr(false) else {
            self.sync_to_stmt_end();
            return None;
        };
        let (then_body, mut end) = self.parse_stmt_block();
        let mut else_comments = Vec::new();
        let else_body = if self.at(&TokenKind::KwElse) {
            let mut ec = self.take_comments();
            self.bump(); // KwElse
            ec.extend(self.take_comments());
            if self.at(&TokenKind::KwIf) {
                match self.parse_if_stmt(ec) {
                    Some(nested) => {
                        end = self.last_span;
                        vec![nested]
                    }
                    None => Vec::new(),
                }
            } else {
                else_comments = ec;
                let (stmts, else_end) = self.parse_stmt_block();
                end = else_end;
                stmts
            }
        } else {
            Vec::new()
        };
        Some(Stmt::If {
            cond,
            then_body,
            else_body,
            else_comments,
            comments,
            span: start.merge(end),
        })
    }

    fn parse_match_stmt(&mut self, comments: Vec<String>) -> Option<Stmt> {
        let start = self.bump().span; // KwMatch
        let Some(scrutinee) = self.parse_expr(false) else {
            self.sync_to_stmt_end();
            return None;
        };
        if self.expect(&TokenKind::LBrace).is_none() {
            self.sync_to_stmt_end();
            return None;
        }

        let mut arms = Vec::new();
        while !self.at(&TokenKind::RBrace) && !self.at_eof() {
            let before = self.pos;
            let arm_comments = self.take_comments();
            if self.at(&TokenKind::RBrace) || self.at_eof() {
                break;
            }
            let arm_start = self.peek_span();
            let pattern = if matches!(self.peek_kind(), TokenKind::Ident(s) if s == "_")
                && !matches!(
                    self.peek_kind_at(1),
                    TokenKind::ColonColon
                        | TokenKind::LParen
                        | TokenKind::Dot
                        | TokenKind::LBracket
                ) {
                self.bump();
                Pattern::Wildcard
            } else {
                match self.parse_expr(false) {
                    Some(expr) => Pattern::Expr(expr),
                    None => {
                        self.sync_in_delim_list(&TokenKind::RBrace);
                        if self.pos == before {
                            self.bump();
                        }
                        continue;
                    }
                }
            };
            if self.expect(&TokenKind::FatArrow).is_none() {
                self.sync_in_delim_list(&TokenKind::RBrace);
                if self.pos == before {
                    self.bump();
                }
                continue;
            }
            let (body, arm_end) = self.parse_stmt_block();
            let _ = self.eat(&TokenKind::Comma);
            arms.push(MatchArm {
                pattern,
                body,
                comments: arm_comments,
                span: arm_start.merge(arm_end),
            });
            if self.pos == before {
                self.bump();
            }
        }

        let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
        Some(Stmt::Match {
            scrutinee,
            arms,
            comments,
            span: start.merge(end),
        })
    }

    fn parse_for_stmt(&mut self, comments: Vec<String>) -> Option<Stmt> {
        let Some((start_span, var, start, end, inclusive)) = self.parse_for_header() else {
            self.sync_to_stmt_end();
            return None;
        };
        let (body, end_span) = self.parse_stmt_block();
        Some(Stmt::For {
            var,
            start,
            end,
            inclusive,
            body,
            comments,
            span: start_span.merge(end_span),
        })
    }

    fn parse_gen_if_stmt(&mut self, comments: Vec<String>) -> Option<Stmt> {
        let start = self.bump().span; // KwGen
        if self.expect(&TokenKind::KwIf).is_none() {
            self.sync_to_stmt_end();
            return None;
        }
        let Some(cond) = self.parse_expr(false) else {
            self.sync_to_stmt_end();
            return None;
        };
        let (then_body, mut end) = self.parse_stmt_block();
        let mut else_comments = Vec::new();
        let else_body = if self.at(&TokenKind::KwElse) {
            let mut ec = self.take_comments();
            self.bump(); // KwElse
            ec.extend(self.take_comments());
            if self.at(&TokenKind::KwGen) {
                match self.parse_gen_if_stmt(ec) {
                    Some(nested) => {
                        end = self.last_span;
                        vec![nested]
                    }
                    None => Vec::new(),
                }
            } else if self.at(&TokenKind::LBrace) {
                else_comments = ec;
                let (stmts, else_end) = self.parse_stmt_block();
                end = else_end;
                stmts
            } else {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(
                    format!("expected `{{` or `gen if` after `else` in `gen if`, found {found}"),
                    span,
                );
                Vec::new()
            }
        } else {
            Vec::new()
        };
        Some(Stmt::GenIf {
            cond,
            then_body,
            else_body,
            else_comments,
            comments,
            span: start.merge(end),
        })
    }

    // -------------------------------------------------------------------------
    // Pratt Expression Parser (Spec §2.9, 14 precedence levels)
    // -------------------------------------------------------------------------

    fn parse_expr(&mut self, in_angle: bool) -> Option<Expr> {
        self.parse_expr_bp(0, in_angle)
    }

    fn parse_expr_bp(&mut self, min_bp: u8, in_angle: bool) -> Option<Expr> {
        let mut lhs = self.parse_prefix_or_primary(in_angle)?;

        loop {
            // Level 2: Postfix (.field, .method(args), [idx], [hi:lo]) — bp = 25
            match self.peek_kind() {
                TokenKind::Dot => {
                    if 25 < min_bp {
                        break;
                    }
                    self.bump();
                    let (member, member_span) = self.expect_ident()?;
                    if self.eat(&TokenKind::LParen).is_some() {
                        let (args, end) = self.parse_paren_expr_args();
                        let span = lhs.span.merge(end);
                        lhs = Expr::new(
                            ExprKind::MethodCall {
                                base: Box::new(lhs),
                                method: member,
                                args,
                            },
                            span,
                        );
                    } else {
                        let span = lhs.span.merge(member_span);
                        lhs = Expr::new(
                            ExprKind::Field {
                                base: Box::new(lhs),
                                field: member,
                            },
                            span,
                        );
                    }
                    continue;
                }
                TokenKind::LBracket => {
                    if 25 < min_bp {
                        break;
                    }
                    self.bump();
                    let first = self.parse_expr(false)?;
                    if self.eat(&TokenKind::Colon).is_some() {
                        let lo = self.parse_expr(false)?;
                        let end = self.expect(&TokenKind::RBracket).unwrap_or(self.last_span);
                        let span = lhs.span.merge(end);
                        lhs = Expr::new(
                            ExprKind::Slice {
                                base: Box::new(lhs),
                                hi: Box::new(first),
                                lo: Box::new(lo),
                            },
                            span,
                        );
                    } else {
                        let end = self.expect(&TokenKind::RBracket).unwrap_or(self.last_span);
                        let span = lhs.span.merge(end);
                        lhs = Expr::new(
                            ExprKind::Index {
                                base: Box::new(lhs),
                                idx: Box::new(first),
                            },
                            span,
                        );
                    }
                    continue;
                }
                _ => {}
            }

            // Level 14 (lowest): Right-associative ternary `cond ? then_expr : else_expr`
            if self.at(&TokenKind::Question) {
                let l_bp = 1;
                if l_bp < min_bp {
                    break;
                }
                self.bump();
                let then_expr = self.parse_expr_bp(0, in_angle)?;
                self.expect(&TokenKind::Colon)?;
                let else_expr = self.parse_expr_bp(l_bp, in_angle)?;
                let span = lhs.span.merge(else_expr.span);
                lhs = Expr::new(
                    ExprKind::Ternary {
                        cond: Box::new(lhs),
                        then_expr: Box::new(then_expr),
                        else_expr: Box::new(else_expr),
                    },
                    span,
                );
                continue;
            }

            // Levels 4..=13: Left-associative binary operators
            if in_angle && self.at(&TokenKind::Gt) {
                break;
            }
            let Some((op, l_bp, r_bp)) = infix_binding_power(self.peek_kind()) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.bump();
            let rhs = self.parse_expr_bp(r_bp, in_angle)?;
            let span = lhs.span.merge(rhs.span);
            lhs = Expr::new(
                ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            );
        }

        Some(lhs)
    }

    fn parse_prefix_or_primary(&mut self, in_angle: bool) -> Option<Expr> {
        match self.peek_kind().clone() {
            // Level 3: Prefix unary (!, ~, -) — r_bp = 23 (< postfix 25, > mul 21)
            TokenKind::Bang => {
                let start = self.bump().span;
                let expr = self.parse_expr_bp(23, in_angle)?;
                let span = start.merge(expr.span);
                Some(Expr::new(
                    ExprKind::Unary {
                        op: UnaryOp::LogNot,
                        expr: Box::new(expr),
                    },
                    span,
                ))
            }
            TokenKind::Tilde => {
                let start = self.bump().span;
                let expr = self.parse_expr_bp(23, in_angle)?;
                let span = start.merge(expr.span);
                Some(Expr::new(
                    ExprKind::Unary {
                        op: UnaryOp::BitNot,
                        expr: Box::new(expr),
                    },
                    span,
                ))
            }
            TokenKind::Minus => {
                let start = self.bump().span;
                let expr = self.parse_expr_bp(23, in_angle)?;
                let span = start.merge(expr.span);
                Some(Expr::new(
                    ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(expr),
                    },
                    span,
                ))
            }

            // Level 1: Primary expressions
            TokenKind::Int(v) => {
                let sp = self.bump().span;
                Some(Expr::new(ExprKind::Int(v), sp))
            }
            TokenKind::SizedInt(s) => {
                let sp = self.bump().span;
                Some(Expr::new(ExprKind::SizedInt(s), sp))
            }
            TokenKind::KwTrue => {
                let sp = self.bump().span;
                Some(Expr::new(ExprKind::Bool(true), sp))
            }
            TokenKind::KwFalse => {
                let sp = self.bump().span;
                Some(Expr::new(ExprKind::Bool(false), sp))
            }
            TokenKind::Ident(name) => {
                let start = self.bump().span;
                if self.eat(&TokenKind::ColonColon).is_some() {
                    let (variant, end) = self.expect_ident()?;
                    Some(Expr::new(
                        ExprKind::EnumVariant {
                            enum_name: name,
                            variant,
                        },
                        start.merge(end),
                    ))
                } else if self.eat(&TokenKind::LParen).is_some() {
                    let (args, end) = self.parse_paren_expr_args();
                    Some(Expr::new(
                        ExprKind::Call { func: name, args },
                        start.merge(end),
                    ))
                } else {
                    Some(Expr::new(ExprKind::Ident(name), start))
                }
            }
            TokenKind::LParen => {
                let start = self.bump().span;
                let mut inner = self.parse_expr(false)?;
                let end = self.expect(&TokenKind::RParen).unwrap_or(self.last_span);
                inner.span = start.merge(end);
                Some(inner)
            }
            TokenKind::LBrace => self.parse_brace_expr(),
            _ => {
                let found = describe_token(self.peek_kind());
                let span = self.peek_span();
                self.error(format!("expected expression, found {found}"), span);
                None
            }
        }
    }

    fn parse_paren_expr_args(&mut self) -> (Vec<Expr>, Span) {
        let mut args = Vec::new();
        while !self.at(&TokenKind::RParen) && !self.at_eof() {
            let before = self.pos;
            if let Some(expr) = self.parse_expr(false) {
                args.push(expr);
            } else {
                self.sync_in_delim_list(&TokenKind::RParen);
                if self.pos == before {
                    self.bump();
                }
                continue;
            }
            if self.eat(&TokenKind::Comma).is_none() {
                break;
            }
            if self.pos == before {
                self.bump();
            }
        }
        let end = self.expect(&TokenKind::RParen).unwrap_or(self.last_span);
        (args, end)
    }

    /// Parse `{a, b, ...}` concatenation or `{N{a}}` replication.
    fn parse_brace_expr(&mut self) -> Option<Expr> {
        let start = self.bump().span; // LBrace
        self.parse_brace_body(start, true, "empty concatenation `{}` is not allowed")
    }

    /// Parse the contents after `{` up to and including `}`.
    /// When `single_as_concat` is true (outer `{a}`), a single element wraps in `Concat(vec![first])`;
    /// when false (inner `{a}` of `{N{a}}`), a single element returns `first` directly.
    fn parse_brace_body(
        &mut self,
        start: Span,
        single_as_concat: bool,
        empty_msg: &str,
    ) -> Option<Expr> {
        if let Some(end) = self.eat(&TokenKind::RBrace) {
            self.error(empty_msg, start.merge(end));
            return None;
        }
        let first = self.parse_expr(false)?;
        if let Some(inner_start) = self.eat(&TokenKind::LBrace) {
            let inner = self.parse_brace_body(
                inner_start,
                false,
                "empty replication body `{}` is not allowed",
            )?;
            let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
            Some(Expr::new(
                ExprKind::Repeat {
                    count: Box::new(first),
                    expr: Box::new(inner),
                },
                start.merge(end),
            ))
        } else if self.eat(&TokenKind::Comma).is_some() {
            let mut items = vec![first];
            while !self.at(&TokenKind::RBrace) && !self.at_eof() {
                let before = self.pos;
                if let Some(e) = self.parse_expr(false) {
                    items.push(e);
                } else {
                    self.sync_in_delim_list(&TokenKind::RBrace);
                    if self.pos == before {
                        self.bump();
                    }
                    continue;
                }
                if self.eat(&TokenKind::Comma).is_none() {
                    break;
                }
                if self.pos == before {
                    self.bump();
                }
            }
            let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
            Some(Expr::new(ExprKind::Concat(items), start.merge(end)))
        } else {
            let end = self.expect(&TokenKind::RBrace).unwrap_or(self.last_span);
            if single_as_concat {
                Some(Expr::new(ExprKind::Concat(vec![first]), start.merge(end)))
            } else {
                Some(first)
            }
        }
    }
}

fn infix_binding_power(kind: &TokenKind) -> Option<(BinaryOp, u8, u8)> {
    let res = match kind {
        TokenKind::OrOr => (BinaryOp::LogOr, 3, 4),
        TokenKind::AndAnd => (BinaryOp::LogAnd, 5, 6),
        TokenKind::Pipe => (BinaryOp::BitOr, 7, 8),
        TokenKind::Caret => (BinaryOp::BitXor, 9, 10),
        TokenKind::Amp => (BinaryOp::BitAnd, 11, 12),
        TokenKind::EqEq => (BinaryOp::Eq, 13, 14),
        TokenKind::BangEq => (BinaryOp::NotEq, 13, 14),
        TokenKind::Lt => (BinaryOp::Lt, 15, 16),
        TokenKind::LtEq => (BinaryOp::LtEq, 15, 16),
        TokenKind::Gt => (BinaryOp::Gt, 15, 16),
        TokenKind::GtEq => (BinaryOp::GtEq, 15, 16),
        TokenKind::Shl => (BinaryOp::Shl, 17, 18),
        TokenKind::Shr => (BinaryOp::Shr, 17, 18),
        TokenKind::Plus => (BinaryOp::Add, 19, 20),
        TokenKind::Minus => (BinaryOp::Sub, 19, 20),
        TokenKind::Star => (BinaryOp::Mul, 21, 22),
        _ => return None,
    };
    Some(res)
}

fn describe_token(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Comment(_) | TokenKind::TrailingComment(_) => "comment".to_string(),
        TokenKind::Int(v) => format!("integer `{v}`"),
        TokenKind::SizedInt(_) => "sized integer literal".to_string(),
        TokenKind::Str(_) => "string literal".to_string(),
        TokenKind::Ident(s) => format!("identifier `{s}`"),
        TokenKind::KwImport => "`import`".to_string(),
        TokenKind::KwAs => "`as`".to_string(),
        TokenKind::KwConst => "`const`".to_string(),
        TokenKind::KwEnum => "`enum`".to_string(),
        TokenKind::KwBundle => "`bundle`".to_string(),
        TokenKind::KwModule => "`module`".to_string(),
        TokenKind::KwDomain => "`domain`".to_string(),
        TokenKind::KwOn => "`on`".to_string(),
        TokenKind::KwArea => "`area`".to_string(),
        TokenKind::KwInit => "`init`".to_string(),
        TokenKind::KwNext => "`next`".to_string(),
        TokenKind::KwNextWhen => "`next_when`".to_string(),
        TokenKind::KwInst => "`inst`".to_string(),
        TokenKind::KwIn => "`in`".to_string(),
        TokenKind::KwOut => "`out`".to_string(),
        TokenKind::KwMaster => "`master`".to_string(),
        TokenKind::KwSlave => "`slave`".to_string(),
        TokenKind::KwFor => "`for`".to_string(),
        TokenKind::KwGen => "`gen`".to_string(),
        TokenKind::KwIf => "`if`".to_string(),
        TokenKind::KwElse => "`else`".to_string(),
        TokenKind::KwMatch => "`match`".to_string(),
        TokenKind::KwTrue => "`true`".to_string(),
        TokenKind::KwFalse => "`false`".to_string(),
        TokenKind::KwUsize => "`usize`".to_string(),
        TokenKind::KwBool => "`Bool`".to_string(),
        TokenKind::KwBits => "`Bits`".to_string(),
        TokenKind::KwUInt => "`UInt`".to_string(),
        TokenKind::KwSInt => "`SInt`".to_string(),
        TokenKind::KwVec => "`Vec`".to_string(),
        TokenKind::KwClock => "`Clock`".to_string(),
        TokenKind::KwReset => "`Reset`".to_string(),
        TokenKind::KwAsync => "`async`".to_string(),
        TokenKind::KwSync => "`sync`".to_string(),
        TokenKind::KwHigh => "`high`".to_string(),
        TokenKind::KwLow => "`low`".to_string(),
        TokenKind::Connect => "`<>`".to_string(),
        TokenKind::DotDotEq => "`..=`".to_string(),
        TokenKind::DotDot => "`..`".to_string(),
        TokenKind::FatArrow => "`=>`".to_string(),
        TokenKind::ColonColon => "`::`".to_string(),
        TokenKind::AndAnd => "`&&`".to_string(),
        TokenKind::OrOr => "`||`".to_string(),
        TokenKind::EqEq => "`==`".to_string(),
        TokenKind::BangEq => "`!=`".to_string(),
        TokenKind::LtEq => "`<=`".to_string(),
        TokenKind::GtEq => "`>=`".to_string(),
        TokenKind::Shl => "`<<`".to_string(),
        TokenKind::Shr => "`>>`".to_string(),
        TokenKind::Plus => "`+`".to_string(),
        TokenKind::Minus => "`-`".to_string(),
        TokenKind::Star => "`*`".to_string(),
        TokenKind::Amp => "`&`".to_string(),
        TokenKind::Pipe => "`|`".to_string(),
        TokenKind::Caret => "`^`".to_string(),
        TokenKind::Tilde => "`~`".to_string(),
        TokenKind::Bang => "`!`".to_string(),
        TokenKind::Eq => "`=`".to_string(),
        TokenKind::Lt => "`<`".to_string(),
        TokenKind::Gt => "`>`".to_string(),
        TokenKind::Question => "`?`".to_string(),
        TokenKind::Colon => "`:`".to_string(),
        TokenKind::Semi => "`;`".to_string(),
        TokenKind::Comma => "`,`".to_string(),
        TokenKind::Dot => "`.`".to_string(),
        TokenKind::LParen => "`(`".to_string(),
        TokenKind::RParen => "`)`".to_string(),
        TokenKind::LBrace => "`{`".to_string(),
        TokenKind::RBrace => "`}`".to_string(),
        TokenKind::LBracket => "`[`".to_string(),
        TokenKind::RBracket => "`]`".to_string(),
        TokenKind::Eof => "end of file".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::{IntBase, SizedInt};

    fn parse_ok(src: &str) -> FileAst {
        let mut diags = DiagnosticBag::new();
        let ast = parse_str(FileId(0), src, &mut diags);
        assert!(
            !diags.has_errors(),
            "unexpected parse diagnostics: {:?}",
            diags.items()
        );
        ast
    }

    fn parse_single_expr(expr_src: &str) -> Expr {
        let src = format!("const E: usize = {expr_src};");
        let ast = parse_ok(&src);
        match &ast.items[0] {
            TopItem::Const(c) => c.value.clone(),
            other => panic!("expected Const, got {other:?}"),
        }
    }

    #[test]
    fn parses_full_acc_counter_and_attaches_every_comment() {
        let src = r#"
// 接口定义
bundle Handshake<W: usize = 8> {
    // 有效标志
    valid: out Bool,
    // 就绪标志
    ready: in  Bool,
    data:  out UInt<W>,
}

// 累加计数器模块
module AccCounter<WIDTH: usize = 8, MAX_VAL: usize = 100>(
    // 主时钟
    clk:   in Clock,
    rst_n: in Reset(async, low),
    en:    in Bool,
    din:   in UInt<WIDTH>,
    // 下游握手输出
    tx:    master Handshake<WIDTH>,
) {
    // 系统时钟域
    domain sys(clk, rst_n);

    // 累加器寄存器
    acc:     UInt<WIDTH> init(0);
    valid_q: Bool init(false);

    // 具名 area：累加控制
    area acc_ctrl {
        // 达到上限标志
        is_max: Bool = (acc == MAX_VAL);
        // 使能时更新累加器
        if en {
            if is_max {
                // 清零
                acc = 0;
            } else {
                acc = acc + din;
            }
        }
    }

    // 匿名 area：输出有效标志
    area {
        if en {
            valid_q = true;
        } else if tx.ready {
            valid_q = false;
        }
    }

    // 顶层直接赋值
    tx.valid = valid_q;
    tx.data  = acc;
}
"#;
        let ast = parse_ok(src);
        assert!(ast.imports.is_empty());
        assert_eq!(ast.items.len(), 2);

        // Bundle Handshake
        let TopItem::Bundle(bundle) = &ast.items[0] else {
            panic!("expected bundle");
        };
        assert_eq!(bundle.name, "Handshake");
        assert_eq!(bundle.comments, vec!["接口定义"]);
        assert_eq!(bundle.params.len(), 1);
        assert_eq!(bundle.params[0].name, "W");
        assert!(matches!(
            bundle.params[0].default,
            Some(Expr {
                kind: ExprKind::Int(8),
                ..
            })
        ));
        assert_eq!(bundle.fields.len(), 3);
        assert_eq!(bundle.fields[0].comments, vec!["有效标志"]);
        assert_eq!(bundle.fields[0].dir, PortDir::Out);
        assert_eq!(bundle.fields[1].comments, vec!["就绪标志"]);
        assert_eq!(bundle.fields[1].dir, PortDir::In);
        assert!(bundle.fields[2].comments.is_empty());

        // Module AccCounter
        let TopItem::Module(m) = &ast.items[1] else {
            panic!("expected module");
        };
        assert_eq!(m.name, "AccCounter");
        assert_eq!(m.comments, vec!["累加计数器模块"]);
        assert_eq!(m.params.len(), 2);
        assert_eq!(m.ports.len(), 5);
        assert_eq!(m.ports[0].comments, vec!["主时钟"]);
        assert_eq!(m.ports[0].ty, TypeExpr::Clock);
        assert_eq!(
            m.ports[1].ty,
            TypeExpr::Reset {
                sync: false,
                active_high: false
            }
        );
        assert_eq!(m.ports[4].comments, vec!["下游握手输出"]);
        assert_eq!(m.ports[4].dir, PortDir::Master);
        assert!(matches!(
            &m.ports[4].ty,
            TypeExpr::Named { name, args }
                if name == "Handshake"
                && args.len() == 1
                && matches!(&args[0].kind, ExprKind::Ident(s) if s == "WIDTH")
        ));

        // Module items: domain, 2 signals, named area, anon area, 2 direct assigns
        assert_eq!(m.items.len(), 7);
        assert!(matches!(
            &m.items[0],
            ModuleItem::Domain { name, clk, rst, comments, .. }
                if name == "sys" && clk == "clk" && rst.as_deref() == Some("rst_n") && comments == &["系统时钟域"]
        ));
        assert!(matches!(
            &m.items[1],
            ModuleItem::Signal {
                name,
                init_expr: None,
                as_reg: false,
                init: Some(Expr { kind: ExprKind::Int(0), .. }),
                next: None,
                comments,
                ..
            } if name == "acc" && comments == &["累加器寄存器"]
        ));
        assert!(matches!(
            &m.items[2],
            ModuleItem::Signal {
                name,
                init_expr: None,
                as_reg: false,
                init: Some(Expr { kind: ExprKind::Bool(false), .. }),
                next: None,
                comments,
                ..
            } if name == "valid_q" && comments.is_empty()
        ));

        // Named area acc_ctrl
        let ModuleItem::Area {
            name: Some(area_name),
            items: area_items,
            comments: area_comments,
            ..
        } = &m.items[3]
        else {
            panic!("expected named area");
        };
        assert_eq!(area_name, "acc_ctrl");
        assert_eq!(area_comments, &["具名 area：累加控制"]);
        assert_eq!(area_items.len(), 2);
        assert!(matches!(
            &area_items[0],
            ModuleItem::Signal { name, init_expr: Some(_), as_reg: false, next: None, init: None, comments, .. }
                if name == "is_max" && comments == &["达到上限标志"]
        ));
        let ModuleItem::Stmt(Stmt::If {
            then_body,
            comments: if_comments,
            ..
        }) = &area_items[1]
        else {
            panic!("expected if stmt");
        };
        assert_eq!(if_comments, &["使能时更新累加器"]);
        let Stmt::If {
            then_body: inner_then,
            else_body: inner_else,
            ..
        } = &then_body[0]
        else {
            panic!("expected inner if");
        };
        assert!(matches!(
            &inner_then[0],
            Stmt::Assign { comments, .. } if comments == &["清零"]
        ));
        assert_eq!(inner_else.len(), 1);

        // Anonymous area with else-if lowered into else_body: vec![Stmt::If { ... }]
        let ModuleItem::Area {
            name: None,
            items: anon_items,
            comments: anon_comments,
            ..
        } = &m.items[4]
        else {
            panic!("expected anonymous area");
        };
        assert_eq!(anon_comments, &["匿名 area：输出有效标志"]);
        let ModuleItem::Stmt(Stmt::If { else_body, .. }) = &anon_items[0] else {
            panic!("expected if in anon area");
        };
        assert_eq!(else_body.len(), 1);
        assert!(matches!(&else_body[0], Stmt::If { .. }));

        // Direct top-level assignments
        assert!(matches!(
            &m.items[5],
            ModuleItem::Stmt(Stmt::Assign { comments, .. }) if comments == &["顶层直接赋值"]
        ));
        assert!(matches!(
            &m.items[6],
            ModuleItem::Stmt(Stmt::Assign { comments, .. }) if comments.is_empty()
        ));
    }

    #[test]
    fn parses_signal_clauses_in_any_order_and_rejects_duplicates() {
        let src = r#"
module SigTest(clk: in Clock, rst: in Reset(sync, high), en: in Bool, d: in UInt<8>) {
    domain sys(clk, rst);
    w0: UInt<8>;
    w1: UInt<8> = d;
    pipe: UInt<8> asReg();
    r1: UInt<8> init(0) next(d);
    r2: UInt<8> next(d) init(0);
    r3: UInt<8> next_when(en, d) init(1);
    r4: UInt<8> init(2) next_when(en, d) asReg();
    r5: UInt<8> asReg() init(0) next(d);
}
"#;
        let ast = parse_ok(src);
        let TopItem::Module(m) = &ast.items[0] else {
            panic!("expected module");
        };
        assert_eq!(
            m.ports[1].ty,
            TypeExpr::Reset {
                sync: true,
                active_high: true
            }
        );
        assert!(matches!(
            &m.items[1],
            ModuleItem::Signal { name, init_expr: None, as_reg: false, next: None, init: None, .. } if name == "w0"
        ));
        assert!(matches!(
            &m.items[2],
            ModuleItem::Signal { name, init_expr: Some(_), as_reg: false, next: None, init: None, .. } if name == "w1"
        ));
        assert!(matches!(
            &m.items[3],
            ModuleItem::Signal { name, init_expr: None, as_reg: true, next: None, init: None, .. } if name == "pipe"
        ));
        assert!(matches!(
            &m.items[4],
            ModuleItem::Signal { name, as_reg: false, next: Some(RegNext::Next(_)), init: Some(_), .. } if name == "r1"
        ));
        assert!(matches!(
            &m.items[5],
            ModuleItem::Signal { name, as_reg: false, next: Some(RegNext::Next(_)), init: Some(_), .. } if name == "r2"
        ));
        assert!(matches!(
            &m.items[6],
            ModuleItem::Signal { name, as_reg: false, next: Some(RegNext::NextWhen { .. }), init: Some(_), .. } if name == "r3"
        ));
        assert!(matches!(
            &m.items[7],
            ModuleItem::Signal { name, as_reg: true, next: Some(RegNext::NextWhen { .. }), init: Some(_), .. } if name == "r4"
        ));
        assert!(matches!(
            &m.items[8],
            ModuleItem::Signal { name, as_reg: true, next: Some(RegNext::Next(_)), init: Some(_), .. } if name == "r5"
        ));

        // Duplicate init -> E002
        let mut diags1 = DiagnosticBag::new();
        let _ = parse_str(
            FileId(0),
            "module M() { x: UInt<8> init(0) init(1); }",
            &mut diags1,
        );
        assert!(diags1.has_errors());
        assert_eq!(diags1.items()[0].code, "E002");

        // Duplicate next / next_when -> E002
        let mut diags2 = DiagnosticBag::new();
        let _ = parse_str(
            FileId(0),
            "module M() { x: UInt<8> next(a) next_when(en, b); }",
            &mut diags2,
        );
        assert!(diags2.has_errors());
        assert_eq!(diags2.items()[0].code, "E002");

        // Duplicate asReg() -> E002
        let mut diags3 = DiagnosticBag::new();
        let _ = parse_str(
            FileId(0),
            "module M() { x: UInt<8> asReg() asReg(); }",
            &mut diags3,
        );
        assert!(diags3.has_errors());
        assert_eq!(diags3.items()[0].code, "E002");

        // Mixing `= expr` with register clauses -> E002
        for bad in [
            "module M() { x: UInt<8> = 0 init(0); }",
            "module M() { x: UInt<8> init(0) = 0; }",
            "module M() { x: UInt<8> = 0 asReg(); }",
        ] {
            let mut diags = DiagnosticBag::new();
            let _ = parse_str(FileId(0), bad, &mut diags);
            assert!(diags.has_errors(), "expected E002 for `{bad}`");
            assert_eq!(diags.items()[0].code, "E002");
        }
    }

    #[test]
    fn parses_all_14_expression_precedence_levels() {
        // Mul > Add: a + (b * c)
        let e1 = parse_single_expr("a + b * c");
        assert!(matches!(
            e1.kind,
            ExprKind::Binary {
                op: BinaryOp::Add,
                lhs,
                rhs,
            } if matches!(lhs.kind, ExprKind::Ident(ref s) if s == "a")
              && matches!(rhs.kind, ExprKind::Binary { op: BinaryOp::Mul, .. })
        ));

        // Rel > Eq > BitAnd > BitXor > BitOr > LogAnd > LogOr:
        // ((a == b) && (c < d)) || e
        let e2 = parse_single_expr("a == b && c < d || e");
        assert!(matches!(
            e2.kind,
            ExprKind::Binary {
                op: BinaryOp::LogOr,
                lhs,
                rhs,
            } if matches!(rhs.kind, ExprKind::Ident(ref s) if s == "e")
              && matches!(
                  lhs.kind,
                  ExprKind::Binary {
                      op: BinaryOp::LogAnd,
                      lhs: ref ll,
                      rhs: ref lr,
                  } if matches!(ll.kind, ExprKind::Binary { op: BinaryOp::Eq, .. })
                    && matches!(lr.kind, ExprKind::Binary { op: BinaryOp::Lt, .. })
              )
        ));

        // Bitwise precedence: a | (b ^ (c & (d == e)))
        let e_bit = parse_single_expr("a | b ^ c & d == e");
        assert!(matches!(
            e_bit.kind,
            ExprKind::Binary {
                op: BinaryOp::BitOr,
                rhs: ref r1,
                ..
            } if matches!(
                r1.kind,
                ExprKind::Binary {
                    op: BinaryOp::BitXor,
                    rhs: ref r2,
                    ..
                } if matches!(
                    r2.kind,
                    ExprKind::Binary {
                        op: BinaryOp::BitAnd,
                        rhs: ref r3,
                        ..
                    } if matches!(r3.kind, ExprKind::Binary { op: BinaryOp::Eq, .. })
                )
            )
        ));

        // Add > Shift: a << (1 + b)
        let e_sh = parse_single_expr("a << 1 + b");
        assert!(matches!(
            e_sh.kind,
            ExprKind::Binary {
                op: BinaryOp::Shl,
                rhs,
                ..
            } if matches!(rhs.kind, ExprKind::Binary { op: BinaryOp::Add, .. })
        ));

        // Right-associative ternary: sel ? (a + b) : (c ? d : e)
        let e3 = parse_single_expr("sel ? a + b : c ? d : e");
        assert!(matches!(
            e3.kind,
            ExprKind::Ternary {
                cond,
                then_expr,
                else_expr,
            } if matches!(cond.kind, ExprKind::Ident(ref s) if s == "sel")
              && matches!(then_expr.kind, ExprKind::Binary { op: BinaryOp::Add, .. })
              && matches!(else_expr.kind, ExprKind::Ternary { .. })
        ));

        // Concat {a, 2'b00}
        let e4 = parse_single_expr("{a, 2'b00}");
        assert!(matches!(
            e4.kind,
            ExprKind::Concat(ref items)
                if items.len() == 2
                && matches!(items[0].kind, ExprKind::Ident(ref s) if s == "a")
                && matches!(
                    items[1].kind,
                    ExprKind::SizedInt(SizedInt {
                        width: 2,
                        signed: false,
                        base: IntBase::Bin,
                        value: 0
                    })
                )
        ));

        // Replication {4{a[3:0]}}
        let e5 = parse_single_expr("{4{a[3:0]}}");
        assert!(matches!(
            e5.kind,
            ExprKind::Repeat { count, expr }
                if matches!(count.kind, ExprKind::Int(4))
                && matches!(
                    expr.kind,
                    ExprKind::Slice { ref hi, ref lo, .. }
                        if matches!(hi.kind, ExprKind::Int(3))
                        && matches!(lo.kind, ExprKind::Int(0))
                )
        ));

        // Chained postfix method calls: x.zext(16).as_bits()
        let e6 = parse_single_expr("x.zext(16).as_bits()");
        assert!(matches!(
            e6.kind,
            ExprKind::MethodCall {
                base,
                method,
                args,
            } if method == "as_bits"
              && args.is_empty()
              && matches!(
                  base.kind,
                  ExprKind::MethodCall {
                      base: ref inner,
                      method: ref m1,
                      args: ref a1,
                  } if m1 == "zext"
                    && a1.len() == 1
                    && matches!(a1[0].kind, ExprKind::Int(16))
                    && matches!(inner.kind, ExprKind::Ident(ref s) if s == "x")
              )
        ));

        // Unary minus on sized signed literal: -8'sd5
        let e7 = parse_single_expr("-8'sd5");
        assert!(matches!(
            e7.kind,
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr,
            } if matches!(
                expr.kind,
                ExprKind::SizedInt(SizedInt {
                    width: 8,
                    signed: true,
                    base: IntBase::Dec,
                    value: 5
                })
            )
        ));

        // Postfix binds tighter than prefix unary: !tx.ready and ~a[0]
        let e8 = parse_single_expr("!tx.ready");
        assert!(matches!(
            e8.kind,
            ExprKind::Unary {
                op: UnaryOp::LogNot,
                expr,
            } if matches!(expr.kind, ExprKind::Field { ref field, .. } if field == "ready")
        ));
        let e9 = parse_single_expr("~a[0]");
        assert!(matches!(
            e9.kind,
            ExprKind::Unary {
                op: UnaryOp::BitNot,
                expr,
            } if matches!(expr.kind, ExprKind::Index { .. })
        ));
    }

    #[test]
    fn parses_enum_nested_bundle_vec_inst_match_for_gen_if_and_on_domain() {
        let src = r#"
import "./sub.shdl";
import "./cfg.json" as cfg;

const NUM_CH: usize = cfg.channels;

// 状态枚举
enum FsmState : UInt<2> {
    // 空闲
    Idle = 0,
    Run  = 1,
    Done = 2,
}

enum AutoEnum {
    A,
    B,
}

bundle Handshake<W: usize = 8> {
    valid: out Bool,
    ready: in  Bool,
    data:  out UInt<W>,
}

bundle Wrapper<W: usize = 8> {
    ch:  master Handshake<W>,
    tag: out UInt<W + 1>,
}

module Top<N: usize = 4>(
    clk_a: in Clock,
    clk_b: in Clock,
    rst_n: in Reset(low, async),
    bus:   slave Wrapper<8>,
    arr:   in Vec<UInt<8>, 16>,
    out_v: out UInt<8 >> 1>,
) {
    domain dom_a(clk_a, rst_n);
    domain dom_b(clk_b);

    mid: Handshake<8>;
    state: FsmState;

    inst u_sub = SubMod<8, N>(
        clk = clk_a,
        tx  <> mid,
    );

    on dom_b {
        sync_q: Bool next(cdc_sync(bus.ch.valid));
    }

    for i in 0..N {
        area {
            gen if i == 0 {
                out_v = arr[0].trunc(4);
            } else gen if i == 1 {
                out_v = arr[1].trunc(4);
            } else {
                out_v = 0;
            }
        }
    }

    area fsm {
        for k in 0..=3 {
            match state {
                // 空闲处理
                FsmState::Idle => {
                    mid.valid = false;
                },
                FsmState::Run => {
                    mid.valid = true;
                }
                // 默认分支
                _ => {
                    mid.valid = false;
                }
            }
        }
        bus.ch <> mid;
    }
}
"#;
        let ast = parse_ok(src);
        assert_eq!(ast.imports.len(), 2);
        assert_eq!(ast.imports[0].path, "./sub.shdl");
        assert_eq!(ast.imports[0].alias, None);
        assert_eq!(ast.imports[1].path, "./cfg.json");
        assert_eq!(ast.imports[1].alias.as_deref(), Some("cfg"));

        // Const
        assert!(matches!(&ast.items[0], TopItem::Const(c) if c.name == "NUM_CH"));

        // Enum with explicit UInt<2> width
        let TopItem::Enum(fsm) = &ast.items[1] else {
            panic!("expected FsmState enum");
        };
        assert_eq!(fsm.name, "FsmState");
        assert_eq!(fsm.comments, vec!["状态枚举"]);
        assert!(matches!(
            fsm.width,
            Some(Expr {
                kind: ExprKind::Int(2),
                ..
            })
        ));
        assert_eq!(fsm.variants.len(), 3);
        assert_eq!(fsm.variants[0].comments, vec!["空闲"]);

        // Enum without explicit width
        let TopItem::Enum(auto_e) = &ast.items[2] else {
            panic!("expected AutoEnum");
        };
        assert!(auto_e.width.is_none());
        assert_eq!(auto_e.variants.len(), 2);

        // Nested bundle Wrapper
        let TopItem::Bundle(wrapper) = &ast.items[4] else {
            panic!("expected Wrapper bundle");
        };
        assert_eq!(wrapper.name, "Wrapper");
        assert_eq!(wrapper.fields[0].dir, PortDir::Master);
        assert!(matches!(
            &wrapper.fields[0].ty,
            TypeExpr::Named { name, args } if name == "Handshake" && args.len() == 1
        ));
        assert!(matches!(
            &wrapper.fields[1].ty,
            TypeExpr::UInt(w) if matches!(w.kind, ExprKind::Binary { op: BinaryOp::Add, .. })
        ));

        // Module Top
        let TopItem::Module(top) = &ast.items[5] else {
            panic!("expected Top module");
        };
        assert_eq!(
            top.ports[2].ty,
            TypeExpr::Reset {
                sync: false,
                active_high: false
            }
        );
        assert!(matches!(
            &top.ports[4].ty,
            TypeExpr::Vec(elem, len)
                if matches!(elem.as_ref(), TypeExpr::UInt(w) if matches!(w.kind, ExprKind::Int(8)))
                && matches!(len.kind, ExprKind::Int(16))
        ));
        assert!(matches!(
            &top.ports[5].ty,
            TypeExpr::UInt(w) if matches!(w.kind, ExprKind::Binary { op: BinaryOp::Shr, .. })
        ));

        // Inst with both `=` and `<>`
        let ModuleItem::Inst {
            name,
            module,
            type_args,
            bindings,
            ..
        } = &top.items[4]
        else {
            panic!("expected inst");
        };
        assert_eq!(name, "u_sub");
        assert_eq!(module, "SubMod");
        assert_eq!(type_args.len(), 2);
        assert!(matches!(&bindings[0], PortBinding::Assign { port, .. } if port == "clk"));
        assert!(matches!(&bindings[1], PortBinding::Connect { port, .. } if port == "tx"));

        // on dom_b
        assert!(matches!(
            &top.items[5],
            ModuleItem::OnDomain { domain, items, .. } if domain == "dom_b" && items.len() == 1
        ));

        // for 0..N with gen if / else gen if / else
        let ModuleItem::For {
            var,
            inclusive,
            body,
            ..
        } = &top.items[6]
        else {
            panic!("expected for");
        };
        assert_eq!(var, "i");
        assert!(!inclusive);
        let ModuleItem::Area { items: a_items, .. } = &body[0] else {
            panic!("expected area");
        };
        let ModuleItem::GenIf {
            else_items,
            ..
        } = &a_items[0]
        else {
            panic!("expected gen if");
        };
        assert_eq!(else_items.len(), 1);
        assert!(matches!(
            &else_items[0],
            ModuleItem::GenIf { else_items: inner_else, .. } if inner_else.len() == 1
        ));

        // Inclusive for 0..=3 with match (EnumVariant and Wildcard) and `<>` stmt
        let ModuleItem::Area { items: fsm_items, .. } = &top.items[7] else {
            panic!("expected fsm area");
        };
        let ModuleItem::For {
            inclusive: inc2,
            body: f_body,
            ..
        } = &fsm_items[0]
        else {
            panic!("expected inclusive for");
        };
        assert!(*inc2);
        let ModuleItem::Stmt(Stmt::Match { arms, .. }) = &f_body[0] else {
            panic!("expected match");
        };
        assert_eq!(arms.len(), 3);
        assert_eq!(arms[0].comments, vec!["空闲处理"]);
        assert!(matches!(
            &arms[0].pattern,
            Pattern::Expr(Expr {
                kind: ExprKind::EnumVariant { enum_name, variant },
                ..
            }) if enum_name == "FsmState" && variant == "Idle"
        ));
        assert_eq!(arms[2].comments, vec!["默认分支"]);
        assert_eq!(arms[2].pattern, Pattern::Wildcard);

        assert!(matches!(&fsm_items[1], ModuleItem::Stmt(Stmt::Connect { .. })));
    }

    #[test]
    fn parses_nested_vec_and_parenthesized_gt_in_angle_brackets() {
        let src = r#"
module AngleTest(
    a: in Vec<Vec<UInt<8>, 4>, 2>,
    b: in UInt<(8 > 4) ? 8 : 4>,
) {}
"#;
        let ast = parse_ok(src);
        let TopItem::Module(m) = &ast.items[0] else {
            panic!("expected module");
        };
        assert_eq!(m.ports.len(), 2);
        assert!(matches!(
            &m.ports[0].ty,
            TypeExpr::Vec(inner, len)
                if matches!(inner.as_ref(), TypeExpr::Vec(_, _))
                && matches!(len.kind, ExprKind::Int(2))
        ));
        assert!(matches!(
            &m.ports[1].ty,
            TypeExpr::UInt(e) if matches!(e.kind, ExprKind::Ternary { .. })
        ));
    }

    #[test]
    fn recovers_from_syntax_errors_without_panicking_or_hanging() {
        let malformed_cases = [
            "module Bad(clk: in Clock { a: Bool = ; b: ; a + b; }",
            "enum Broken : UInt< { A = , B }",
            "module Unclosed(a: in Bool) { area { if en { a = 1; ",
            "bundle B<W: usize = > { f: ??? UInt<8> }",
            "module M() { x: Bits<8> = {}; y: Bits<8> = {4{}}; }",
            "@@@ ??? ;;; }}}",
        ];

        for src in malformed_cases {
            let mut diags = DiagnosticBag::new();
            let _ = parse_str(FileId(0), src, &mut diags);
            assert!(diags.has_errors(), "expected syntax errors for `{src}`");
            assert!(
                diags.items().iter().any(|d| d.code == "E002"),
                "expected at least one E002 for `{src}`, got {:?}",
                diags.items()
            );
        }

        // Top-level recovery preserves valid declarations following malformed ones
        let mut diags_rec = DiagnosticBag::new();
        let ast_rec = parse_str(
            FileId(0),
            "import 123; const X: = ; module Ok() { w: Bool = true; }",
            &mut diags_rec,
        );
        assert!(diags_rec.has_errors());
        assert!(diags_rec.items().iter().all(|d| d.code == "E002"));
        assert!(
            ast_rec.items.iter().any(|item| matches!(
                item,
                TopItem::Module(m) if m.name == "Ok" && m.items.len() == 1
            )),
            "expected `module Ok` to be recovered, got {:?}",
            ast_rec.items
        );

        // Malformed binary RHS must fail cleanly rather than returning truncated LHS
        let mut diags_bin = DiagnosticBag::new();
        let ast_bin = parse_str(FileId(0), "const BAD: usize = 1 + * 2;", &mut diags_bin);
        assert!(diags_bin.has_errors());
        assert!(diags_bin.items().iter().any(|d| d.code == "E002"));
        assert!(
            ast_bin.items.is_empty(),
            "malformed `1 + * 2` should not yield a truncated Const, got {:?}",
            ast_bin.items
        );

        // Empty token slice must not panic
        let mut diags_empty = DiagnosticBag::new();
        let empty = parse(&[], &mut diags_empty);
        assert!(empty.imports.is_empty());
        assert!(empty.items.is_empty());
        assert!(!diags_empty.has_errors());

        // Token slice missing a trailing TokenKind::Eof must terminate cleanly without hanging
        let fid = FileId(3);
        let mut diags_no_eof = DiagnosticBag::new();
        let _ = parse(
            &[Token {
                kind: TokenKind::Ident("wire".to_string()),
                span: Span::new(fid, 0, 4),
            }],
            &mut diags_no_eof,
        );
        assert!(diags_no_eof.has_errors());
        assert_eq!(diags_no_eof.items()[0].code, "E002");
        assert_eq!(diags_no_eof.items()[0].labels[0].span.file, fid);
    }

    #[test]
    fn parses_stmt_level_for_gen_if_repeat_concat_ternary_index_and_inline_comments() {
        let src = r#"
module EdgeCases<N: usize = 4>(
    en:  in Bool,
    sel: in Bool,
    a:   in Bits<4>,
    b:   in Bits<4>,
    out_bits: out Bits<32>,
    out_bit:  out Bool,
) {
    // 模块内常量
    const MODE: usize = 1;

    inst u0 = Child(
        // inline binding comment
        x = a,
    );

    area {
        if en {
            for i in 0..N {
                gen if MODE == 0 {
                    out_bits = {4{a, b}};
                } else gen if MODE == 1 {
                    out_bit = a[
                        // inline expr comment
                        sel ? 1 : 0
                    ];
                } else {
                    out_bit = false;
                }
            }
        }
    }
}
"#;
        let ast = parse_ok(src);
        let TopItem::Module(m) = &ast.items[0] else {
            panic!("expected module");
        };
        assert!(matches!(&m.items[0], ModuleItem::Const(c) if c.name == "MODE" && c.comments == vec!["模块内常量"]));
        assert!(matches!(&m.items[1], ModuleItem::Inst { bindings, .. } if bindings.len() == 1));
        let ModuleItem::Area { items, .. } = &m.items[2] else {
            panic!("expected area");
        };
        let ModuleItem::Stmt(Stmt::If { then_body, .. }) = &items[0] else {
            panic!("expected if");
        };
        let Stmt::For { body: for_body, .. } = &then_body[0] else {
            panic!("expected stmt-level for");
        };
        let Stmt::GenIf {
            then_body: g_then,
            else_body: g_else,
            ..
        } = &for_body[0]
        else {
            panic!("expected stmt-level gen if");
        };
        assert!(matches!(
            &g_then[0],
            Stmt::Assign {
                rhs: Expr {
                    kind: ExprKind::Repeat { expr, .. },
                    ..
                },
                ..
            } if matches!(expr.kind, ExprKind::Concat(ref v) if v.len() == 2)
        ));
        let Stmt::GenIf {
            then_body: g2_then,
            else_body: g2_else,
            ..
        } = &g_else[0]
        else {
            panic!("expected else gen if");
        };
        assert!(matches!(
            &g2_then[0],
            Stmt::Assign {
                rhs: Expr {
                    kind: ExprKind::Index { idx, .. },
                    ..
                },
                ..
            } if matches!(idx.kind, ExprKind::Ternary { .. })
        ));
        assert_eq!(g2_else.len(), 1);

        // Invalid Reset(async, sync) must emit E002
        let mut diags = DiagnosticBag::new();
        let _ = parse_str(FileId(0), "module BadRst(r: in Reset(async, sync)) {}", &mut diags);
        assert!(diags.has_errors());
        assert_eq!(diags.items()[0].code, "E002");
    }

    #[test]
    fn preserves_comments_before_else_else_if_and_else_gen_if() {
        let src = r#"
module ElseComments<MODE: usize = 0>(
    a: in Bool,
    b: in Bool,
    y: out Bool,
) {
    // 模块级 gen if
    gen if MODE == 0 {
        w0: Bool = a;
    }
    // 备选生成分支
    else gen if MODE == 1 {
        w1: Bool = b;
    }
    // 默认生成分支
    else {
        w2: Bool = false;
    }

    area {
        // 运行时分支
        if a {
            y = true;
        }
        // 次级条件
        else if b {
            y = false;
        }
        // 兜底 else 分支
        else {
            y = a;
        }

        if a {
            // 语句级 gen if
            gen if MODE == 0 {
                y = true;
            }
            // 语句级 else gen if
            else gen if MODE == 1 {
                y = false;
            }
            // 语句级兜底 else
            else {
                y = b;
            }
        }
    }
}
"#;
        let ast = parse_ok(src);
        let TopItem::Module(m) = &ast.items[0] else {
            panic!("expected module");
        };

        // 1. Module-level GenIf
        let ModuleItem::GenIf {
            comments: mg_comments,
            else_comments: mg_else_comments,
            else_items: mg_else,
            ..
        } = &m.items[0]
        else {
            panic!("expected module-level gen if");
        };
        assert_eq!(mg_comments, &["模块级 gen if"]);
        assert!(mg_else_comments.is_empty());
        let ModuleItem::GenIf {
            comments: mg2_comments,
            else_comments: mg2_else_comments,
            ..
        } = &mg_else[0]
        else {
            panic!("expected nested module-level else gen if");
        };
        assert_eq!(mg2_comments, &["备选生成分支"]);
        assert_eq!(mg2_else_comments, &["默认生成分支"]);

        // 2. Stmt::If with comments before `else if` and `else`
        let ModuleItem::Area { items, .. } = &m.items[1] else {
            panic!("expected area");
        };
        let ModuleItem::Stmt(Stmt::If {
            comments: if_comments,
            else_comments: if_else_comments,
            else_body: if_else,
            ..
        }) = &items[0]
        else {
            panic!("expected if stmt");
        };
        assert_eq!(if_comments, &["运行时分支"]);
        assert!(if_else_comments.is_empty());
        let Stmt::If {
            comments: elseif_comments,
            else_comments: plain_else_comments,
            ..
        } = &if_else[0]
        else {
            panic!("expected nested else if");
        };
        assert_eq!(elseif_comments, &["次级条件"]);
        assert_eq!(plain_else_comments, &["兜底 else 分支"]);

        // 3. Stmt::GenIf with comments before `else gen if` and `else`
        let ModuleItem::Stmt(Stmt::If { then_body, .. }) = &items[1] else {
            panic!("expected second if stmt");
        };
        let Stmt::GenIf {
            comments: sg_comments,
            else_comments: sg_else_comments,
            else_body: sg_else,
            ..
        } = &then_body[0]
        else {
            panic!("expected stmt-level gen if");
        };
        assert_eq!(sg_comments, &["语句级 gen if"]);
        assert!(sg_else_comments.is_empty());
        let Stmt::GenIf {
            comments: sg2_comments,
            else_comments: sg2_else_comments,
            ..
        } = &sg_else[0]
        else {
            panic!("expected nested stmt-level else gen if");
        };
        assert_eq!(sg2_comments, &["语句级 else gen if"]);
        assert_eq!(sg2_else_comments, &["语句级兜底 else"]);
    }

    #[test]
    fn parses_trailing_comments_and_inst_body_comments() {
        let src = r#"
const MAX_VAL: usize = 100; // 上限常量

enum Mode : UInt<2> {
    Idle = 0, // 空闲态
    Run  = 1  // 运行态（无尾逗号）
}

bundle Bus<W: usize = 8> {
    valid: out Bool, // 有效
    ready: in  Bool  // 就绪（无尾逗号）
}

module TrailingDemo<WIDTH: usize = 8>(
    clk: in Clock, // 主时钟
    // 下一个端口的独立注释
    rst_n: in Reset(async, low),
    en: in Bool,
    tx: master Bus<WIDTH> // 最后端口无逗号
) {
    domain sys(clk, rst_n); // 默认域

    acc: UInt<WIDTH> init(0); // 累加器
    pipe: UInt<8> asReg(); // 流水线寄存器
    valid_q: Bool init(false);
    is_max: Bool;
    mid: Bus<WIDTH>;

    inst u0 = Sub(
        // 时钟绑定注释
        clk = clk, // 绑定行尾注释
        tx <> mid // 连接行尾注释（无逗号）
        // dbg_out = open,
        // 结尾注释
    ); // 实例行尾注释

    is_max = (acc == MAX_VAL); // 赋值行尾注释
    tx <> mid; // 连接行尾注释
    valid_q.setWhen(en); // 置位行尾注释
}
"#;
        let ast = parse_ok(src);
        assert_eq!(ast.items.len(), 4);

        // ConstDecl trailing comment
        let TopItem::Const(c) = &ast.items[0] else {
            panic!("expected const");
        };
        assert_eq!(c.trailing_comment.as_deref(), Some("上限常量"));

        // EnumVariant trailing comments (with and without trailing comma)
        let TopItem::Enum(e) = &ast.items[1] else {
            panic!("expected enum");
        };
        assert_eq!(e.variants[0].trailing_comment.as_deref(), Some("空闲态"));
        assert_eq!(
            e.variants[1].trailing_comment.as_deref(),
            Some("运行态（无尾逗号）")
        );

        // BundleFieldDecl trailing comments
        let TopItem::Bundle(b) = &ast.items[2] else {
            panic!("expected bundle");
        };
        assert_eq!(b.fields[0].trailing_comment.as_deref(), Some("有效"));
        assert_eq!(
            b.fields[1].trailing_comment.as_deref(),
            Some("就绪（无尾逗号）")
        );

        // Module ports
        let TopItem::Module(m) = &ast.items[3] else {
            panic!("expected module");
        };
        assert_eq!(m.ports[0].trailing_comment.as_deref(), Some("主时钟"));
        assert_eq!(m.ports[1].comments, vec!["下一个端口的独立注释"]);
        assert_eq!(m.ports[1].trailing_comment, None);
        assert_eq!(
            m.ports[3].trailing_comment.as_deref(),
            Some("最后端口无逗号")
        );

        // Domain
        assert!(matches!(
            &m.items[0],
            ModuleItem::Domain { trailing_comment, .. }
                if trailing_comment.as_deref() == Some("默认域")
        ));

        // Signals
        assert!(matches!(
            &m.items[1],
            ModuleItem::Signal { name, trailing_comment, .. }
                if name == "acc" && trailing_comment.as_deref() == Some("累加器")
        ));
        assert!(matches!(
            &m.items[2],
            ModuleItem::Signal { name, as_reg: true, trailing_comment, .. }
                if name == "pipe" && trailing_comment.as_deref() == Some("流水线寄存器")
        ));

        // Inst with binding leading/trailing comments, trailing_body_comments, and inst trailing_comment
        let ModuleItem::Inst {
            bindings,
            trailing_body_comments,
            trailing_comment,
            ..
        } = &m.items[6]
        else {
            panic!("expected inst");
        };
        assert_eq!(bindings.len(), 2);
        assert!(matches!(
            &bindings[0],
            PortBinding::Assign { port, comments, trailing_comment, .. }
                if port == "clk"
                && comments == &["时钟绑定注释"]
                && trailing_comment.as_deref() == Some("绑定行尾注释")
        ));
        assert!(matches!(
            &bindings[1],
            PortBinding::Connect { port, comments, trailing_comment, .. }
                if port == "tx"
                && comments.is_empty()
                && trailing_comment.as_deref() == Some("连接行尾注释（无逗号）")
        ));
        assert_eq!(trailing_body_comments, &["dbg_out = open,", "结尾注释"]);
        assert_eq!(trailing_comment.as_deref(), Some("实例行尾注释"));

        // Stmt::Assign, Stmt::Connect, Stmt::MethodAction trailing comments
        assert!(matches!(
            &m.items[7],
            ModuleItem::Stmt(Stmt::Assign { trailing_comment, .. })
                if trailing_comment.as_deref() == Some("赋值行尾注释")
        ));
        assert!(matches!(
            &m.items[8],
            ModuleItem::Stmt(Stmt::Connect { trailing_comment, .. })
                if trailing_comment.as_deref() == Some("连接行尾注释")
        ));
        assert!(matches!(
            &m.items[9],
            ModuleItem::Stmt(Stmt::MethodAction { trailing_comment, .. })
                if trailing_comment.as_deref() == Some("置位行尾注释")
        ));
    }

    #[test]
    fn parses_set_when_and_clear_when_method_actions() {
        let src = r#"
module ActionDemo(en: in Bool, clr: in Bool) {
    valid_q: Bool init(false);
    // 置位
    valid_q.setWhen(en);
    valid_q.clearWhen(clr);
    area {
        valid_q.setWhen(en).clearWhen(clr);
    }
}
"#;
        let ast = parse_ok(src);
        let TopItem::Module(m) = &ast.items[0] else {
            panic!("expected module");
        };
        assert!(matches!(
            &m.items[1],
            ModuleItem::Stmt(Stmt::MethodAction {
                expr: Expr {
                    kind: ExprKind::MethodCall { method, args, .. },
                    ..
                },
                comments,
                ..
            }) if method == "setWhen" && args.len() == 1 && comments == &["置位"]
        ));
        assert!(matches!(
            &m.items[2],
            ModuleItem::Stmt(Stmt::MethodAction {
                expr: Expr {
                    kind: ExprKind::MethodCall { method, args, .. },
                    ..
                },
                ..
            }) if method == "clearWhen" && args.len() == 1
        ));
        let ModuleItem::Area { items, .. } = &m.items[3] else {
            panic!("expected area");
        };
        assert!(matches!(
            &items[0],
            ModuleItem::Stmt(Stmt::MethodAction {
                expr: Expr {
                    kind: ExprKind::MethodCall { base, method, .. },
                    ..
                },
                ..
            }) if method == "clearWhen"
                && matches!(
                    &base.kind,
                    ExprKind::MethodCall { method: inner, .. } if inner == "setWhen"
                )
        ));

        // Non-action expression/method statement must emit E002
        for bad in [
            "module M(x: in UInt<8>) { x.zext(16); }",
            "module M(a: in Bool, b: in Bool) { a && b; }",
        ] {
            let mut diags = DiagnosticBag::new();
            let _ = parse_str(FileId(0), bad, &mut diags);
            assert!(diags.has_errors(), "expected E002 for `{bad}`");
            assert_eq!(diags.items()[0].code, "E002");
        }
    }
}
