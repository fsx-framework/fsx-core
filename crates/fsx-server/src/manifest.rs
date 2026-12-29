// SPDX-License-Identifier: GPL-3.0-only
//! The `fsx_*` access declarations of an `fxmanifest.lua`, read without executing Lua.
//!
//! A small lexer walks the whole file so that comments and strings are
//! skipped exactly as Lua skips them, then each declaration is read as
//! FXServer's manifest loader would call it: `key 'value'`, `key { 'a',
//! 'b' }`, or either one in parentheses. A table holds only string
//! literals. Everything that is not an `fsx_*` declaration is ignored.
//! The lexer is flat, never recursive, so nesting depth cannot exhaust it.

/// A manifest larger than this is refused unread.
pub const MAX_BYTES: u64 = 256 * 1024;
/// Declared values per resource, across every key.
pub const MAX_VALUES: usize = 512;
/// Bytes per declared value.
pub const MAX_VALUE_BYTES: usize = 256;

/// What a declaration asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Field {
    Requires,
    Grants,
    Offers,
    Stashes,
    ManageGroups,
    DataRead,
    Budgets,
    StashLimit,
}

/// The manifest keys of each field: the documented plural and the singular
/// FXServer stores a plural table under (it drops a final `s`, so
/// `fsx_stashes { }` becomes `fsx_stashe`; `fsx_stash` is accepted too).
const KEYS: [(&str, Field); 15] = [
    ("fsx_requires", Field::Requires),
    ("fsx_require", Field::Requires),
    ("fsx_grants", Field::Grants),
    ("fsx_grant", Field::Grants),
    ("fsx_offers", Field::Offers),
    ("fsx_offer", Field::Offers),
    ("fsx_stashes", Field::Stashes),
    ("fsx_stashe", Field::Stashes),
    ("fsx_stash", Field::Stashes),
    ("fsx_manage_groups", Field::ManageGroups),
    ("fsx_manage_group", Field::ManageGroups),
    ("fsx_data_read", Field::DataRead),
    ("fsx_budgets", Field::Budgets),
    ("fsx_budget", Field::Budgets),
    ("fsx_stash_limit", Field::StashLimit),
];

/// The index in [`KEYS`] of a manifest key.
fn key(name: &[u8]) -> Option<usize> {
    KEYS.iter().position(|(k, _)| k.as_bytes() == name)
}

/// One declared value and the line it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decl {
    pub field: Field,
    pub value: String,
    pub line: usize,
}

/// Why a manifest's declarations cannot be read, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    pub line: usize,
    pub reason: String,
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fxmanifest.lua line {}: {}", self.line, self.reason)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    /// One of the `fsx_*` keys above, by its index in [`KEYS`].
    Key(usize),
    /// Any other name, a number or a keyword.
    Word,
    Str(Vec<u8>),
    Punct(u8),
    End,
}

struct Lexer<'a> {
    src: &'a [u8],
    pos: usize,
    line: usize,
}

type Lexed<T> = Result<T, ManifestError>;

impl<'a> Lexer<'a> {
    fn new(src: &'a [u8]) -> Self {
        Lexer {
            src,
            pos: 0,
            line: 1,
        }
    }

    fn err<T>(&self, line: usize, reason: impl Into<String>) -> Lexed<T> {
        Err(ManifestError {
            line,
            reason: reason.into(),
        })
    }

    fn peek(&self, ahead: usize) -> Option<u8> {
        self.src.get(self.pos + ahead).copied()
    }

    /// Consume one byte, counting lines. `\r\n` and `\n\r` count once.
    fn bump(&mut self) -> Option<u8> {
        let b = self.peek(0)?;
        self.pos += 1;
        if b == b'\n' || b == b'\r' {
            if let Some(n) = self.peek(0)
                && (n == b'\n' || n == b'\r')
                && n != b
            {
                self.pos += 1;
            }
            self.line += 1;
            return Some(b'\n');
        }
        Some(b)
    }

    /// The level of a long bracket opening at `pos` (`[[` is 0, `[==[` is
    /// 2), without consuming it, or `None` when it is not one.
    fn long_open(&self) -> Option<usize> {
        if self.peek(0) != Some(b'[') {
            return None;
        }
        let mut level = 0;
        while self.peek(1 + level) == Some(b'=') {
            level += 1;
        }
        (self.peek(1 + level) == Some(b'[')).then_some(level)
    }

