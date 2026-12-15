//! Source-level rewrites for common bash habits that `deno_task_shell` has no grammar for.
//! Each rewrite is gated by a cheap byte check so ordinary commands pay nothing.

use std::borrow::Cow;

use super::preprocess::{find_arith_close, find_param_close};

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
