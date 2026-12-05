//! Reading an author directory's `CHECKSUMS` file: the SHA-256 it names for one file.
//!
//! The file is a Perl hash literal, `$cksum = { '<file>' => { 'sha256' => '<hex>', ... }, ... };`,
//! inside an `OpenPGP` clear-signed message (PAUSE writes it with `CPAN::Checksums`): single-quoted
//! keys and values (a `\` escapes `\` and `'`), bare numbers, `=>` and `,`. This reads that
//! subset and nothing else: any other shape names no digest, and the file is served unverified,
//! as if it had no `CHECKSUMS`. The signature is not checked (a client that wants it checks it
//! itself); the cache checks a file against the digest the directory's own index names, fetched
//! from the same upstream.

use std::borrow::Cow;

use cachedaddy_api::{Algorithm, Checksum};

/// One token of the literal.
#[derive(Debug, PartialEq, Eq)]
enum Token<'a> {
    Text(Cow<'a, str>),
    /// A bare number (`'size' => 1234`).
    Number,
    Arrow,
    Comma,
    Open,
    Close,
}

struct Tokens<'a> {
    rest: &'a str,
}

impl<'a> Tokens<'a> {
    /// The next token; `None` at the end of the literal (its closing `;`, or anything that is not
    /// a token).
    fn next(&mut self) -> Option<Token<'a>> {
        self.rest = self.rest.trim_start();
        let mut chars = self.rest.chars();
        let token = match chars.next()? {
            '{' => (Token::Open, 1),
            '}' => (Token::Close, 1),
            ',' => (Token::Comma, 1),
            '=' if chars.next() == Some('>') => (Token::Arrow, 2),
            '\'' => return self.quoted(),
            c if c.is_ascii_digit() => {
                let end = self
                    .rest
                    .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                    .unwrap_or(self.rest.len());
                (Token::Number, end)
            }
            _ => return None,
        };
        self.rest = &self.rest[token.1..];
        Some(token.0)
    }

    /// A single-quoted string, the opening quote first in `rest`.
    fn quoted(&mut self) -> Option<Token<'a>> {
        let body = &self.rest[1..];
        let mut owned: Option<String> = None;
        let mut start = 0;
        let mut chars = body.char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                '\'' => {
                    let text = match owned {
                        Some(mut text) => {
                            text.push_str(&body[start..at]);
                            Cow::Owned(text)
                        }
                        None => Cow::Borrowed(&body[..at]),
                    };
                    self.rest = &body[at + 1..];
                    return Some(Token::Text(text));
                }
                '\\' => {
                    let (next_at, next) = chars.next()?;
                    let text = owned.get_or_insert_with(String::new);
                    text.push_str(&body[start..at]);
                    if !matches!(next, '\\' | '\'') {
                        // Perl keeps a backslash before anything else in single quotes.
                        text.push('\\');
                    }
                    text.push(next);
                    start = next_at + next.len_utf8();
                }
                _ => {}
            }
        }
        None
    }

    fn expect(&mut self, token: &Token<'_>) -> Option<()> {
        (self.next()? == *token).then_some(())
    }
}

/// The SHA-256 `checksums` (a `CHECKSUMS` file's bytes) names for `file`; `None` when it names
/// none, or cannot be read.
pub(crate) fn sha256(checksums: &[u8], file: &str) -> Option<Checksum> {
    let text = std::str::from_utf8(checksums).ok()?;
    let start = text.find("$cksum")?;
    let rest = text[start + "$cksum".len()..]
        .trim_start()
        .strip_prefix('=')?;
    let mut tokens = Tokens { rest };
    tokens.expect(&Token::Open)?;
    loop {
        // An empty hash, or a file whose entry is missing: the same, no digest.
        let Token::Text(name) = tokens.next()? else {
            return None;
        };
        tokens.expect(&Token::Arrow)?;
        tokens.expect(&Token::Open)?;
        let mut found = None;
        loop {
            let key = match tokens.next()? {
                Token::Close => break,
                Token::Text(key) => key,
                _ => return None,
            };
            tokens.expect(&Token::Arrow)?;
            let value = match tokens.next()? {
                Token::Text(value) => Some(value),
                Token::Number => None,
                _ => return None,
            };
            if key == "sha256" {
                found = value;
            }
            match tokens.next()? {
                Token::Comma => {}
                Token::Close => break,
                _ => return None,
            }
        }
        if name == file {
            return Checksum::from_hex(found.as_deref()?)
                .filter(|checksum| checksum.algorithm == Algorithm::Sha256);
        }
        // The end of the hash without the file, or anything else: no digest.
        tokens.expect(&Token::Comma)?;
    }
}
