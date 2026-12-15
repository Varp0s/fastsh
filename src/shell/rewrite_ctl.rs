//! Source-level rewrite of `for` / `while` / `until` / `if` into calls of the internal
//! control built-ins (see `control.rs`). Only reserved words at command position start a
//! construct; the pieces travel as single-quoted literal arguments and are re-entered into the
//! normal run pipeline when the built-in runs them. Anything not faithfully supported is a hard
//! error, never a guess.

use std::borrow::Cow;

use super::preprocess::{find_arith_close, find_param_close};

pub(super) const FOR_CMD: &str = "__fastsh_for";
pub(super) const WHILE_CMD: &str = "__fastsh_while";
pub(super) const UNTIL_CMD: &str = "__fastsh_until";
pub(super) const IF_CMD: &str = "__fastsh_if";
pub(super) const CASE_CMD: &str = "__fastsh_case";
/// Appended to every prepared body; captures the final shell state of a nested run.
pub(super) const END_CMD: &str = "__fastsh_ctl_end";

/// Deepest nesting of constructs and `$(...)` the rewrite and the executor accept.
pub(super) const MAX_CTL_DEPTH: usize = 8;

pub(super) const CTL_HINT: &str = "Hint: supported: `for NAME in WORDS`, `while`, `until`, `if/elif/else`, `case` (glob patterns), `[[ ]]` (plain `[ ]` tests), `break`, `continue`, `read`; not supported: `select`, shell functions, C-style `for ((...))`, `for NAME; do`, `[[ =~ ]]`/pattern `==`. Fan out independent work with `run_batch`.";

pub(super) fn is_control_name(name: &str) -> bool {
    matches!(name, FOR_CMD | WHILE_CMD | UNTIL_CMD | IF_CMD | CASE_CMD)
}

