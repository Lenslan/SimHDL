use crate::diag::{Diagnostic, DiagnosticBag};
use crate::span::{FileId, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntBase {
    Bin,
    Oct,
    Dec,
    Hex,
}

impl IntBase {
    fn radix(self) -> u32 {
        match self {
            IntBase::Bin => 2,
            IntBase::Oct => 8,
            IntBase::Dec => 10,
            IntBase::Hex => 16,
        }
    }

    fn name(self) -> &'static str {
        match self {
            IntBase::Bin => "binary",
            IntBase::Oct => "octal",
            IntBase::Dec => "decimal",
            IntBase::Hex => "hexadecimal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizedInt {
    pub width: usize,
    pub signed: bool,
    pub base: IntBase,
    pub value: u128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    // Comment trivia
    Comment(String),
    TrailingComment(String),

    // Literals & identifiers
    Int(u128),
    SizedInt(SizedInt),
    Str(String),
    Ident(String),

    // Keywords
    KwImport,
    KwAs,
    KwConst,
    KwEnum,
    KwBundle,
    KwModule,
    KwDomain,
    KwOn,
    KwArea,
    KwInit,
    KwNext,
    KwNextWhen,
    KwInst,
    KwIn,
    KwOut,
    KwMaster,
    KwSlave,
    KwFor,
    KwGen,
    KwIf,
    KwElse,
    KwMatch,
    KwTrue,
    KwFalse,
    KwUsize,
    KwBool,
    KwBits,
    KwUInt,
    KwSInt,
    KwVec,
    KwClock,
    KwReset,
    KwAsync,
    KwSync,
    KwHigh,
    KwLow,

    // Multi-char operators
    Connect,
    DotDotEq,
    DotDot,
    FatArrow,
    ColonColon,
    AndAnd,
    OrOr,
    EqEq,
    BangEq,
    LtEq,
    GtEq,
    Shl,
    Shr,

    // Single-char operators & punctuation
    Plus,
    Minus,
    Star,
    Amp,
    Pipe,
    Caret,
    Tilde,
    Bang,
    Eq,
    Lt,
    Gt,
    Question,
    Colon,
    Semi,
    Comma,
    Dot,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,

    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

pub fn lex(file: FileId, src: &str, diags: &mut DiagnosticBag) -> Vec<Token> {
    let mut lexer = Lexer {
        file,
        src,
        bytes: src.as_bytes(),
        pos: 0,
        had_code_on_line: false,
        diags,
    };
    lexer.lex_all()
}

struct Lexer<'a> {
    file: FileId,
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    had_code_on_line: bool,
    diags: &'a mut DiagnosticBag,
}

impl<'a> Lexer<'a> {
    fn lex_all(&mut self) -> Vec<Token> {
        let mut tokens = Vec::new();
        while self.pos < self.bytes.len() {
            self.skip_whitespace();
            if self.pos >= self.bytes.len() {
                break;
            }
            if let Some(tok) = self.next_token() {
                if !matches!(
                    tok.kind,
                    TokenKind::Comment(_) | TokenKind::TrailingComment(_)
                ) {
                    self.had_code_on_line = true;
                }
                tokens.push(tok);
            }
        }
        tokens.push(Token {
            kind: TokenKind::Eof,
            span: Span::new(self.file, self.src.len(), self.src.len()),
        });
        tokens
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn skip_whitespace(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                if b == b'\n' {
                    self.had_code_on_line = false;
                }
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn next_token(&mut self) -> Option<Token> {
        let start = self.pos;
        let b = self.bytes[start];

        // Comments
        if b == b'/' {
            if self.peek_at(1) == Some(b'/') {
                return Some(self.lex_line_comment());
            }
            if self.peek_at(1) == Some(b'*') {
                self.skip_block_comment();
                return None;
            }
        }

        // String literal
        if b == b'"' {
            return self.lex_string();
        }

        // Numeric literal (sized or unsized)
        if b.is_ascii_digit() {
            return self.lex_number();
        }

        // Identifier or keyword
        if b.is_ascii_alphabetic() || b == b'_' {
            return Some(self.lex_ident_or_keyword());
        }

        // Operators and punctuation
        if let Some((kind, len)) = self.match_operator() {
            self.pos += len;
            return Some(Token {
                kind,
                span: Span::new(self.file, start, self.pos),
            });
        }

        // Unexpected character (UTF-8 safe)
        let ch = self.src[start..].chars().next().unwrap();
        self.pos += ch.len_utf8();
        self.diags.push(Diagnostic::error(
            "E001",
            format!("unexpected character `{ch}`"),
            Span::new(self.file, start, self.pos),
        ));
        None
    }

    fn lex_line_comment(&mut self) -> Token {
        let start = self.pos;
        self.pos += 2; // skip "//"
        let content_start = self.pos;
        while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
            self.pos += 1;
        }
        let raw = &self.src[content_start..self.pos];
        let trimmed = raw.trim_end_matches('\r');
        let text = trimmed.strip_prefix(' ').unwrap_or(trimmed).to_string();
        let end = content_start + trimmed.len();
        let kind = if self.had_code_on_line {
            TokenKind::TrailingComment(text)
        } else {
            TokenKind::Comment(text)
        };
        Token {
            kind,
            span: Span::new(self.file, start, end),
        }
    }

    fn skip_block_comment(&mut self) {
        let start = self.pos;
        self.pos += 2; // skip "/*"
        while self.pos + 1 < self.bytes.len() {
            if self.bytes[self.pos] == b'\n' {
                self.had_code_on_line = false;
            }
            if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                self.pos += 2;
                return;
            }
            self.pos += 1;
        }
        if self.pos < self.bytes.len() && self.bytes[self.pos] == b'\n' {
            self.had_code_on_line = false;
        }
        self.pos = self.bytes.len();
        self.diags.push(Diagnostic::error(
            "E001",
            "unterminated block comment",
            Span::new(self.file, start, self.pos),
        ));
    }

    fn lex_string(&mut self) -> Option<Token> {
        let start = self.pos;
        self.pos += 1; // skip opening '"'
        let mut out = String::new();
        let mut had_error = false;

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            match b {
                b'"' => {
                    self.pos += 1;
                    return if had_error {
                        None
                    } else {
                        Some(Token {
                            kind: TokenKind::Str(out),
                            span: Span::new(self.file, start, self.pos),
                        })
                    };
                }
                b'\n' | b'\r' => {
                    self.diags.push(Diagnostic::error(
                        "E001",
                        "unterminated string literal",
                        Span::new(self.file, start, self.pos),
                    ));
                    return None;
                }
                b'\\' => {
                    let esc_start = self.pos;
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        self.diags.push(Diagnostic::error(
                            "E001",
                            "unterminated string literal",
                            Span::new(self.file, start, self.pos),
                        ));
                        return None;
                    }
                    match self.bytes[self.pos] {
                        b'\\' => {
                            out.push('\\');
                            self.pos += 1;
                        }
                        b'"' => {
                            out.push('"');
                            self.pos += 1;
                        }
                        b'n' => {
                            out.push('\n');
                            self.pos += 1;
                        }
                        b't' => {
                            out.push('\t');
                            self.pos += 1;
                        }
                        b'\n' | b'\r' => {
                            self.diags.push(Diagnostic::error(
                                "E001",
                                "unterminated string literal",
                                Span::new(self.file, start, self.pos),
                            ));
                            return None;
                        }
                        _ => {
                            let ch = self.src[self.pos..].chars().next().unwrap();
                            self.pos += ch.len_utf8();
                            had_error = true;
                            self.diags.push(Diagnostic::error(
                                "E001",
                                format!("unknown escape sequence `\\{ch}`"),
                                Span::new(self.file, esc_start, self.pos),
                            ));
                        }
                    }
                }
                _ => {
                    let ch = self.src[self.pos..].chars().next().unwrap();
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }

        self.diags.push(Diagnostic::error(
            "E001",
            "unterminated string literal",
            Span::new(self.file, start, self.pos),
        ));
        None
    }

    fn lex_number(&mut self) -> Option<Token> {
        let start = self.pos;

        // Check for sized Verilog literal: <decimal_digits>'...
        let mut scan = start;
        while scan < self.bytes.len() && self.bytes[scan].is_ascii_digit() {
            scan += 1;
        }
        if scan < self.bytes.len() && self.bytes[scan] == b'\'' {
            return self.lex_sized_int(start, scan);
        }

        // Check for prefixed unsized literal: 0x/0X, 0b/0B, 0o/0O
        if self.bytes[start] == b'0' {
            if let Some(base) = match self.peek_at(1) {
                Some(b'x' | b'X') => Some(IntBase::Hex),
                Some(b'b' | b'B') => Some(IntBase::Bin),
                Some(b'o' | b'O') => Some(IntBase::Oct),
                _ => None,
            } {
                self.pos += 2;
                let digits_start = self.pos;
                self.consume_ident_like();
                let digits = &self.src[digits_start..self.pos];
                let span = Span::new(self.file, start, self.pos);
                let value = self.parse_digits(digits, base, span)?;
                return Some(Token {
                    kind: TokenKind::Int(value),
                    span,
                });
            }
        }

        // Unsized decimal literal (stops before '.' so `0..4` and `0..=4` lex cleanly)
        self.consume_ident_like();
        let digits = &self.src[start..self.pos];
        let span = Span::new(self.file, start, self.pos);
        let value = self.parse_digits(digits, IntBase::Dec, span)?;
        Some(Token {
            kind: TokenKind::Int(value),
            span,
        })
    }

    fn lex_sized_int(&mut self, start: usize, quote_pos: usize) -> Option<Token> {
        let width_str = &self.src[start..quote_pos];
        self.pos = quote_pos + 1; // skip '\''

        // Optional signedness marker 's' / 'S'
        let signed = if matches!(self.peek(), Some(b's' | b'S')) {
            self.pos += 1;
            true
        } else {
            false
        };

        // Base specifier: b/B, o/O, d/D, h/H
        let base = match self.peek() {
            Some(b'b' | b'B') => {
                self.pos += 1;
                IntBase::Bin
            }
            Some(b'o' | b'O') => {
                self.pos += 1;
                IntBase::Oct
            }
            Some(b'd' | b'D') => {
                self.pos += 1;
                IntBase::Dec
            }
            Some(b'h' | b'H') => {
                self.pos += 1;
                IntBase::Hex
            }
            _ => {
                self.consume_ident_like();
                self.diags.push(Diagnostic::error(
                    "E001",
                    "expected base specifier (`b`, `o`, `d`, or `h`) in sized integer literal",
                    Span::new(self.file, start, self.pos),
                ));
                return None;
            }
        };

        let digits_start = self.pos;
        self.consume_ident_like();
        let digits = &self.src[digits_start..self.pos];
        let span = Span::new(self.file, start, self.pos);

        let width: usize = match width_str.parse() {
            Ok(0) => {
                self.diags.push(Diagnostic::error(
                    "E001",
                    "sized integer literal width must be greater than 0",
                    span,
                ));
                return None;
            }
            Ok(w) => w,
            Err(_) => {
                self.diags.push(Diagnostic::error(
                    "E001",
                    "sized integer literal width overflows usize",
                    span,
                ));
                return None;
            }
        };

        let value = self.parse_digits(digits, base, span)?;
        Some(Token {
            kind: TokenKind::SizedInt(SizedInt {
                width,
                signed,
                base,
                value,
            }),
            span,
        })
    }

    fn consume_ident_like(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_digits(&mut self, digits: &str, base: IntBase, span: Span) -> Option<u128> {
        let radix = base.radix();
        let mut value: u128 = 0;
        let mut count: usize = 0;

        for &b in digits.as_bytes() {
            if b == b'_' {
                continue;
            }
            let Some(d) = (b as char).to_digit(radix) else {
                self.diags.push(Diagnostic::error(
                    "E001",
                    format!("invalid {} digit `{}` in integer literal", base.name(), b as char),
                    span,
                ));
                return None;
            };
            count += 1;
            match value
                .checked_mul(u128::from(radix))
                .and_then(|v| v.checked_add(u128::from(d)))
            {
                Some(v) => value = v,
                None => {
                    self.diags.push(Diagnostic::error(
                        "E001",
                        "integer literal overflows u128",
                        span,
                    ));
                    return None;
                }
            }
        }

        if count == 0 {
            self.diags.push(Diagnostic::error(
                "E001",
                format!("expected at least one {} digit in integer literal", base.name()),
                span,
            ));
            return None;
        }

        Some(value)
    }

    fn lex_ident_or_keyword(&mut self) -> Token {
        let start = self.pos;
        self.consume_ident_like();
        let text = &self.src[start..self.pos];
        let kind = match text {
            "import" => TokenKind::KwImport,
            "as" => TokenKind::KwAs,
            "const" => TokenKind::KwConst,
            "enum" => TokenKind::KwEnum,
            "bundle" => TokenKind::KwBundle,
            "module" => TokenKind::KwModule,
            "domain" => TokenKind::KwDomain,
            "on" => TokenKind::KwOn,
            "area" => TokenKind::KwArea,
            "init" => TokenKind::KwInit,
            "next" => TokenKind::KwNext,
            "next_when" => TokenKind::KwNextWhen,
            "inst" => TokenKind::KwInst,
            "in" => TokenKind::KwIn,
            "out" => TokenKind::KwOut,
            "master" => TokenKind::KwMaster,
            "slave" => TokenKind::KwSlave,
            "for" => TokenKind::KwFor,
            "gen" => TokenKind::KwGen,
            "if" => TokenKind::KwIf,
            "else" => TokenKind::KwElse,
            "match" => TokenKind::KwMatch,
            "true" => TokenKind::KwTrue,
            "false" => TokenKind::KwFalse,
            "usize" => TokenKind::KwUsize,
            "Bool" => TokenKind::KwBool,
            "Bits" => TokenKind::KwBits,
            "UInt" => TokenKind::KwUInt,
            "SInt" => TokenKind::KwSInt,
            "Vec" => TokenKind::KwVec,
            "Clock" => TokenKind::KwClock,
            "Reset" => TokenKind::KwReset,
            "async" => TokenKind::KwAsync,
            "sync" => TokenKind::KwSync,
            "high" => TokenKind::KwHigh,
            "low" => TokenKind::KwLow,
            _ => TokenKind::Ident(text.to_string()),
        };
        Token {
            kind,
            span: Span::new(self.file, start, self.pos),
        }
    }

    fn match_operator(&self) -> Option<(TokenKind, usize)> {
        let b0 = self.peek()?;
        let b1 = self.peek_at(1);
        let b2 = self.peek_at(2);

        let res = match (b0, b1, b2) {
            // 3-char operators
            (b'.', Some(b'.'), Some(b'=')) => (TokenKind::DotDotEq, 3),

            // 2-char operators (note: `<>` before `<=`/`<<`/`<`)
            (b'<', Some(b'>'), _) => (TokenKind::Connect, 2),
            (b'.', Some(b'.'), _) => (TokenKind::DotDot, 2),
            (b'=', Some(b'>'), _) => (TokenKind::FatArrow, 2),
            (b':', Some(b':'), _) => (TokenKind::ColonColon, 2),
            (b'&', Some(b'&'), _) => (TokenKind::AndAnd, 2),
            (b'|', Some(b'|'), _) => (TokenKind::OrOr, 2),
            (b'=', Some(b'='), _) => (TokenKind::EqEq, 2),
            (b'!', Some(b'='), _) => (TokenKind::BangEq, 2),
            (b'<', Some(b'='), _) => (TokenKind::LtEq, 2),
            (b'>', Some(b'='), _) => (TokenKind::GtEq, 2),
            (b'<', Some(b'<'), _) => (TokenKind::Shl, 2),
            (b'>', Some(b'>'), _) => (TokenKind::Shr, 2),

            // 1-char operators & punctuation
            (b'+', _, _) => (TokenKind::Plus, 1),
            (b'-', _, _) => (TokenKind::Minus, 1),
            (b'*', _, _) => (TokenKind::Star, 1),
            (b'&', _, _) => (TokenKind::Amp, 1),
            (b'|', _, _) => (TokenKind::Pipe, 1),
            (b'^', _, _) => (TokenKind::Caret, 1),
            (b'~', _, _) => (TokenKind::Tilde, 1),
            (b'!', _, _) => (TokenKind::Bang, 1),
            (b'=', _, _) => (TokenKind::Eq, 1),
            (b'<', _, _) => (TokenKind::Lt, 1),
            (b'>', _, _) => (TokenKind::Gt, 1),
            (b'?', _, _) => (TokenKind::Question, 1),
            (b':', _, _) => (TokenKind::Colon, 1),
            (b';', _, _) => (TokenKind::Semi, 1),
            (b',', _, _) => (TokenKind::Comma, 1),
            (b'.', _, _) => (TokenKind::Dot, 1),
            (b'(', _, _) => (TokenKind::LParen, 1),
            (b')', _, _) => (TokenKind::RParen, 1),
            (b'{', _, _) => (TokenKind::LBrace, 1),
            (b'}', _, _) => (TokenKind::RBrace, 1),
            (b'[', _, _) => (TokenKind::LBracket, 1),
            (b']', _, _) => (TokenKind::RBracket, 1),
            _ => return None,
        };
        Some(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lex_ok(src: &str) -> Vec<Token> {
        let mut diags = DiagnosticBag::new();
        let tokens = lex(FileId(0), src, &mut diags);
        assert!(
            !diags.has_errors(),
            "unexpected diagnostics: {:?}",
            diags.items()
        );
        tokens
    }

    fn kinds(tokens: &[Token]) -> Vec<TokenKind> {
        tokens.iter().map(|t| t.kind.clone()).collect()
    }

    #[test]
    fn lexes_valid_sized_literals() {
        let tokens = lex_ok("8'hFF 4'b10_10 8'sd5 16'o77 8'H_ab 12'SB101_0 32'D_1_024");
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::SizedInt(SizedInt {
                    width: 8,
                    signed: false,
                    base: IntBase::Hex,
                    value: 0xFF,
                }),
                TokenKind::SizedInt(SizedInt {
                    width: 4,
                    signed: false,
                    base: IntBase::Bin,
                    value: 0b1010,
                }),
                TokenKind::SizedInt(SizedInt {
                    width: 8,
                    signed: true,
                    base: IntBase::Dec,
                    value: 5,
                }),
                TokenKind::SizedInt(SizedInt {
                    width: 16,
                    signed: false,
                    base: IntBase::Oct,
                    value: 0o77,
                }),
                TokenKind::SizedInt(SizedInt {
                    width: 8,
                    signed: false,
                    base: IntBase::Hex,
                    value: 0xAB,
                }),
                TokenKind::SizedInt(SizedInt {
                    width: 12,
                    signed: true,
                    base: IntBase::Bin,
                    value: 0b1010,
                }),
                TokenKind::SizedInt(SizedInt {
                    width: 32,
                    signed: false,
                    base: IntBase::Dec,
                    value: 1024,
                }),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_unsized_literals_and_ranges() {
        let tokens = lex_ok("0 42 0xFF 0X_1a 0b1010 0o77 1_000 0..4 0..=4");
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::Int(0),
                TokenKind::Int(42),
                TokenKind::Int(0xFF),
                TokenKind::Int(0x1A),
                TokenKind::Int(0b1010),
                TokenKind::Int(0o77),
                TokenKind::Int(1000),
                TokenKind::Int(0),
                TokenKind::DotDot,
                TokenKind::Int(4),
                TokenKind::Int(0),
                TokenKind::DotDotEq,
                TokenKind::Int(4),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_u128_max_literal() {
        let tokens = lex_ok("128'hFFFFFFFF_FFFFFFFF_FFFFFFFF_FFFFFFFF 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF");
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::SizedInt(SizedInt {
                    width: 128,
                    signed: false,
                    base: IntBase::Hex,
                    value: u128::MAX,
                }),
                TokenKind::Int(u128::MAX),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_comments_with_utf8_crlf_and_indentation() {
        let src = "// 计数器模块\r\n//  indented\n//\r\n// \n/* block 注释\n   multiline */ x: Bool; // trailing\n// standalone after trailing";
        let tokens = lex_ok(src);
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::Comment("计数器模块".to_string()),
                TokenKind::Comment(" indented".to_string()),
                TokenKind::Comment("".to_string()),
                TokenKind::Comment("".to_string()),
                TokenKind::Ident("x".to_string()),
                TokenKind::Colon,
                TokenKind::KwBool,
                TokenKind::Semi,
                TokenKind::TrailingComment("trailing".to_string()),
                TokenKind::Comment("standalone after trailing".to_string()),
                TokenKind::Eof,
            ]
        );
        // Verify EOF span is at end of source
        assert_eq!(
            tokens.last().unwrap().span,
            Span::new(FileId(0), src.len(), src.len())
        );
    }

    #[test]
    fn lexes_trailing_vs_standalone_comments_with_block_comments() {
        let src = concat!(
            "// line 1 standalone\n",
            "a = 1; // same line trailing\r\n",
            "    // indented standalone\n",
            "b = 2 /* inline block */ // still trailing\n",
            "c = 3 /* multiline\n block */ // standalone after multiline block\n",
        );
        let tokens = lex_ok(src);
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::Comment("line 1 standalone".to_string()),
                TokenKind::Ident("a".to_string()),
                TokenKind::Eq,
                TokenKind::Int(1),
                TokenKind::Semi,
                TokenKind::TrailingComment("same line trailing".to_string()),
                TokenKind::Comment("indented standalone".to_string()),
                TokenKind::Ident("b".to_string()),
                TokenKind::Eq,
                TokenKind::Int(2),
                TokenKind::TrailingComment("still trailing".to_string()),
                TokenKind::Ident("c".to_string()),
                TokenKind::Eq,
                TokenKind::Int(3),
                TokenKind::Comment("standalone after multiline block".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_keywords_and_identifiers_including_wildcard_and_removed_wire_reg() {
        let src = concat!(
            "import as const enum bundle module domain on area init ",
            "next next_when inst in out master slave for gen if else match ",
            "true false usize Bool Bits UInt SInt Vec Clock Reset async sync high low ",
            "wire reg _ foo_1 uint bool reset"
        );
        let tokens = lex_ok(src);
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::KwImport,
                TokenKind::KwAs,
                TokenKind::KwConst,
                TokenKind::KwEnum,
                TokenKind::KwBundle,
                TokenKind::KwModule,
                TokenKind::KwDomain,
                TokenKind::KwOn,
                TokenKind::KwArea,
                TokenKind::KwInit,
                TokenKind::KwNext,
                TokenKind::KwNextWhen,
                TokenKind::KwInst,
                TokenKind::KwIn,
                TokenKind::KwOut,
                TokenKind::KwMaster,
                TokenKind::KwSlave,
                TokenKind::KwFor,
                TokenKind::KwGen,
                TokenKind::KwIf,
                TokenKind::KwElse,
                TokenKind::KwMatch,
                TokenKind::KwTrue,
                TokenKind::KwFalse,
                TokenKind::KwUsize,
                TokenKind::KwBool,
                TokenKind::KwBits,
                TokenKind::KwUInt,
                TokenKind::KwSInt,
                TokenKind::KwVec,
                TokenKind::KwClock,
                TokenKind::KwReset,
                TokenKind::KwAsync,
                TokenKind::KwSync,
                TokenKind::KwHigh,
                TokenKind::KwLow,
                TokenKind::Ident("wire".to_string()),
                TokenKind::Ident("reg".to_string()),
                TokenKind::Ident("_".to_string()),
                TokenKind::Ident("foo_1".to_string()),
                TokenKind::Ident("uint".to_string()),
                TokenKind::Ident("bool".to_string()),
                TokenKind::Ident("reset".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_all_multi_and_single_char_operators() {
        let src = "<> <= >= << >> == != && || => :: .. ..= + - * & | ^ ~ ! = < > ? : ; , . ( ) { } [ ]";
        let tokens = lex_ok(src);
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::Connect,
                TokenKind::LtEq,
                TokenKind::GtEq,
                TokenKind::Shl,
                TokenKind::Shr,
                TokenKind::EqEq,
                TokenKind::BangEq,
                TokenKind::AndAnd,
                TokenKind::OrOr,
                TokenKind::FatArrow,
                TokenKind::ColonColon,
                TokenKind::DotDot,
                TokenKind::DotDotEq,
                TokenKind::Plus,
                TokenKind::Minus,
                TokenKind::Star,
                TokenKind::Amp,
                TokenKind::Pipe,
                TokenKind::Caret,
                TokenKind::Tilde,
                TokenKind::Bang,
                TokenKind::Eq,
                TokenKind::Lt,
                TokenKind::Gt,
                TokenKind::Question,
                TokenKind::Colon,
                TokenKind::Semi,
                TokenKind::Comma,
                TokenKind::Dot,
                TokenKind::LParen,
                TokenKind::RParen,
                TokenKind::LBrace,
                TokenKind::RBrace,
                TokenKind::LBracket,
                TokenKind::RBracket,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn lexes_string_literals_with_escapes_and_utf8() {
        let src = r#""hello\n\t\"world\"\\中文""#;
        let tokens = lex_ok(src);
        assert_eq!(
            kinds(&tokens),
            vec![
                TokenKind::Str("hello\n\t\"world\"\\中文".to_string()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn rejects_invalid_binary_digit_with_e001() {
        let mut diags = DiagnosticBag::new();
        let tokens = lex(FileId(0), "4'b1020", &mut diags);
        assert_eq!(diags.items().len(), 1);
        assert_eq!(diags.items()[0].code, "E001");
        assert_eq!(kinds(&tokens), vec![TokenKind::Eof]);
    }

    #[test]
    fn rejects_zero_width_sized_literal_with_e001() {
        let mut diags = DiagnosticBag::new();
        let tokens = lex(FileId(0), "0'd0", &mut diags);
        assert_eq!(diags.items().len(), 1);
        assert_eq!(diags.items()[0].code, "E001");
        assert_eq!(diags.items()[0].labels[0].span, Span::new(FileId(0), 0, 4));
        assert_eq!(kinds(&tokens), vec![TokenKind::Eof]);
    }

    #[test]
    fn rejects_empty_digits_and_overflow_with_e001() {
        for bad in [
            "8'h",
            "8'h___",
            "0x",
            "0b_",
            "0o89",
            "8'z1",
            "0x100000000000000000000000000000000",
            "129'h100000000000000000000000000000000",
        ] {
            let mut diags = DiagnosticBag::new();
            let _ = lex(FileId(0), bad, &mut diags);
            assert!(
                diags.has_errors() && diags.items().iter().all(|d| d.code == "E001"),
                "expected E001 for `{bad}`, got {:?}",
                diags.items()
            );
        }
    }

    #[test]
    fn rejects_unterminated_string_and_raw_newline_with_e001() {
        let mut diags1 = DiagnosticBag::new();
        let _ = lex(FileId(0), "\"unterminated", &mut diags1);
        assert_eq!(diags1.items().len(), 1);
        assert_eq!(diags1.items()[0].code, "E001");

        let mut diags2 = DiagnosticBag::new();
        let tokens2 = lex(FileId(0), "\"raw\nwire a;", &mut diags2);
        assert_eq!(diags2.items().len(), 1);
        assert_eq!(diags2.items()[0].code, "E001");
        assert_eq!(
            kinds(&tokens2),
            vec![
                TokenKind::Ident("wire".to_string()),
                TokenKind::Ident("a".to_string()),
                TokenKind::Semi,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn rejects_unterminated_block_comment_with_e001() {
        for bad in ["/* unterminated", "/*/"] {
            let mut diags = DiagnosticBag::new();
            let tokens = lex(FileId(0), bad, &mut diags);
            assert_eq!(diags.items().len(), 1, "for `{bad}`");
            assert_eq!(diags.items()[0].code, "E001");
            assert_eq!(kinds(&tokens), vec![TokenKind::Eof]);
        }
    }

    #[test]
    fn rejects_unexpected_ascii_and_utf8_characters_with_e001() {
        let mut diags = DiagnosticBag::new();
        let tokens = lex(FileId(0), "@ 中 wire", &mut diags);
        assert_eq!(diags.items().len(), 2);
        assert_eq!(diags.items()[0].code, "E001");
        assert_eq!(diags.items()[1].code, "E001");
        assert_eq!(
            kinds(&tokens),
            vec![TokenKind::Ident("wire".to_string()), TokenKind::Eof]
        );
    }

    #[test]
    fn handles_empty_input_exact_spans_and_unknown_escape() {
        let empty = lex_ok("");
        assert_eq!(
            empty,
            vec![Token {
                kind: TokenKind::Eof,
                span: Span::new(FileId(0), 0, 0),
            }]
        );

        let src = "a<>b";
        let tokens = lex_ok(src);
        assert_eq!(
            tokens,
            vec![
                Token {
                    kind: TokenKind::Ident("a".to_string()),
                    span: Span::new(FileId(0), 0, 1),
                },
                Token {
                    kind: TokenKind::Connect,
                    span: Span::new(FileId(0), 1, 3),
                },
                Token {
                    kind: TokenKind::Ident("b".to_string()),
                    span: Span::new(FileId(0), 3, 4),
                },
                Token {
                    kind: TokenKind::Eof,
                    span: Span::new(FileId(0), 4, 4),
                },
            ]
        );

        let mut diags = DiagnosticBag::new();
        let tokens = lex(FileId(0), r#""bad\q" wire"#, &mut diags);
        assert_eq!(diags.items().len(), 1);
        assert_eq!(diags.items()[0].code, "E001");
        assert_eq!(
            kinds(&tokens),
            vec![TokenKind::Ident("wire".to_string()), TokenKind::Eof]
        );
    }
}
