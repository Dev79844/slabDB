use crate::error::{DbError, DbResult};

#[derive(Clone, Debug, PartialEq)]
pub enum Token {
    /// An unquoted word, in lower case: a keyword or a name.
    Word(String),
    /// A name in double quotes: never a keyword.
    Quoted(String),
    Number(String),
    String(String),
    Symbol(&'static str),
    End,
}

// Longer symbols first, so that `<=` is not read as `<`.
const SYMBOLS: [&str; 16] =
    ["<=", ">=", "<>", "!=", "<", ">", "=", "(", ")", ",", ".", "+", "-", "*", "/", ";"];

pub fn lex(sql: &str) -> DbResult<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut rest = sql.trim_start();
    while let Some(c) = rest.chars().next() {
        if rest.starts_with("--") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if c == '\'' || c == '"' {
            let (text, after) = lex_quoted(rest, c)?;
            tokens.push(if c == '"' { Token::Quoted(text) } else { Token::String(text) });
            rest = after;
        } else if c.is_ascii_digit() || (c == '.' && rest[1..].starts_with(|c: char| c.is_ascii_digit())) {
            let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
            // Reject `1e5` and `12abc`, and do not read them as an alias.
            if rest[end..].starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                return Err(DbError::Syntax(format!("invalid number near \"{}\"", head(rest))));
            }
            tokens.push(Token::Number(rest[..end].to_string()));
            rest = &rest[end..];
        } else if c.is_alphabetic() || c == '_' {
            let end =
                rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
            tokens.push(Token::Word(rest[..end].to_lowercase()));
            rest = &rest[end..];
        } else if let Some(symbol) = SYMBOLS.iter().find(|s| rest.starts_with(**s)) {
            tokens.push(Token::Symbol(symbol));
            rest = &rest[symbol.len()..];
        } else {
            return Err(DbError::Syntax(format!("unexpected character '{c}'")));
        }
        rest = rest.trim_start();
    }
    tokens.push(Token::End);
    Ok(tokens)
}

/// Reads a quoted text; a doubled quote stands for one quote.
fn lex_quoted(input: &str, quote: char) -> DbResult<(String, &str)> {
    let mut text = String::new();
    let mut chars = input[1..].char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if c != quote {
            text.push(c);
        } else if chars.next_if(|&(_, c)| c == quote).is_some() {
            text.push(quote);
        } else {
            return Ok((text, &input[at + 2..]));
        }
    }
    Err(DbError::Syntax(format!("missing closing {quote}")))
}

fn head(s: &str) -> String {
    s.chars().take(20).collect()
}
