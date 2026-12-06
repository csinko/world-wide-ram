//! Tokenizer for `.orb` source files.

use crate::checker::CheckError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    AtReg,
    AtRegional,
    AtOcean,
    KwReg,
    KwRing,
    KwVar,
    KwConst,
    KwFn,
    KwReturn,
    KwPass,
    KwWhen,
    KwLet,
    KwIf,
    KwElse,
    KwWhile,
    KwFor,
    KwIn,
    KwBreak,
    KwContinue,
    KwTrue,
    KwFalse,
    KwCommitStar,
    KwSortChunk,
    KwSwapPkt,
    Ident(String),
    Int(i64),
    Colon,
    Semi,
    Comma,
    Dot,
    DotDot,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Eq,
    EqEq,
    Bang,
    BangEq,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PlusEq,
    MinusEq,
    StarEq,
    SlashEq,
    PercentEq,
    AmpEq,
    PipeEq,
    CaretEq,
    ShlEq,
    ShrEq,
    UShrEq,
    AndAnd,
    OrOr,
    Amp,
    Pipe,
    Caret,
    Shl,
    Shr,
    UShr,
    Eof,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
}

pub fn tokenize(src: &str) -> Result<Vec<Token>, CheckError> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut line = 1usize;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let c = bytes[i] as char;

        if matches!(c, ' ' | '\t' | '\r') {
            i += 1;
            continue;
        }
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c == '/' && bytes.get(i + 1) == Some(&b'/') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Character literals: '#', '.', '\n', '\r', '\t', '\\', '\'', '\0'
        if c == '\'' {
            i += 1;
            if i >= bytes.len() {
                return Err(CheckError::new(
                    "E002",
                    line,
                    "unterminated character literal",
                ));
            }
            let ch_byte: u8 = if bytes[i] == b'\\' {
                i += 1;
                if i >= bytes.len() {
                    return Err(CheckError::new(
                        "E002",
                        line,
                        "unterminated escape in character literal",
                    ));
                }
                let esc = match bytes[i] {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'0' => 0,
                    b'\\' => b'\\',
                    b'\'' => b'\'',
                    other => {
                        return Err(CheckError::new(
                            "E002",
                            line,
                            format!("unknown character escape '\\{}'", other as char),
                        ));
                    }
                };
                i += 1;
                esc
            } else {
                let b = bytes[i];
                i += 1;
                b
            };
            if bytes.get(i) != Some(&b'\'') {
                return Err(CheckError::new(
                    "E002",
                    line,
                    "expected closing '\'' in character literal",
                ));
            }
            i += 1;
            tokens.push(Token {
                kind: TokenKind::Int(ch_byte as i64),
                line,
            });
            continue;
        }

        if c == '@' {
            i += 1;
            let start = i;
            while i < bytes.len() && (bytes[i] as char).is_ascii_alphanumeric() {
                i += 1;
            }
            let tier = &src[start..i];
            let kind = match tier {
                "reg" => TokenKind::AtReg,
                "regional" => TokenKind::AtRegional,
                "ocean" => TokenKind::AtOcean,
                other => {
                    return Err(CheckError::new(
                        "E001",
                        line,
                        format!(
                            "unknown memory tier '@{other}' (valid tiers: @reg, @regional, @ocean)"
                        ),
                    ));
                }
            };
            tokens.push(Token { kind, line });
            continue;
        }

        if c.is_ascii_digit() {
            let val: i64 = if c == '0'
                && matches!(bytes.get(i + 1), Some(b'x' | b'X' | b'b' | b'B'))
            {
                let radix = if matches!(bytes[i + 1], b'x' | b'X') {
                    16
                } else {
                    2
                };
                i += 2;
                let start = i;
                while i < bytes.len()
                    && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                let raw: String = src[start..i].chars().filter(|&ch| ch != '_').collect();
                if raw.is_empty() {
                    return Err(CheckError::new(
                        "E002",
                        line,
                        "empty hex or binary integer literal",
                    ));
                }
                let uval = u64::from_str_radix(&raw, radix).map_err(|_| {
                    CheckError::new("E002", line, format!("invalid integer literal '{raw}'"))
                })?;
                uval as i64
            } else {
                let start = i;
                while i < bytes.len() && ((bytes[i] as char).is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
                let raw: String = src[start..i].chars().filter(|&ch| ch != '_').collect();
                raw.parse().map_err(|_| {
                    CheckError::new("E002", line, format!("invalid integer literal '{raw}'"))
                })?
            };
            tokens.push(Token {
                kind: TokenKind::Int(val),
                line,
            });
            continue;
        }

        if c.is_ascii_alphabetic() || c == '_' {
            let start = i;
            while i < bytes.len()
                && ((bytes[i] as char).is_ascii_alphanumeric() || bytes[i] == b'_')
            {
                i += 1;
            }
            let word = &src[start..i];
            let kind = match word {
                "reg" => TokenKind::KwReg,
                "ring" => TokenKind::KwRing,
                "var" => TokenKind::KwVar,
                "const" => TokenKind::KwConst,
                "fn" => TokenKind::KwFn,
                "return" => TokenKind::KwReturn,
                "pass" => TokenKind::KwPass,
                "when" => TokenKind::KwWhen,
                "let" => TokenKind::KwLet,
                "if" => TokenKind::KwIf,
                "else" => TokenKind::KwElse,
                "while" => TokenKind::KwWhile,
                "for" => TokenKind::KwFor,
                "in" => TokenKind::KwIn,
                "break" => TokenKind::KwBreak,
                "continue" => TokenKind::KwContinue,
                "true" => TokenKind::KwTrue,
                "false" => TokenKind::KwFalse,
                "commit_star" => TokenKind::KwCommitStar,
                "sort_chunk" => TokenKind::KwSortChunk,
                "swap_pkt" => TokenKind::KwSwapPkt,
                _ => TokenKind::Ident(word.to_string()),
            };
            tokens.push(Token { kind, line });
            continue;
        }

        // 4-char & 3-char shift-assign / shift tokens
        if c == '>' && bytes.get(i + 1) == Some(&b'>') && bytes.get(i + 2) == Some(&b'>') {
            if bytes.get(i + 3) == Some(&b'=') {
                i += 4;
                tokens.push(Token {
                    kind: TokenKind::UShrEq,
                    line,
                });
            } else {
                i += 3;
                tokens.push(Token {
                    kind: TokenKind::UShr,
                    line,
                });
            }
            continue;
        }
        if c == '<' && bytes.get(i + 1) == Some(&b'<') && bytes.get(i + 2) == Some(&b'=') {
            i += 3;
            tokens.push(Token {
                kind: TokenKind::ShlEq,
                line,
            });
            continue;
        }
        if c == '>' && bytes.get(i + 1) == Some(&b'>') && bytes.get(i + 2) == Some(&b'=') {
            i += 3;
            tokens.push(Token {
                kind: TokenKind::ShrEq,
                line,
            });
            continue;
        }

        let pair = bytes.get(i + 1).map(|&next| (c, next as char));
        let kind = match pair {
            Some(('=', '=')) => {
                i += 2;
                TokenKind::EqEq
            }
            Some(('!', '=')) => {
                i += 2;
                TokenKind::BangEq
            }
            Some(('<', '=')) => {
                i += 2;
                TokenKind::Le
            }
            Some(('>', '=')) => {
                i += 2;
                TokenKind::Ge
            }
            Some(('&', '&')) => {
                i += 2;
                TokenKind::AndAnd
            }
            Some(('|', '|')) => {
                i += 2;
                TokenKind::OrOr
            }
            Some(('<', '<')) => {
                i += 2;
                TokenKind::Shl
            }
            Some(('>', '>')) => {
                i += 2;
                TokenKind::Shr
            }
            Some(('.', '.')) => {
                i += 2;
                TokenKind::DotDot
            }
            Some(('+', '=')) => {
                i += 2;
                TokenKind::PlusEq
            }
            Some(('-', '=')) => {
                i += 2;
                TokenKind::MinusEq
            }
            Some(('*', '=')) => {
                i += 2;
                TokenKind::StarEq
            }
            Some(('/', '=')) => {
                i += 2;
                TokenKind::SlashEq
            }
            Some(('%', '=')) => {
                i += 2;
                TokenKind::PercentEq
            }
            Some(('&', '=')) => {
                i += 2;
                TokenKind::AmpEq
            }
            Some(('|', '=')) => {
                i += 2;
                TokenKind::PipeEq
            }
            Some(('^', '=')) => {
                i += 2;
                TokenKind::CaretEq
            }
            _ => {
                i += 1;
                match c {
                    ':' => TokenKind::Colon,
                    ';' => TokenKind::Semi,
                    ',' => TokenKind::Comma,
                    '.' => TokenKind::Dot,
                    '(' => TokenKind::LParen,
                    ')' => TokenKind::RParen,
                    '{' => TokenKind::LBrace,
                    '}' => TokenKind::RBrace,
                    '[' => TokenKind::LBracket,
                    ']' => TokenKind::RBracket,
                    '=' => TokenKind::Eq,
                    '!' => TokenKind::Bang,
                    '<' => TokenKind::Lt,
                    '>' => TokenKind::Gt,
                    '+' => TokenKind::Plus,
                    '-' => TokenKind::Minus,
                    '*' => TokenKind::Star,
                    '/' => TokenKind::Slash,
                    '%' => TokenKind::Percent,
                    '&' => TokenKind::Amp,
                    '|' => TokenKind::Pipe,
                    '^' => TokenKind::Caret,
                    other => {
                        return Err(CheckError::new(
                            "E003",
                            line,
                            format!("unexpected character '{other}'"),
                        ));
                    }
                }
            }
        };
        tokens.push(Token { kind, line });
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        line,
    });
    Ok(tokens)
}
