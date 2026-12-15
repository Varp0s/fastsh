//! Source-level rewrites for common bash habits that `deno_task_shell` has no grammar for.
//! Each rewrite is gated by a cheap byte check so ordinary commands pay nothing.

use std::borrow::Cow;

use super::preprocess::{
    contains_heredoc_redirect, find_arith_close, find_param_close, parse_heredoc_redirect,
    scan_heredoc_body,
};

pub(super) const HEREDOC_SHAPE_MSG: &str = "shell parse error: this heredoc form is not supported (only `cmd <<EOF`, `<<'EOF'` and `<<-EOF` at the start of a pipeline, with at most one per command, and no `$(...)` or backticks in an unquoted body); use `printf '...' | cmd` instead";

/// `cmd <<EOF ... EOF` -> `printf '%s' 'body' | cmd`. Quoted delimiters keep the body literal
/// (single-quoted); unquoted ones become a double-quoted string so `$VAR` / `${VAR}` expand.
/// Unquoted bodies take the double-quote path rewrite (Windows backslashes become `/`): quote the
/// delimiter for literal text. Shortcut: the body travels as one command-line argument, so very large heredocs hit the
/// command length limit; use a file for those.
pub(super) fn rewrite_heredocs(cmd: &str) -> Result<Cow<'_, str>, String> {
    if !contains_heredoc_redirect(cmd) {
        return Ok(Cow::Borrowed(cmd));
    }
    let bytes = cmd.as_bytes();
    let n = bytes.len();
    let mut out: Vec<u8> = Vec::with_capacity(n + 64);
    let (mut seg_start, mut piped, mut seg_has_hd) = (0usize, false, false);
    let mut pending: Option<(usize, usize)> = None;
    let mut i = 0usize;
    while i < n {
        if let Some((nl, resume)) = pending {
            if i == nl {
                out.push(b'\n');
                i = resume;
                pending = None;
                (seg_start, piped, seg_has_hd) = (out.len(), false, false);
                continue;
            }
        }
        let b = bytes[i];
        let rest = &bytes[i..];
        if b == b'\'' {
            let end = memchr::memchr(b'\'', &bytes[i + 1..]).map_or(n, |p| i + 2 + p);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if b == b'"' || b == b'`' {
            let mut j = i + 1;
            while j < n && bytes[j] != b {
                j += if bytes[j] == b'\x5c' { 2 } else { 1 };
            }
            let end = (j + 1).min(n);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if b == b'\x5c' {
            let end = (i + 2).min(n);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if rest.starts_with(b"$((") {
            let end = find_arith_close(cmd, i).unwrap_or(i + 3);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if rest.starts_with(b"${") {
            let end = find_param_close(cmd, i, false).unwrap_or(i + 2);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if b == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(')) {
            let end = memchr::memchr(b'\n', rest).map_or(n, |p| i + p);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        } else if rest.starts_with(b"<<<") {
            out.extend_from_slice(b"<<<");
            i += 3;
        } else if rest.starts_with(b"<<") {
            let hd = parse_heredoc_redirect(bytes, i);
            if hd.delim.is_empty() || piped || seg_has_hd {
                return Err(HEREDOC_SHAPE_MSG.to_string());
            }
            let Some(nl) = memchr::memchr(b'\n', &bytes[hd.end..]).map(|p| hd.end + p) else {
                return Err("shell parse error: heredoc has no body (missing newline after the delimiter)".to_string());
            };
            let (body_end, resume) = scan_heredoc_body(bytes, nl + 1, &hd.delim, hd.strip_tabs);
            let mut body = bytes[nl + 1..body_end].to_vec();
            if hd.strip_tabs {
                body = body.split_inclusive(|&c| c == b'\n').flat_map(|l| l.iter().copied().skip_while(|&c| c == b'\t')).collect();
            }
            let payload = if hd.quoted {
                let mut p = vec![b'\''];
                for &c in &body {
                    if c == b'\'' {
                        p.extend_from_slice(b"'\x5c''");
                    } else {
                        p.push(c);
                    }
                }
                p.push(b'\'');
                p
            } else {
                if memchr::memmem::find(&body, b"$(").is_some() || memchr::memchr(b'`', &body).is_some() {
                    return Err(HEREDOC_SHAPE_MSG.to_string());
                }
                let mut p = vec![b'"'];
                let mut k = 0;
                while k < body.len() {
                    match body[k] {
                        b'"' => p.extend_from_slice(b"\x5c\""),
                        b'\x5c' => match body.get(k + 1) {
                            Some(b'\n') => k += 1,
                            Some(&nx) if matches!(nx, b'$' | b'\x5c') => {
                                p.extend_from_slice(&[b'\x5c', nx]);
                                k += 1;
                            }
                            _ => p.extend_from_slice(b"\x5c\x5c"),
                        },
                        c => p.push(c),
                    }
                    k += 1;
                }
                p.push(b'"');
                p
            };
            let mut prefix = b"printf '%s' ".to_vec();
            prefix.extend_from_slice(&payload);
            prefix.extend_from_slice(b" | ");
            out.splice(seg_start..seg_start, prefix);
            pending = Some((nl, resume));
            seg_has_hd = true;
            i = hd.end;
        } else {
            match b {
                b'\n' | b';' | b'(' => {
                    out.push(b);
                    i += 1;
                    (seg_start, piped, seg_has_hd) = (out.len(), false, false);
                }
                b'&' if i > 0 && matches!(bytes[i - 1], b'<' | b'>') => {
                    out.push(b);
                    i += 1;
                }
                b'&' | b'|' => {
                    let two = bytes.get(i + 1) == Some(&b);
                    let len = if two || (b == b'|' && bytes.get(i + 1) == Some(&b'&')) { 2 } else { 1 };
                    out.extend_from_slice(&bytes[i..i + len]);
                    i += len;
                    (seg_start, piped, seg_has_hd) = (out.len(), b == b'|' && !two, false);
                }
                _ => {
                    out.push(b);
                    i += 1;
                }
            }
        }
    }
    String::from_utf8(out).map(Cow::Owned).map_err(|e| e.to_string())
}

pub(super) const BRACE_GROUP_HINT: &str = "Hint: write the group as a subshell `( cmd1; cmd2 )` or fan out with `run_batch`.";

/// `{ a; b; }` -> `( a; b; )`. Shortcut: the group runs as a subshell, so `cd` and variable
/// assignments inside it do not persist afterwards; upgrade only if that ever matters.
pub(super) fn rewrite_brace_groups(cmd: &str) -> Result<Cow<'_, str>, String> {
    let bytes = cmd.as_bytes();
    if memchr::memchr(b'{', bytes).is_none()
        || !bytes
            .windows(2)
            .any(|w| w[0] == b'{' && matches!(w[1], b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Ok(Cow::Borrowed(cmd));
    }
    let n = bytes.len();
    let mut edits: Vec<(usize, u8)> = Vec::new();
    // `(` plain subshell, `S` command substitution, `{` brace group.
    let mut stack: Vec<u8> = Vec::new();
    let mut cmd_pos = true;
    let mut i = 0usize;
    while i < n {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' | b';' | b'|' => {
                cmd_pos = true;
                i += 1;
            }
            b'&' => {
                cmd_pos = !(i > 0 && matches!(bytes[i - 1], b'<' | b'>'));
                i += 1;
            }
            b'(' => {
                stack.push(b'(');
                cmd_pos = true;
                i += 1;
            }
            b')' => {
                if matches!(stack.last(), Some(b'(' | b'S')) {
                    stack.pop();
                }
                cmd_pos = false;
                i += 1;
            }
            b'<' | b'>' => {
                cmd_pos = false;
                i += 1;
            }
            b'#' => {
                while i < n && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') && bytes.get(i + 2) != Some(&b'(') => {
                stack.push(b'S');
                cmd_pos = true;
                i += 2;
            }
            _ => {
                let start = i;
                let mut j = i;
                while j < n {
                    match bytes[j] {
                        b' ' | b'\t' | b'\r' | b'\n' | b';' | b'|' | b'&' | b'(' | b')' | b'<' | b'>' => break,
                        b'\'' => {
                            j += 1;
                            while j < n && bytes[j] != b'\'' {
                                j += 1;
                            }
                            j += 1;
                        }
                        b'"' => {
                            j += 1;
                            while j < n && bytes[j] != b'"' {
                                j += if bytes[j] == b'\\' { 2 } else { 1 };
                            }
                            j += 1;
                        }
                        b'`' => {
                            j += 1;
                            while j < n && bytes[j] != b'`' {
                                j += if bytes[j] == b'\\' { 2 } else { 1 };
                            }
                            j += 1;
                        }
                        b'\\' => j += 2,
                        b'$' if bytes.get(j + 1) == Some(&b'(') && bytes.get(j + 2) != Some(&b'(') => break,
                        b'$' if bytes[j..].starts_with(b"$((") => {
                            j = find_arith_close(cmd, j).unwrap_or(j + 3);
                        }
                        b'$' if bytes.get(j + 1) == Some(&b'{') => {
                            j = find_param_close(cmd, j, false).unwrap_or(j + 2);
                        }
                        _ => j += 1,
                    }
                }
                let j = j.min(n).max(start + 1);
                let word = &bytes[start..j];
                let exact_end = j >= n || bytes[j] != b'$';
                if word == b"{" && cmd_pos && exact_end {
                    stack.push(b'{');
                    edits.push((start, b'('));
                    cmd_pos = true;
                } else if word == b"}" && cmd_pos && exact_end && stack.last() == Some(&b'{') {
                    stack.pop();
                    edits.push((start, b')'));
                    cmd_pos = false;
                } else {
                    cmd_pos = false;
                }
                i = j;
            }
        }
    }
    if stack.contains(&b'{') {
        return Err(format!(
            "shell parse error: unterminated `{{ ...; }}` group (a `;` or newline must come before `}}`)\n{BRACE_GROUP_HINT}"
        ));
    }
    if edits.is_empty() {
        return Ok(Cow::Borrowed(cmd));
    }
    let mut out = bytes.to_vec();
    for (pos, byte) in edits {
        out[pos] = byte;
    }
    // Only ASCII bytes were swapped for ASCII bytes, so the result is still valid UTF-8.
    Ok(Cow::Owned(String::from_utf8(out).map_err(|e| e.to_string())?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brace_groups_become_subshells_only_at_command_position() {
        let r = |s: &str| rewrite_brace_groups(s).unwrap().into_owned();
        assert_eq!(r("{ echo a; echo b; } | wc -l"), "( echo a; echo b; ) | wc -l");
        assert_eq!(r("a && { b; c\n}"), "a && ( b; c\n)");
        assert_eq!(r("{ { x; }; y; }"), "( ( x; ); y; )");
        // words, quotes, params and awk/jq programs are untouched
        for same in [
            "echo { a }",
            "echo \"{ a; }\"",
            "echo '{ x; }'",
            "awk '{ print }' f",
            "echo ${A:-{ }",
            "echo {a,b}",
            "jq '{ a: 1 }'",
        ] {
            assert_eq!(r(same), same, "{same}");
        }
        assert!(rewrite_brace_groups("{ echo a }").is_err());
        assert!(rewrite_brace_groups("{ echo a;").is_err());
    }
}
