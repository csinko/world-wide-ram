use crate::checker::CheckError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    AtAir,
    AtRegional,
    AtOcean,
    KwReg,
    KwRing,
    KwVar,
    KwPass,
    KwWhen,
    KwLet,
    KwIf,
    KwElse,
    KwWhile,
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
    AndAnd,
    OrOr,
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
    let mut out = Vec::new();

    while i < bytes.len() {
        let c = bytes[i] as char;
        if c == ' ' || c == '\t' || c == '\r' {
            i += 1;
            continue;
        }
        if c == '\n' {
            line += 1;
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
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
                "air" => TokenKind::AtAir,
                "regional" => TokenKind::AtRegional,
                "ocean" => TokenKind::AtOcean,
                other => {
                    return Err(CheckError::new(
                        "E001",
                        line,
                        format!("unknown memory tier '@{other}' — valid tiers are @air, @regional, @ocean"),
                    ))
                }
            };
            out.push(Token { kind, line });
            continue;
        }
        if c.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && ((bytes[i] as char).is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
            let raw: String = src[start..i].chars().filter(|&ch| ch != '_').collect();
            let val: i64 = raw.parse().map_err(|_| {
                CheckError::new("E002", line, format!("invalid integer literal '{raw}'"))
            })?;
            out.push(Token { kind: TokenKind::Int(val), line });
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
                "pass" => TokenKind::KwPass,
                "when" => TokenKind::KwWhen,
                "let" => TokenKind::KwLet,
                "if" => TokenKind::KwIf,
                "else" => TokenKind::KwElse,
                "while" => TokenKind::KwWhile,
                "true" => TokenKind::KwTrue,
                "false" => TokenKind::KwFalse,
                "commit_star" => TokenKind::KwCommitStar,
                "sort_chunk" => TokenKind::KwSortChunk,
                "swap_pkt" => TokenKind::KwSwapPkt,
                _ => TokenKind::Ident(word.to_string()),
            };
            out.push(Token { kind, line });
            continue;
        }

        let two = if i + 1 < bytes.len() {
            Some((c, bytes[i + 1] as char))
        } else {
            None
        };

        let kind = match two {
            Some(('=', '=')) => { i += 2; TokenKind::EqEq }
            Some(('!', '=')) => { i += 2; TokenKind::BangEq }
            Some(('<', '=')) => { i += 2; TokenKind::Le }
            Some(('>', '=')) => { i += 2; TokenKind::Ge }
            Some(('&', '&')) => { i += 2; TokenKind::AndAnd }
            Some(('|', '|')) => { i += 2; TokenKind::OrOr }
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
                    other => {
                        return Err(CheckError::new(
                            "E003",
                            line,
                            format!("unexpected character '{other}'"),
                        ))
                    }
                }
            }
        };
        out.push(Token { kind, line });
    }

    out.push(Token { kind: TokenKind::Eof, line });
    Ok(out)
}
