//! Tolerant JSON lexer for MongoDB command documents.
//!
//! Never panics on arbitrary UTF-8, truncated escape sequences, or malformed input. Every byte
//! of the input is covered contiguously on valid UTF-8 character boundaries. Inside objects, a
//! string token followed (ignoring whitespace) by `:` is classified as [`JsonTok::Operator`]
//! when its decoded text starts with `$`, and [`JsonTok::Key`] otherwise.

/// Token kind produced by [`lex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonTok {
    Whitespace,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Colon,
    Comma,
    Key,
    Operator,
    Str,
    Number,
    Bool,
    Null,
    Invalid,
}

/// Byte-span token produced by [`lex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonToken {
    pub kind: JsonTok,
    pub start: usize,
    pub end: usize,
}

impl JsonToken {
    /// The slice of `src` covered by this token.
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Container {
    Object,
    Array,
}

/// Lex `src` into contiguous byte-span JSON tokens.
pub fn lex(src: &str) -> Vec<JsonToken> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut tokens: Vec<JsonToken> = Vec::new();
    let mut i = 0;

    while i < len {
        let start = i;
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\n' | b'\r' => {
                i += 1;
                while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
                    i += 1;
                }
                tokens.push(JsonToken { kind: JsonTok::Whitespace, start, end: i });
            }
            b'{' => {
                i += 1;
                tokens.push(JsonToken { kind: JsonTok::LBrace, start, end: i });
            }
            b'}' => {
                i += 1;
                tokens.push(JsonToken { kind: JsonTok::RBrace, start, end: i });
            }
            b'[' => {
                i += 1;
                tokens.push(JsonToken { kind: JsonTok::LBracket, start, end: i });
            }
            b']' => {
                i += 1;
                tokens.push(JsonToken { kind: JsonTok::RBracket, start, end: i });
            }
            b':' => {
                i += 1;
                tokens.push(JsonToken { kind: JsonTok::Colon, start, end: i });
            }
            b',' => {
                i += 1;
                tokens.push(JsonToken { kind: JsonTok::Comma, start, end: i });
            }
            b'"' => {
                i = scan_string(src, i);
                tokens.push(JsonToken { kind: JsonTok::Str, start, end: i });
            }
            b'-' if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                i = scan_number(bytes, i);
                tokens.push(JsonToken { kind: JsonTok::Number, start, end: i });
            }
            b'0'..=b'9' => {
                i = scan_number(bytes, i);
                tokens.push(JsonToken { kind: JsonTok::Number, start, end: i });
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$') {
                    i += 1;
                }
                let kind = match &src[start..i] {
                    "true" | "false" => JsonTok::Bool,
                    "null" => JsonTok::Null,
                    _ => JsonTok::Invalid,
                };
                push_token(&mut tokens, kind, start, i);
            }
            _ => {
                let step = src[i..].chars().next().map_or(1, char::len_utf8);
                i += step;
                push_token(&mut tokens, JsonTok::Invalid, start, i);
            }
        }
    }

    classify_keys(src, &mut tokens);
    tokens
}

fn push_token(tokens: &mut Vec<JsonToken>, kind: JsonTok, start: usize, end: usize) {
    if kind == JsonTok::Invalid
        && let Some(last) = tokens.last_mut()
        && last.kind == JsonTok::Invalid
    {
        last.end = end;
        return;
    }
    tokens.push(JsonToken { kind, start, end });
}

fn scan_string(src: &str, start: usize) -> usize {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        match bytes[i] {
            b'"' => return i + 1,
            b'\\' => {
                i += 1;
                if i < len {
                    i += src[i..].chars().next().map_or(1, char::len_utf8);
                }
            }
            _ => {
                i += 1;
            }
        }
    }
    len
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start;
    if bytes.get(i) == Some(&b'-') {
        i += 1;
    }
    while i < len && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 2;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        let mut exp = i + 1;
        if matches!(bytes.get(exp), Some(b'+' | b'-')) {
            exp += 1;
        }
        if bytes.get(exp).is_some_and(u8::is_ascii_digit) {
            i = exp + 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
    }
    i
}

fn classify_keys(src: &str, tokens: &mut [JsonToken]) {
    let mut stack: Vec<Container> = Vec::new();
    let len = tokens.len();

    for i in 0..len {
        match tokens[i].kind {
            JsonTok::LBrace => stack.push(Container::Object),
            JsonTok::LBracket => stack.push(Container::Array),
            JsonTok::RBrace => {
                if let Some(pos) = stack.iter().rposition(|&c| c == Container::Object) {
                    stack.truncate(pos);
                }
            }
            JsonTok::RBracket => {
                if let Some(pos) = stack.iter().rposition(|&c| c == Container::Array) {
                    stack.truncate(pos);
                }
            }
            JsonTok::Str if stack.last() == Some(&Container::Object) => {
                let mut next = i + 1;
                while next < len && tokens[next].kind == JsonTok::Whitespace {
                    next += 1;
                }
                if next < len && tokens[next].kind == JsonTok::Colon {
                    let raw = tokens[i].text(src);
                    tokens[i].kind = if string_starts_with_dollar(raw) {
                        JsonTok::Operator
                    } else {
                        JsonTok::Key
                    };
                }
            }
            _ => {}
        }
    }
}

/// Whether the decoded text of a JSON string token `raw` (starting with `"`) begins with `$`,
/// accounting for both literal `$` and the RFC 8259 Unicode escape `\u0024`.
fn string_starts_with_dollar(raw: &str) -> bool {
    let Some(inner) = raw.strip_prefix('"') else {
        return false;
    };
    if inner.starts_with('$') {
        return true;
    }
    let bytes = inner.as_bytes();
    if bytes.len() >= 6
        && bytes[0] == b'\\'
        && bytes[1] == b'u'
        && bytes[2..6].iter().all(u8::is_ascii_hexdigit)
        && let Ok(code) = u32::from_str_radix(&inner[2..6], 16)
    {
        return code == u32::from(b'$');
    }
    false
}