/// Single-quotes `s` so it round-trips exactly through the shell parser.
pub(super) fn shq(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

const KEYWORDS: &[&str] = &[
    "for", "while", "until", "if", "do", "done", "then", "fi", "elif", "else", "case", "esac", "select",
    "function", "[[",
];

/// Cheap byte-level check: is there a reserved word at a word boundary anywhere?
fn may_contain_keyword(b: &[u8]) -> bool {
    // `name()` function definitions are rejected by the scanner too
    if memchr::memmem::find(b, b"()").is_some() {
        return true;
    }
    let n = b.len();
    let mut i = 0;
    while i < n {
        let boundary = i == 0 || matches!(b[i - 1], b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b'{' | b'`' | b'!');
        if boundary && matches!(b[i], b'f' | b'w' | b'u' | b'i' | b'd' | b't' | b'e' | b'c' | b's' | b'[') {
            for k in KEYWORDS {
                let kb = k.as_bytes();
                if b[i..].starts_with(kb)
                    && b.get(i + kb.len()).is_none_or(|c| matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'(' | b')' | b'&' | b'|' | b'<' | b'>' | b'`'))
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

enum RwErr {
    /// Lexically unterminated text: leave the command to the regular parser.
    Lex,
    /// End of input inside a list that needed a terminator.
    Eof,
    Syntax(String),
}
type R<T> = Result<T, RwErr>;

fn syn<T>(msg: impl Into<String>) -> R<T> {
    Err(RwErr::Syntax(msg.into()))
}

#[derive(PartialEq, Clone, Copy)]
enum Trail {
    None,
    Content,
    Sep,
    BadOp,
}

struct ListEnd {
    /// Terminator keyword that stopped the list (`None` at end of input or `)`).
    kw: Option<&'static str>,
    /// Index of the terminator word (or `)`).
    at: usize,
    out: String,
    /// Raw span of the list's content (first token start .. last token end).
    span: (usize, usize),
}

struct Rw<'a> {
    s: &'a str,
    b: &'a [u8],
    depth: usize,
    changed: bool,
}

fn is_word_end(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n' | b';' | b'&' | b'|' | b'(' | b')' | b'<' | b'>')
}

fn is_ident(s: &str) -> bool {
    let mut it = s.bytes();
    matches!(it.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl<'a> Rw<'a> {
    fn char_len(&self, i: usize) -> usize {
        self.s[i..].chars().next().map_or(1, char::len_utf8)
    }

    fn enter(&mut self) -> R<()> {
        self.depth += 1;
        if self.depth > MAX_CTL_DEPTH {
            return syn(format!("control-flow nesting exceeds the maximum depth ({MAX_CTL_DEPTH})"));
        }
        Ok(())
    }

    /// Scans one shell word starting at `i`; returns its text (with nested `$(...)` rewritten)
    /// and the index after it.
    fn scan_word(&mut self, i: usize) -> R<(String, usize)> {
        let (s, b, n) = (self.s, self.b, self.b.len());
        let mut out = String::new();
        let mut j = i;
        while j < n {
            let c = b[j];
            if is_word_end(c) {
                break;
            }
            match c {
                b'\\' => {
                    let l = if j + 1 < n { 1 + self.char_len(j + 1) } else { 1 };
                    out.push_str(&s[j..j + l]);
                    j += l;
                }
                b'\'' => {
                    let Some(p) = memchr::memchr(b'\'', &b[j + 1..]) else { return Err(RwErr::Lex) };
                    out.push_str(&s[j..j + p + 2]);
                    j += p + 2;
                }
                b'`' => {
                    let mut k = j + 1;
                    while k < n && b[k] != b'`' {
                        k += if b[k] == b'\\' { 2 } else { 1 };
                    }
                    if k >= n {
                        return Err(RwErr::Lex);
                    }
                    out.push_str(&s[j..k + 1]);
                    j = k + 1;
                }
                b'"' => {
                    out.push('"');
                    let mut k = j + 1;
                    loop {
                        if k >= n {
                            return Err(RwErr::Lex);
                        }
                        match b[k] {
                            b'"' => {
                                out.push('"');
                                k += 1;
                                break;
                            }
                            b'\\' => {
                                let l = if k + 1 < n { 1 + self.char_len(k + 1) } else { 1 };
                                out.push_str(&s[k..k + l]);
                                k += l;
                            }
                            b'`' => {
                                let mut m = k + 1;
                                while m < n && b[m] != b'`' {
                                    m += if b[m] == b'\\' { 2 } else { 1 };
                                }
                                if m >= n {
                                    return Err(RwErr::Lex);
                                }
                                out.push_str(&s[k..m + 1]);
                                k = m + 1;
                            }
                            b'$' => k = self.scan_dollar(k, &mut out)?,
                            _ => {
                                let l = self.char_len(k);
                                out.push_str(&s[k..k + l]);
                                k += l;
                            }
                        }
                    }
                    j = k;
                }
                b'$' => j = self.scan_dollar(j, &mut out)?,
                _ => {
                    let l = self.char_len(j);
                    out.push_str(&s[j..j + l]);
                    j += l;
                }
            }
        }
        Ok((out, j))
    }

    /// Handles `$((`, `$(`, `${` at `j` (a `$`), appending to `out`; returns the next index.
    fn scan_dollar(&mut self, j: usize, out: &mut String) -> R<usize> {
        let (s, b) = (self.s, self.b);
        let rest = &b[j..];
        if rest.starts_with(b"$((") {
            let end = find_arith_close(s, j).ok_or(RwErr::Lex)?;
            out.push_str(&s[j..end]);
            Ok(end)
        } else if rest.starts_with(b"$(") {
            self.enter()?;
            let le = self.scan_list(j + 2, &[], true);
            self.depth -= 1;
            let le = match le {
                Err(RwErr::Eof) => return Err(RwErr::Lex),
                other => other?,
            };
            out.push_str("$(");
            out.push_str(&le.out);
            out.push(')');
            Ok(le.at + 1)
        } else if rest.starts_with(b"${") {
            let end = find_param_close(s, j, false).ok_or(RwErr::Lex)?;
            out.push_str(&s[j..end]);
            Ok(end)
        } else {
            out.push('$');
            Ok(j + 1)
        }
    }

    /// Length of a redirection operator at `i` (`<` or `>` first), including `>&2` style targets.
    fn redirect_len(&self, i: usize) -> usize {
        let b = self.b;
        let at = |k: usize| b.get(k).copied();
        let mut j = i;
        if b[j] == b'>' {
            j += 1;
            if matches!(at(j), Some(b'>' | b'&' | b'|')) {
                j += 1;
            }
        } else {
            j += 1;
            if at(j) == Some(b'<') {
                j += 1;
                if at(j) == Some(b'<') {
                    j += 1;
                }
            } else if matches!(at(j), Some(b'&' | b'>')) {
                j += 1;
            }
        }
        if b[j - 1] == b'&' {
            while matches!(at(j), Some(c) if c.is_ascii_digit()) {
                j += 1;
            }
            if at(j) == Some(b'-') {
                j += 1;
            }
        }
        j
    }

    /// Scans a command list from `start`. Stops at a command-position keyword in `terms`
    /// (not consumed), at an unmatched `)` when `paren`, or at end of input (only allowed when
    /// there is nothing to wait for).
    fn scan_list(&mut self, start: usize, terms: &[&'static str], paren: bool) -> R<ListEnd> {
        let (s, b, n) = (self.s, self.b, self.b.len());
        let mut out = String::new();
        let mut i = start;
        let mut cmd_pos = true;
        let mut restore_after_redirect: Option<bool> = None;
        let mut pdepth = 0usize;
        let mut trail = Trail::None;
        let mut first: Option<usize> = None;
        let mut last_end = start;
        let mut in_compound = false;
        macro_rules! content {
            ($from:expr, $to:expr) => {{
                if first.is_none() {
                    first = Some($from);
                }
                last_end = $to;
                trail = Trail::Content;
            }};
        }
        while i < n {
            let c = b[i];
            match c {
                b' ' | b'\t' | b'\r' => {
                    out.push(c as char);
                    i += 1;
                }
                b'\\' if matches!(b.get(i + 1), Some(b'\n')) => {
                    out.push_str("\\\n");
                    i += 2;
                }
                b'\\' if b.get(i + 1) == Some(&b'\r') && b.get(i + 2) == Some(&b'\n') => {
                    out.push_str("\\\r\n");
                    i += 3;
                }
                b'\n' => {
                    out.push('\n');
                    i += 1;
                    cmd_pos = true;
                    in_compound = false;
                    restore_after_redirect = None;
                    trail = Trail::Sep;
                }
                b';' if b.get(i + 1) == Some(&b';') && terms.contains(&";;") => {
                    return Ok(ListEnd { kw: Some(";;"), at: i, out, span: (first.unwrap_or(start), last_end) });
                }
                b';' => {
                    let l = if matches!(b.get(i + 1), Some(b';' | b'&')) { 2 } else { 1 };
                    out.push_str(&s[i..i + l]);
                    i += l;
                    cmd_pos = true;
                    in_compound = false;
                    restore_after_redirect = None;
                    trail = Trail::Sep;
                }
                b'&' if b.get(i + 1) == Some(&b'&') => {
                    out.push_str("&&");
                    i += 2;
                    cmd_pos = true;
                    in_compound = false;
                    trail = Trail::BadOp;
                }
                b'&' if b.get(i + 1) == Some(&b'>') => {
                    let l = if b.get(i + 2) == Some(&b'>') { 3 } else { 2 };
                    out.push_str(&s[i..i + l]);
                    content!(i, i + l);
                    restore_after_redirect = Some(cmd_pos);
                    i += l;
                }
                b'&' => {
                    if in_compound {
                        return syn("running a `for`/`while`/`until`/`if` in the background with `&` is not supported");
                    }
                    out.push('&');
                    first.get_or_insert(i);
                    last_end = i + 1;
                    i += 1;
                    cmd_pos = true;
                    trail = Trail::Sep;
                }
                b'|' => {
                    let l = if matches!(b.get(i + 1), Some(b'|' | b'&')) { 2 } else { 1 };
                    out.push_str(&s[i..i + l]);
                    i += l;
                    cmd_pos = true;
                    in_compound = false;
                    trail = Trail::BadOp;
                }
                b'(' => {
                    pdepth += 1;
                    out.push('(');
                    content!(i, i + 1);
                    i += 1;
                    cmd_pos = true;
                }
                b')' => {
                    if pdepth == 0 {
                        if paren {
                            return Ok(ListEnd { kw: None, at: i, out, span: (first.unwrap_or(start), last_end) });
                        }
                        out.push(')');
                        i += 1;
                    } else {
                        pdepth -= 1;
                        out.push(')');
                        content!(i, i + 1);
                        i += 1;
                    }
                    cmd_pos = false;
                }
                b'<' | b'>' => {
                    let l = self.redirect_len(i) - i;
                    out.push_str(&s[i..i + l]);
                    content!(i, i + l);
                    let tok = &s[i..i + l];
                    let self_contained = tok.contains('&') && matches!(tok.as_bytes()[l - 1], b'0'..=b'9' | b'-');
                    restore_after_redirect = if self_contained { None } else { Some(cmd_pos) };
                    i += l;
                }
                b'#' => {
                    let end = memchr::memchr(b'\n', &b[i..]).map_or(n, |p| i + p);
                    out.push_str(&s[i..end]);
                    i = end;
                }
                _ => {
                    let (w, end) = self.scan_word(i)?;
                    let raw = &s[i..end];
                    if let Some(prev) = restore_after_redirect.take() {
                        out.push_str(&w);
                        content!(i, end);
                        cmd_pos = prev;
                        i = end;
                        continue;
                    }
                    if cmd_pos {
                        if let Some(&t) = terms.iter().find(|t| **t == raw) {
                            match trail {
                                Trail::Sep => {}
                                Trail::None if t == "esac" => {}
                                Trail::None => return syn(format!("empty command list before `{t}`")),
                                _ => return syn(format!("syntax error near unexpected `{t}`")),
                            }
                            return Ok(ListEnd { kw: Some(t), at: i, out, span: (first.unwrap_or(start), last_end) });
                        }
                        match raw {
                            "for" | "while" | "until" | "if" => {
                                let (repl, next) = self.parse_compound(raw, i)?;
                                out.push_str(&repl);
                                self.changed = true;
                                content!(i, next);
                                in_compound = true;
                                cmd_pos = false;
                                i = next;
                                continue;
                            }
                            "then" | "do" | "done" | "fi" | "elif" | "else" | "esac" => {
                                return syn(format!("syntax error near unexpected `{raw}`"));
                            }
                            "case" | "[[" => {
                                let (repl, next) = if raw == "case" { self.parse_case(i)? } else { self.parse_dbracket(i)? };
                                out.push_str(&repl);
                                self.changed = true;
                                content!(i, next);
                                in_compound = raw == "case";
                                cmd_pos = false;
                                i = next;
                                continue;
                            }
                            "select" => return syn("`select` is not supported"),
                            "function" => return syn("shell functions are not supported"),
                            "{" | "!" => {
                                out.push_str(&w);
                                content!(i, end);
                                i = end;
                                continue;
                            }
                            _ => {}
                        }
                        let k = self.skip_blanks(end);
                        if b.get(k) == Some(&b'(') && b.get(self.skip_blanks(k + 1)) == Some(&b')') {
                            return syn("shell functions (`name() { ...; }`) are not supported");
                        }
                        out.push_str(&w);
                        content!(i, end);
                        cmd_pos = false;
                    } else {
                        out.push_str(&w);
                        content!(i, end);
                    }
                    i = end;
                }
            }
        }
        if terms.is_empty() && !paren {
            Ok(ListEnd { kw: None, at: n, out, span: (first.unwrap_or(start), last_end) })
        } else {
            Err(RwErr::Eof)
        }
    }

    /// Skips spaces, tabs, newlines, `;` and comments; returns the next token index.
    fn skip_seps(&self, mut i: usize) -> usize {
        let (b, n) = (self.b, self.b.len());
        while i < n {
            match b[i] {
                b' ' | b'\t' | b'\r' | b'\n' | b';' => i += 1,
                b'\\' if b.get(i + 1) == Some(&b'\n') => i += 2,
                b'#' => i = memchr::memchr(b'\n', &b[i..]).map_or(n, |p| i + p),
                _ => break,
            }
        }
        i
    }

    fn skip_blanks(&self, mut i: usize) -> usize {
        let (b, n) = (self.b, self.b.len());
        while i < n {
            match b[i] {
                b' ' | b'\t' | b'\r' => i += 1,
                b'\\' if b.get(i + 1) == Some(&b'\n') => i += 2,
                _ => break,
            }
        }
        i
    }

    fn expect_word(&mut self, i: usize, want: &str) -> R<usize> {
        let i = self.skip_seps(i);
        if i >= self.b.len() {
            return Err(RwErr::Eof);
        }
        let (_, end) = self.scan_word(i)?;
        if &self.s[i..end] != want {
            return syn(format!("expected `{want}`"));
        }
        Ok(end)
    }

    fn piece(&self, le: &ListEnd, what: &str) -> R<String> {
        if le.span.1 <= le.span.0 {
            return syn(format!("empty command list in `{what}`"));
        }
        Ok(self.s[le.span.0..le.span.1].to_string())
    }

    /// Text of a `case` word / `[[ ]]` operand that must not be split or globbed by the shell.
    fn operand_text(raw: &str, emitted: &str, what: &str) -> R<String> {
        let special = |c: &u8| matches!(c, b'$' | b'`' | b'*' | b'?' | b'[');
        if raw.bytes().any(|c| matches!(c, b'\'' | b'"' | b'\\')) {
            return if whole_quoted(raw) {
                Ok(emitted.to_string())
            } else {
                syn(format!("mixed quoting in a {what} operand is not supported; quote the whole word"))
            };
        }
        if raw.starts_with('~') {
            return if raw.bytes().any(|c| special(&c)) {
                syn(format!("`~` combined with expansions in a {what} operand is not supported"))
            } else {
                Ok(emitted.to_string())
            };
        }
        if raw.bytes().any(|c| special(&c)) {
            Ok(format!("\"{emitted}\""))
        } else {
            Ok(emitted.to_string())
        }
    }

    /// `case WORD in PATTERN) LIST ;; ... esac` -> `__fastsh_case "WORD" 'PATTERN' 'LIST' ...`.
    fn parse_case(&mut self, i: usize) -> R<(String, usize)> {
        self.enter()?;
        let r = self.parse_case_inner(i);
        self.depth -= 1;
        r
    }

    fn parse_case_inner(&mut self, i: usize) -> R<(String, usize)> {
        let (s, b, n) = (self.s, self.b, self.b.len());
        let mut j = self.skip_blanks(i + 4);
        if j >= n {
            return Err(RwErr::Eof);
        }
        if is_word_end(b[j]) {
            return syn("expected a word after `case`");
        }
        let (w, e) = self.scan_word(j)?;
        let word = Self::operand_text(&s[j..e], &w, "case")?;
        j = self.expect_word(e, "in")?;
        let mut out = format!("{CASE_CMD} {word}");
        loop {
            j = self.skip_seps(j);
            if j >= n {
                return Err(RwErr::Eof);
            }
            if s[j..].starts_with("esac") && b.get(j + 4).is_none_or(|&c| is_word_end(c)) {
                return Ok((out, j + 4));
            }
            if b[j] == b'(' {
                j = self.skip_blanks(j + 1);
            }
            let mut k = j;
            loop {
                match b.get(k) {
                    None => return Err(RwErr::Eof),
                    Some(b')') => break,
                    Some(b'\\') => k += if k + 1 < n { 1 + self.char_len(k + 1) } else { 1 },
                    Some(q @ (b'\'' | b'"')) => {
                        let mut m = k + 1;
                        while m < n && b[m] != *q {
                            m += if *q == b'"' && b[m] == b'\\' { 2 } else { 1 };
                        }
                        if m >= n {
                            return Err(RwErr::Lex);
                        }
                        k = m + 1;
                    }
                    Some(b'\n') => return syn("unterminated `case` pattern: missing `)`"),
                    Some(b'(') => return syn("`(` inside a `case` pattern (extended globs, `$(...)`) is not supported"),
                    Some(_) => k += self.char_len(k),
                }
            }
            let pat = s[j..k].trim();
            if pat.is_empty() {
                return syn("empty `case` pattern");
            }
            super::control::check_case_pattern(pat).map_err(RwErr::Syntax)?;
            let le = Self::eof_msg(self.scan_list(k + 1, &["esac", ";;"], false), "unterminated `case`: missing `esac`")?;
            let body = if le.span.1 > le.span.0 { s[le.span.0..le.span.1].to_string() } else { ":".to_string() };
            out.push(' ');
            out.push_str(&shq(pat));
            out.push(' ');
            out.push_str(&shq(&body));
            match le.kw {
                Some(";;") => j = le.at + 2,
                _ => return Ok((out, le.at + 4)),
            }
        }
    }

    /// `[[ ... ]]` -> the equivalent `[ ... ]` tests (operands quoted so nothing is split or
    /// globbed), only for the forms that map faithfully.
    fn parse_dbracket(&mut self, i: usize) -> R<(String, usize)> {
        let (s, b, n) = (self.s, self.b, self.b.len());
        let mut j = i + 2;
        let mut segs: Vec<Vec<(String, String)>> = vec![Vec::new()];
        let mut op: Option<&'static str> = None;
        loop {
            j = self.skip_blanks(j);
            if j < n && b[j] == b'\n' {
                j += 1;
                continue;
            }
            if j >= n {
                return Err(RwErr::Eof);
            }
            let this_op = match (b[j], b.get(j + 1)) {
                (b'&', Some(b'&')) => Some("&&"),
                (b'|', Some(b'|')) => Some("||"),
                _ => None,
            };
            if let Some(o) = this_op {
                if op.is_some_and(|p| p != o) {
                    return syn("mixing `&&` and `||` inside one `[[ ]]` is not supported; split it into separate `[[ ]]` tests");
                }
                op = Some(o);
                segs.push(Vec::new());
                j += 2;
                continue;
            }
            if matches!(b[j], b'(' | b')') {
                return syn("grouping with parentheses inside `[[ ]]` is not supported");
            }
            if matches!(b[j], b'<' | b'>' | b'&' | b'|' | b';') {
                return syn(format!("`{}` inside `[[ ]]` is not supported", b[j] as char));
            }
            let (w, e) = self.scan_word(j)?;
            if &s[j..e] == "]]" {
                j = e;
                break;
            }
            if let Some(last) = segs.last_mut() {
                last.push((s[j..e].to_string(), w));
            }
            j = e;
        }
        let mut parts = Vec::with_capacity(segs.len());
        for seg in &segs {
            parts.push(translate_test(seg)?);
        }
        let text = match (parts.len(), op) {
            (1, _) => parts.remove(0),
            (_, Some(o)) => format!("( {} )", parts.join(&format!(" {o} "))),
            _ => unreachable!("several segments need an operator"),
        };
        Ok((text, j))
    }

    fn eof_msg<T>(r: R<T>, msg: &str) -> R<T> {
        match r {
            Err(RwErr::Eof) => syn(msg.to_string()),
            other => other,
        }
    }

    /// Parses the construct starting at keyword `kw` (at `i`); returns its replacement and end.
    fn parse_compound(&mut self, kw: &str, i: usize) -> R<(String, usize)> {
        self.enter()?;
        let r = self.parse_compound_inner(kw, i);
        self.depth -= 1;
        r
    }

    fn parse_compound_inner(&mut self, kw: &str, i: usize) -> R<(String, usize)> {
        let mut j = i + kw.len();
        match kw {
            "for" => {
                j = self.skip_blanks(j);
                if self.s[j..].starts_with("((") {
                    return syn("C-style `for ((...))` loops are not supported; use `for i in $(seq 1 10)`");
                }
                if j >= self.b.len() {
                    return Err(RwErr::Eof);
                }
                let (_, ne) = self.scan_word(j)?;
                let name = &self.s[j..ne];
                if !is_ident(name) {
                    return syn(format!("`for {name}`: expected a variable name followed by `in`"));
                }
                let name = name.to_string();
                j = self.skip_blanks(ne);
                if j >= self.b.len() {
                    return Err(RwErr::Eof);
                }
                // `for NAME; do` / newline: positional parameters
                if matches!(self.b[j], b';' | b'\n') {
                    let k = self.skip_seps(j);
                    if self.s[k..].starts_with("in") && self.b.get(k + 2).is_none_or(|&c| is_word_end(c)) {
                        j = k;
                    } else {
                        return syn("`for NAME; do` (positional parameters) is not supported; write `for NAME in WORDS`");
                    }
                }
                let (_, ie) = self.scan_word(j)?;
                if &self.s[j..ie] != "in" {
                    return syn("`for NAME` must be followed by `in WORDS`");
                }
                j = ie;
                let mut words: Vec<String> = Vec::new();
                loop {
                    j = self.skip_blanks(j);
                    if j >= self.b.len() {
                        return Err(RwErr::Eof);
                    }
                    match self.b[j] {
                        b';' | b'\n' => break,
                        b'#' => {
                            j = memchr::memchr(b'\n', &self.b[j..]).map_or(self.b.len(), |p| j + p);
                        }
                        b'|' | b'&' | b'<' | b'>' | b'(' | b')' => {
                            return syn("unexpected operator in the `for` word list");
                        }
                        _ => {
                            let (w, e) = self.scan_word(j)?;
                            words.push(w);
                            j = e;
                        }
                    }
                }
                j = self.expect_word(j, "do")?;
                let le = Self::eof_msg(self.scan_list(j, &["done"], false), "unterminated `for` loop: missing `done`")?;
                let body = self.piece(&le, "for")?;
                let end = le.at + "done".len();
                let mut out = format!("{FOR_CMD} {} {name}", shq(&body));
                for w in words {
                    out.push(' ');
                    out.push_str(&w);
                }
                Ok((out, end))
            }
            "while" | "until" => {
                let le = Self::eof_msg(self.scan_list(j, &["do"], false), &format!("unterminated `{kw}` loop: missing `do`"))?;
                let cond = self.piece(&le, kw)?;
                let le2 = Self::eof_msg(self.scan_list(le.at + 2, &["done"], false), &format!("unterminated `{kw}` loop: missing `done`"))?;
                let body = self.piece(&le2, kw)?;
                let cmd = if kw == "while" { WHILE_CMD } else { UNTIL_CMD };
                Ok((format!("{cmd} {} {}", shq(&cond), shq(&body)), le2.at + "done".len()))
            }
            _ => {
                let mut out = String::from(IF_CMD);
                let mut pos = j;
                loop {
                    let le = Self::eof_msg(self.scan_list(pos, &["then"], false), "unterminated `if`: missing `then`")?;
                    out.push(' ');
                    out.push_str(&shq(&self.piece(&le, "if")?));
                    let le = Self::eof_msg(self.scan_list(le.at + 4, &["elif", "else", "fi"], false), "unterminated `if`: missing `fi`")?;
                    out.push(' ');
                    out.push_str(&shq(&self.piece(&le, "then")?));
                    match le.kw {
                        Some("elif") => pos = le.at + 4,
                        Some("else") => {
                            let le2 = Self::eof_msg(self.scan_list(le.at + 4, &["fi"], false), "unterminated `if`: missing `fi`")?;
                            out.push(' ');
                            out.push_str(&shq(&self.piece(&le2, "else")?));
                            return Ok((out, le2.at + 2));
                        }
                        _ => return Ok((out, le.at + 2)),
                    }
                }
            }
        }
    }
}

/// Is `raw` exactly one quoted string (`'...'` or `"..."`)?
fn whole_quoted(raw: &str) -> bool {
    let b = raw.as_bytes();
    let Some(&q) = b.first().filter(|c| matches!(c, b'\'' | b'"')) else { return false };
    let mut k = 1;
    while k < b.len() {
        match b[k] {
            c if c == q => return k == b.len() - 1,
            b'\\' if q == b'"' => k += 2,
            _ => k += 1,
        }
    }
    false
}

/// One `&&`/`||`-free segment of a `[[ ]]` as a `[ ... ]` test.
fn translate_test(seg: &[(String, String)]) -> R<String> {
    let (neg, rest) = match seg.first() {
        Some((r, _)) if r == "!" => (true, &seg[1..]),
        _ => (false, seg),
    };
    let operand = |k: usize| Rw::operand_text(&rest[k].0, &rest[k].1, "[[ ]]");
    let body = match rest.len() {
        0 => return syn("empty test inside `[[ ]]`"),
        1 => format!("-n {}", operand(0)?),
        2 => {
            let o = rest[0].0.as_str();
            if !matches!(o, "-n" | "-z" | "-f" | "-d" | "-e" | "-s" | "-r" | "-w" | "-x" | "-L" | "-h") {
                return syn(format!("operator `{o}` inside `[[ ]]` is not supported"));
            }
            format!("{o} {}", operand(1)?)
        }
        3 => {
            let o = rest[1].0.as_str();
            let mapped = match o {
                "==" | "=" => "=",
                "!=" => "!=",
                "-eq" | "-ne" | "-lt" | "-le" | "-gt" | "-ge" => o,
                "=~" => return syn("`[[ x =~ regex ]]` is not supported; use `echo \"$x\" | grep -E regex`"),
                _ => return syn(format!("operator `{o}` inside `[[ ]]` is not supported")),
            };
            let rhs = &rest[2].0;
            let quoted = rhs.bytes().any(|c| matches!(c, b'\'' | b'"' | b'\\'));
            if matches!(mapped, "=" | "!=") && !quoted && rhs.bytes().any(|c| matches!(c, b'$' | b'`' | b'*' | b'?' | b'[')) {
                return syn("`[[ a == b* ]]` compares against a glob pattern; quote the right-hand side (`\"$b\"`) for a literal comparison, or use `case`");
            }
            format!("{} {mapped} {}", operand(0)?, operand(2)?)
        }
        _ => return syn("unsupported expression inside `[[ ]]`"),
    };
    Ok(format!("[ {}{body} ]", if neg { "! " } else { "" }))
}

/// `for`/`while`/`until`/`if`/`case`/`[[` at command position -> internal built-in calls. Commands without
/// those words are returned untouched after one cheap byte scan.
pub(super) fn rewrite_control_flow(cmd: &str) -> Result<Cow<'_, str>, String> {
    if !may_contain_keyword(cmd.as_bytes()) {
        return Ok(Cow::Borrowed(cmd));
    }
    let mut rw = Rw { s: cmd, b: cmd.as_bytes(), depth: 0, changed: false };
    match rw.scan_list(0, &[], false) {
        Ok(le) if rw.changed => Ok(Cow::Owned(le.out)),
        Ok(_) | Err(RwErr::Lex) => Ok(Cow::Borrowed(cmd)),
        Err(RwErr::Eof) => Err(format!("shell parse error: unterminated command list\n{CTL_HINT}")),
        Err(RwErr::Syntax(m)) => Err(format!("shell parse error: {m}\n{CTL_HINT}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rw(s: &str) -> String {
        rewrite_control_flow(s).unwrap().into_owned()
    }

    #[test]
    fn constructs_become_internal_calls_with_quoted_pieces() {
        assert_eq!(rw("for i in a b c; do echo $i; done"), "__fastsh_for 'echo $i' i a b c");
        assert_eq!(rw("while true; do echo x; done"), "__fastsh_while 'true' 'echo x'");
        assert_eq!(rw("until false\ndo\n echo x\ndone"), "__fastsh_until 'false' 'echo x'");
        assert_eq!(
            rw("if a; then b; elif c; then d; else e; fi"),
            "__fastsh_if 'a' 'b' 'c' 'd' 'e'"
        );
        assert_eq!(rw("for i in 1 2; do echo \"it's\"; done | sort"), "__fastsh_for 'echo \"it'\\''s\"' i 1 2 | sort");
        assert_eq!(rw("while read l; do echo $l; done < f"), "__fastsh_while 'read l' 'echo $l' < f");
        assert_eq!(rw("x=$(for i in 1; do echo $i; done)"), "x=$(__fastsh_for 'echo $i' i 1)");
        assert_eq!(rw("case $x in a|b*) echo hi;; *) echo no;; esac"), "__fastsh_case \"$x\" 'a|b*' 'echo hi' '*' 'echo no'");
        assert_eq!(rw("case x in a) ;; esac"), "__fastsh_case x 'a' ':'");
        assert_eq!(rw("[[ -f $f && -d \"d\" ]] && echo ok"), "( [ -f \"$f\" ] && [ -d \"d\" ] ) && echo ok");
        // pieces stay raw; `[[ ]]` inside them is translated when the piece is prepared
        assert_eq!(rw("if [[ ! -z $x ]]; then :; fi"), "__fastsh_if '[[ ! -z $x ]]' ':'");
        assert_eq!(
            rw("for i in 1; do for j in 2; do echo $i$j; done; done"),
            "__fastsh_for 'for j in 2; do echo $i$j; done' i 1"
        );
    }

    #[test]
    fn reserved_words_elsewhere_are_left_alone() {
        for same in [
            "echo if for while done fi",
            "cat done",
            "git checkout -b for-loop",
            "echo 'for i in a; do x; done'",
            "echo \"if x; then y; fi\"",
            "awk 'BEGIN { if (x) print 1 }' f",
            "jq 'if . then 1 else 2 end' f",
            "done=1; echo $done",
            "grep -rn 'while' src",
            "ls | grep if",
            "echo a#b; echo $#",
        ] {
            assert_eq!(rw(same), same, "{same}");
        }
    }

    #[test]
    fn unsupported_and_malformed_forms_are_hard_errors() {
        let err = |s: &str| rewrite_control_flow(s).unwrap_err();
        assert!(err("for ((i=0;i<3;i++)); do echo $i; done").contains("C-style"));
        assert!(err("for x; do echo $x; done").contains("positional"));
        assert!(err("case x in [[:alpha:]]) echo;; esac").contains("character class"));
        assert!(err("case x in a) echo").contains("esac"));
        assert!(err("case $x in a$y) echo;; esac").contains("expansion"));
        assert!(err("select x in a; do echo; done").contains("select"));
        assert!(err("function f { echo; }").contains("functions"));
        assert!(err("[[ a =~ b ]]").contains("regex"));
        assert!(err("[[ $a == b* ]]").contains("glob pattern"));
        assert!(err("[[ -f a && -d b || -e c ]]").contains("mixing"));
        assert!(err("[[ ( -f a ) ]]").contains("parentheses"));
        assert!(err("[[ a < b ]]").contains("not supported"));
        assert!(err("[[ -f x").contains("unterminated") || err("[[ -f x").contains("command list"));
        assert!(err("for i in a b; do echo $i").contains("done"));
        assert!(err("if true; then echo").contains("fi"));
        assert!(err("done").contains("unexpected"));
        assert!(err("while true; do done").contains("empty"));
        assert!(err("for i in a; do echo $i; done &").contains("background"));
        let deep = "if true; then ".repeat(MAX_CTL_DEPTH + 1) + "echo" + &"; fi".repeat(MAX_CTL_DEPTH + 1);
        assert!(err(&deep).contains("nesting"));
    }
}
