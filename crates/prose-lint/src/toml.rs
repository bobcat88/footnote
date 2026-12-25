//! The TOML subset rule packs and config files use: `key = value`, `[[table]]`, comments, strings, integers,
//! booleans and (multi-line) arrays of strings. Anything else is refused with its line number.
//! Also compiled into `build.rs`, so it uses `std` only.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
    List(Vec<String>),
}

#[derive(Debug, Default)]
pub struct Table {
    pub entries: Vec<(String, Value)>,
}

impl Table {
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

#[derive(Debug, Default)]
pub struct Document {
    pub root: Table,
    /// `[[name]]` tables in file order.
    pub tables: Vec<(String, Table)>,
}

struct Cursor<'a> {
    rest: &'a str,
    line: usize,
}

impl<'a> Cursor<'a> {
    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let mut chars = self.rest.chars();
        let c = chars.next()?;
        self.rest = chars.as_str();
        if c == '\n' {
            self.line = self.line.saturating_add(1);
        }
        Some(c)
    }

    /// Skip blanks and comments; `newlines` also skips line breaks.
    fn skip(&mut self, newlines: bool) {
        while let Some(c) = self.peek() {
            if c == ' ' || c == '\t' || c == '\r' || (newlines && c == '\n') {
                self.bump();
            } else if c == '#' {
                while self.peek().is_some_and(|c| c != '\n') {
                    self.bump();
                }
            } else {
                break;
            }
        }
    }

    fn error(&self, what: &str) -> String {
        format!("line {}: {what}", self.line)
    }

    fn key(&mut self) -> Result<&'a str, String> {
        let start = self.rest;
        let len = start
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(start.len());
        let (key, rest) = start.split_at(len);
        if key.is_empty() {
            return Err(self.error("expected a key"));
        }
        self.rest = rest;
        Ok(key)
    }

    fn expect(&mut self, c: char) -> Result<(), String> {
        if self.bump() == Some(c) {
            Ok(())
        } else {
            Err(self.error(&format!("expected `{c}`")))
        }
    }

    fn string(&mut self) -> Result<String, String> {
        let quote = self.bump().ok_or_else(|| self.error("expected a string"))?;
        if quote != '"' && quote != '\'' {
            return Err(self.error("expected a quoted string"));
        }
        let mut out = String::new();
        loop {
            match self.bump() {
                None | Some('\n') => return Err(self.error("unterminated string")),
                Some(c) if c == quote => return Ok(out),
                Some('\\') if quote == '"' => out.push(self.escape()?),
                Some(c) => out.push(c),
            }
        }
    }

    fn escape(&mut self) -> Result<char, String> {
        match self.bump() {
            Some('n') => Ok('\n'),
            Some('t') => Ok('\t'),
            Some('"') => Ok('"'),
            Some('\\') => Ok('\\'),
            Some('u') => {
                let hex = self
                    .rest
                    .get(..4)
                    .ok_or_else(|| self.error("short \\u escape"))?;
                let c = u32::from_str_radix(hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| self.error("bad \\u escape"))?;
                self.rest = self.rest.get(4..).unwrap_or("");
                Ok(c)
            }
            _ => Err(self.error("unsupported escape")),
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        match self.peek() {
            Some('"' | '\'') => Ok(Value::Str(self.string()?)),
            Some('[') => {
                self.bump();
                let mut items = Vec::new();
                loop {
                    self.skip(true);
                    if self.peek() == Some(']') {
                        self.bump();
                        return Ok(Value::List(items));
                    }
                    items.push(self.string()?);
                    self.skip(true);
                    match self.bump() {
                        Some(',') => {}
                        Some(']') => return Ok(Value::List(items)),
                        _ => return Err(self.error("expected `,` or `]`")),
                    }
                }
            }
            _ => {
                let len = self
                    .rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                    .unwrap_or(self.rest.len());
                let (word, rest) = self.rest.split_at(len);
                let value = match word {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => Value::Int(word.parse().map_err(|_| self.error("unsupported value"))?),
                };
                self.rest = rest;
                Ok(value)
            }
        }
    }
}

pub fn parse(text: &str) -> Result<Document, String> {
    let mut cursor = Cursor {
        rest: text,
        line: 1,
    };
    let mut doc = Document::default();
    loop {
        cursor.skip(true);
        let Some(first) = cursor.peek() else {
            return Ok(doc);
        };
        if first == '[' {
            cursor.bump();
            cursor.expect('[')?;
            let name = cursor.key()?.to_owned();
            cursor.expect(']')?;
            cursor.expect(']')?;
            doc.tables.push((name, Table::default()));
        } else {
            let key = cursor.key()?.to_owned();
            cursor.skip(false);
            cursor.expect('=')?;
            cursor.skip(false);
            let value = cursor.value()?;
            let table = match doc.tables.last_mut() {
                Some((_, table)) => table,
                None => &mut doc.root,
            };
            if table.get(&key).is_some() {
                return Err(cursor.error(&format!("duplicate key `{key}`")));
            }
            table.entries.push((key, value));
        }
        cursor.skip(false);
        if cursor.peek().is_some_and(|c| c != '\n') {
            return Err(cursor.error("unexpected text after the value"));
        }
    }
}
