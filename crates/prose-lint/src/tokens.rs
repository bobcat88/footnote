//! Words and punctuation of one masked block, with their line and sentence ends.

#[derive(Debug)]
pub struct Token {
    /// Lowercase, straight apostrophe.
    pub norm: String,
    pub line: usize,
    pub word: bool,
    /// A `.`, `!` or `?` that ends its sentence.
    pub terminal: bool,
}

fn joins(c: char) -> bool {
    matches!(c, '\'' | '\u{2019}' | '-' | '_' | '.')
}

pub fn tokenize(text: &str, first_line: usize) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut line = first_line;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\n' {
            line += 1;
        } else if c.is_alphanumeric() {
            let mut norm = String::new();
            norm.extend(c.to_lowercase());
            while let Some(&n) = chars.peek() {
                if n.is_alphanumeric() {
                    norm.extend(n.to_lowercase());
                    chars.next();
                } else if joins(n) {
                    let mut ahead = chars.clone();
                    ahead.next();
                    if !ahead.peek().is_some_and(|a| a.is_alphanumeric()) {
                        break;
                    }
                    norm.push(if n == '\u{2019}' { '\'' } else { n });
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(Token {
                norm,
                line,
                word: true,
                terminal: false,
            });
        } else if matches!(c, '.' | '!' | '?' | ',' | ';' | ':') {
            let abbreviation = c == '.'
                && tokens
                    .last()
                    .is_some_and(|t| matches!(t.norm.as_str(), "e.g" | "i.e" | "vs" | "cf"));
            let closes = chars.peek().is_none_or(|n| {
                n.is_whitespace() || matches!(n, ')' | ']' | '*' | '_' | '"' | '\'' | '\u{201d}')
            });
            tokens.push(Token {
                norm: c.to_string(),
                line,
                word: false,
                terminal: matches!(c, '.' | '!' | '?') && closes && !abbreviation,
            });
        }
    }
    tokens
}

/// Token ranges of the sentences in one block.
pub fn sentences(tokens: &[Token]) -> impl Iterator<Item = &[Token]> {
    tokens
        .split_inclusive(|t| t.terminal)
        .filter(|s| s.iter().any(|t| t.word))
}

pub fn word_count(tokens: &[Token]) -> usize {
    tokens.iter().filter(|t| t.word).count()
}