    /// A long string or comment body after its opening bracket.
    fn long_body(&mut self, level: usize, start: usize) -> Lexed<Vec<u8>> {
        self.pos += level + 2;
        // A newline right after the opening bracket is not part of it.
        if matches!(self.peek(0), Some(b'\n' | b'\r')) {
            self.bump();
        }
        let mut out = Vec::new();
        loop {
            match self.peek(0) {
                None => return self.err(start, "a long string or comment is not closed"),
                Some(b']')
                    if (1..=level).all(|i| self.peek(i) == Some(b'='))
                        && self.peek(level + 1) == Some(b']') =>
                {
                    self.pos += level + 2;
                    return Ok(out);
                }
                Some(_) => out.extend(self.bump()),
            }
        }
    }

    fn short_string(&mut self, quote: u8) -> Lexed<Vec<u8>> {
        let start = self.line;
        self.pos += 1;
        let mut out = Vec::new();
        loop {
            let Some(b) = self.peek(0) else {
                return self.err(start, "a string is not closed");
            };
            match b {
                b'\n' | b'\r' => return self.err(start, "a string is not closed on its line"),
                b'\\' => {
                    self.pos += 1;
                    self.escape(&mut out)?;
                }
                _ if b == quote => {
                    self.pos += 1;
                    return Ok(out);
                }
                _ => {
                    self.pos += 1;
                    out.push(b);
                }
            }
        }
    }

    /// One escape sequence after its backslash, as Lua 5.4 reads it.
    fn escape(&mut self, out: &mut Vec<u8>) -> Lexed<()> {
        let line = self.line;
        let Some(b) = self.peek(0) else {
            return self.err(line, "a string is not closed");
        };
        let simple = match b {
            b'a' => Some(7),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(11),
            b'\\' | b'"' | b'\'' => Some(b),
            _ => None,
        };
        if let Some(c) = simple {
            self.pos += 1;
            out.push(c);
            return Ok(());
        }
        match b {
            b'\n' | b'\r' => {
                self.bump();
                out.push(b'\n');
            }
            b'z' => {
                self.pos += 1;
                while self.peek(0).is_some_and(|c| c.is_ascii_whitespace()) {
                    self.bump();
                }
            }
            b'x' => {
                let hex = |c: Option<u8>| c.and_then(|c| (c as char).to_digit(16));
                match (hex(self.peek(1)), hex(self.peek(2))) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        self.pos += 3;
                    }
                    _ => return self.err(line, "\\x needs two hexadecimal digits"),
                }
            }
            b'0'..=b'9' => {
                let mut n: u32 = 0;
                let mut i = 0;
                while i < 3
                    && let Some(d @ b'0'..=b'9') = self.peek(0)
                {
                    n = n * 10 + u32::from(d - b'0');
                    self.pos += 1;
                    i += 1;
                }
                match u8::try_from(n) {
                    Ok(c) => out.push(c),
                    Err(_) => return self.err(line, "a decimal escape is above 255"),
                }
            }
            b'u' => {
                if self.peek(1) != Some(b'{') {
                    return self.err(line, "\\u needs {hexadecimal digits}");
                }
                self.pos += 2;
                let mut n: u32 = 0;
                let mut digits = 0;
                while let Some(d) = self.peek(0).and_then(|c| (c as char).to_digit(16)) {
                    n = n.saturating_mul(16).saturating_add(d);
                    digits += 1;
                    self.pos += 1;
                }
                let c = (digits > 0 && self.peek(0) == Some(b'}'))
                    .then(|| char::from_u32(n))
                    .flatten();
                let Some(c) = c else {
                    return self.err(line, "\\u{...} is not a Unicode scalar value");
                };
                self.pos += 1;
                let mut buf = [0; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            _ => return self.err(line, "a string has an unknown escape sequence"),
        }
        Ok(())
    }

    /// The next token and the line it starts on.
    fn next(&mut self) -> Lexed<(Tok, usize)> {
        loop {
            let Some(b) = self.peek(0) else {
                return Ok((Tok::End, self.line));
            };
            let line = self.line;
            match b {
                b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c => {
                    self.bump();
                }
                b'-' if self.peek(1) == Some(b'-') => {
                    self.pos += 2;
                    if let Some(level) = self.long_open() {
                        self.long_body(level, line)?;
                    } else {
                        while self.peek(0).is_some_and(|c| c != b'\n' && c != b'\r') {
                            self.pos += 1;
                        }
                    }
                }
                b'[' => {
                    return match self.long_open() {
                        Some(level) => Ok((Tok::Str(self.long_body(level, line)?), line)),
                        None => {
                            self.pos += 1;
                            Ok((Tok::Punct(b'['), line))
                        }
                    };
                }
                b'\'' | b'"' => return Ok((Tok::Str(self.short_string(b)?), line)),
                b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
                    let start = self.pos;
                    while self
                        .peek(0)
                        .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
                    {
                        self.pos += 1;
                    }
                    let tok = key(&self.src[start..self.pos]).map_or(Tok::Word, Tok::Key);
                    return Ok((tok, line));
                }
                b'0'..=b'9' => {
                    self.number();
                    return Ok((Tok::Word, line));
                }
                b'.' if self.peek(1).is_some_and(|c| c.is_ascii_digit()) => {
                    self.number();
                    return Ok((Tok::Word, line));
                }
                _ => {
                    self.pos += 1;
                    return Ok((Tok::Punct(b), line));
                }
            }
        }
    }

    /// Skip a numeral: digits, letters, `.` and an exponent's sign.
    fn number(&mut self) {
        while let Some(c) = self.peek(0) {
            let sign = (c == b'+' || c == b'-')
                && matches!(
                    self.src.get(self.pos.wrapping_sub(1)),
                    Some(b'e' | b'E' | b'p' | b'P')
                );
            if c.is_ascii_alphanumeric() || c == b'.' || c == b'_' || sign {
                self.pos += 1;
            } else {
                break;
            }
        }
    }
}

