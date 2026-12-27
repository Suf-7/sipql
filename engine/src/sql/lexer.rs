use crate::types::Result;

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    /// Unquoted words keep their spelling. Keywords are matched without case.
    Word(String),
    Quoted(String),
    Str(String),
    Num(String),
    Sym(&'static str),
    End,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub tok: Tok,
    pub at: usize,
}

const SYMBOLS: [&str; 24] = [
    "<>", "!=", "<=", ">=", "||", "::", "(", ")", ",", ".", "+", "-", "*", "/", "%", "=", "<", ">", ";", "[", "]", "{",
    "}", ":",
];

pub fn lex(sql: &str) -> Result<Vec<Token>> {
    let b = sql.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    'next: while i < b.len() {
        let at = i;
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"--") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            i = sql[i..].find("*/").map(|p| i + p + 2).ok_or("Unclosed comment")?;
            continue;
        }
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Token { tok: Tok::Word(sql[at..i].into()), at });
            continue;
        }
        if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.' || b[i] == b'_') {
                i += 1;
            }
            if i < b.len() && (b[i] | 32) == b'e' {
                let mut j = i + 1;
                if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
                    j += 1;
                }
                if j < b.len() && b[j].is_ascii_digit() {
                    while j < b.len() && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    i = j;
                }
            }
            out.push(Token { tok: Tok::Num(sql[at..i].replace('_', "")), at });
            continue;
        }
        if c == b'\'' || c == b'"' {
            let mut s = String::new();
            i += 1;
            loop {
                let end = sql[i..].find(c as char).map(|p| i + p).ok_or(if c == b'"' {
                    "Unclosed double quote"
                } else {
                    "Unclosed string: add a closing '"
                })?;
                s += &sql[i..end];
                i = end + 1;
                // A doubled quote stands for one quote.
                if b.get(i) != Some(&c) {
                    break;
                }
                s.push(c as char);
                i += 1;
            }
            out.push(Token { tok: if c == b'"' { Tok::Quoted(s) } else { Tok::Str(s) }, at });
            continue;
        }
        for s in SYMBOLS {
            if sql[i..].starts_with(s) {
                out.push(Token { tok: Tok::Sym(s), at });
                i += s.len();
                continue 'next;
            }
        }
        return Err(format!("Unexpected character '{}' at position {}", sql[i..].chars().next().unwrap(), at + 1));
    }
    out.push(Token { tok: Tok::End, at: sql.len() });
    Ok(out)
}