/// Read every `fsx_*` declaration of a manifest, in file order. A
/// declaration that is not one string or a table of strings, a value that
/// is not UTF-8 or too long, too many values, or a file Lua could not
/// lex is refused with its line.
pub fn declarations(src: &[u8]) -> Result<Vec<Decl>, ManifestError> {
    let mut lx = Lexer::new(src);
    let mut out = Vec::new();
    let mut prev = Tok::End;
    loop {
        let (tok, _) = lx.next()?;
        match tok {
            Tok::End => return Ok(out),
            // `t.fsx_grants` or `t:fsx_grants` is a field, not a declaration.
            Tok::Key(k) if !matches!(prev, Tok::Punct(b'.' | b':')) => {
                declaration(&mut lx, k, &mut out)?;
                prev = Tok::End;
            }
            other => prev = other,
        }
    }
}

/// The argument of one declaration: a string, a table of strings, or
/// either one in parentheses. A key followed by other punctuation, such as
/// `fsx_grants = { }` or `t[fsx_grant]`, is not a call, which is the only
/// thing FXServer records, and is ignored.
fn declaration(lx: &mut Lexer<'_>, k: usize, out: &mut Vec<Decl>) -> Lexed<()> {
    let (name, f) = KEYS[k];
    let bad = |lx: &Lexer<'_>, at: usize| {
        lx.err(
            at,
            format!("{name}: a declaration takes one string or a table of strings"),
        )
    };
    let save = (lx.pos, lx.line);
    let (mut tok, mut at) = lx.next()?;
    if matches!(tok, Tok::Punct(c) if c != b'(' && c != b'{') {
        (lx.pos, lx.line) = save;
        return Ok(());
    }
    let paren = tok == Tok::Punct(b'(');
    if paren {
        (tok, at) = lx.next()?;
    }
    match tok {
        Tok::Str(s) => push(lx, f, s, at, out)?,
        Tok::Punct(b'{') => loop {
            let (item, at) = lx.next()?;
            match item {
                Tok::Punct(b'}') => break,
                Tok::Str(s) => push(lx, f, s, at, out)?,
                _ => return bad(lx, at),
            }
            let (sep, at) = lx.next()?;
            match sep {
                Tok::Punct(b'}') => break,
                Tok::Punct(b',' | b';') => {}
                _ => return bad(lx, at),
            }
        },
        _ => return bad(lx, at),
    }
    if paren {
        let (close, at) = lx.next()?;
        if close != Tok::Punct(b')') {
            return bad(lx, at);
        }
    }
    // FXServer would call what a declaration returns with a second
    // argument: `fsx_grants 'a' 'b'` is not one declaration.
    let save = (lx.pos, lx.line);
    let (after, at) = lx.next()?;
    if matches!(after, Tok::Str(_) | Tok::Punct(b'{' | b'(')) {
        return bad(lx, at);
    }
    (lx.pos, lx.line) = save;
    Ok(())
}

fn push(lx: &Lexer<'_>, f: Field, s: Vec<u8>, line: usize, out: &mut Vec<Decl>) -> Lexed<()> {
    if out.len() >= MAX_VALUES {
        return lx.err(line, format!("more than {MAX_VALUES} fsx_* values"));
    }
    if s.len() > MAX_VALUE_BYTES {
        return lx.err(
            line,
            format!("a value is longer than {MAX_VALUE_BYTES} bytes"),
        );
    }
    let Ok(value) = String::from_utf8(s) else {
        return lx.err(line, "a value is not UTF-8");
    };
    out.push(Decl {
        field: f,
        value,
        line,
    });
    Ok(())
}
