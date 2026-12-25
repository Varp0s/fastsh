//! `tac`, `base64` and `tree`: built in, so that they need no Git for Windows and stay inside
//! the `--root` fence. They live in one file to keep merges from upstream simple.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;

use deno_task_shell::{
    ExecuteResult, ShellCommand, ShellCommandContext, ShellPipeReader, ShellPipeWriter,
};
use futures::future::LocalBoxFuture;
use futures::FutureExt;

use crate::args::{FlagSpec, ParseOptions, PosixArgParser};
use crate::workspace_cache;

use super::fence::{canonicalize_clean, is_null_device, ExecCtx, PathAccess};
use super::fs_ops::arg_strings;
use super::search::run_fd_raw_sync;
use super::text_ops::{read_stdin, read_text_inputs_with_eol};

pub(super) type SmallFn = fn(
    &[String],
    &Path,
    &ExecCtx,
    ShellPipeReader,
    &mut ShellPipeWriter,
    &mut ShellPipeWriter,
) -> i32;

pub(super) struct SmallCommand {
    pub ctx: ExecCtx,
    pub run: SmallFn,
}

impl ShellCommand for SmallCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let (ctx, run) = (self.ctx.clone(), self.run);
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let stdin = context.stdin;
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                run(&args, &cwd, &ctx, stdin, &mut stdout, &mut stderr)
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

fn finish(
    result: Result<Vec<u8>, (i32, String)>,
    stdout: &mut ShellPipeWriter,
    stderr: &mut ShellPipeWriter,
) -> i32 {
    match result {
        Ok(out) => {
            let _ = stdout.write_all(&out);
            0
        }
        Err((code, msg)) => {
            let _ = stderr.write_line(&msg);
            code
        }
    }
}

pub(super) const TAC_FLAGS: &[FlagSpec] = &[];

pub(super) fn run_tac_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: ShellPipeReader,
    stdout: &mut ShellPipeWriter,
    stderr: &mut ShellPipeWriter,
) -> i32 {
    let mut files = match PosixArgParser::parse("tac", TAC_FLAGS, args, ParseOptions::default()) {
        Ok(parsed) => parsed.into_positionals(),
        Err(e) => return finish(Err((1, e)), stdout, stderr),
    };
    if files.is_empty() {
        files.push("-".to_string());
    }
    let mut status = 0;
    // Each file is reversed on its own; the files keep their order. A last line without a newline
    // gets one, so two lines never run together (GNU joins them).
    for file in files.chunks(1) {
        match read_text_inputs_with_eol(file, cwd, ctx, &stdin, "tac", stderr) {
            Ok(lines) => {
                let mut out = String::new();
                for (line, eol) in lines.iter().rev() {
                    out.push_str(line);
                    out.push_str(eol);
                }
                let _ = stdout.write_all(out.as_bytes());
            }
            Err(_) => status = 1,
        }
    }
    status
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8], wrap: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 3 * 4 + 8);
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        out.push(B64[(n >> 18) as usize & 63]);
        out.push(B64[(n >> 12) as usize & 63]);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] } else { b'=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] } else { b'=' });
    }
    if wrap == 0 {
        return out;
    }
    let mut wrapped = Vec::with_capacity(out.len() + out.len() / wrap + 1);
    for line in out.chunks(wrap) {
        wrapped.extend_from_slice(line);
        wrapped.push(b'\n');
    }
    wrapped
}

fn b64_decode(text: &[u8], ignore_garbage: bool) -> Result<Vec<u8>, String> {
    let mut vals = Vec::with_capacity(text.len());
    let mut pad = 0usize;
    for &c in text {
        match c {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' if pad == 0 => {
                vals.push(B64.iter().position(|&x| x == c).unwrap_or(0) as u32);
            }
            b'=' => pad += 1,
            b'\n' | b'\r' | b' ' | b'\t' => {}
            _ if ignore_garbage => {}
            _ => return Err("base64: invalid input".to_string()),
        }
    }
    if pad > 2 || !(vals.len() + pad).is_multiple_of(4) || (pad > 0 && vals.len() % 4 + pad != 4) {
        return Err("base64: invalid input".to_string());
    }
    let mut out = Vec::with_capacity(vals.len() / 4 * 3 + 3);
    for q in vals.chunks(4) {
        let n = q.iter().enumerate().fold(0u32, |acc, (i, &v)| acc | (v << (18 - 6 * i as u32)));
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..q.len() * 6 / 8]);
    }
    Ok(out)
}

pub(super) const BASE64_FLAGS: &[FlagSpec] = &[
    FlagSpec::flag("decode", Some('d'), Some("decode")),
    FlagSpec::flag("decode", Some('D'), None),
    FlagSpec::flag("ignore_garbage", Some('i'), Some("ignore-garbage")),
    FlagSpec::usize_range("wrap", Some('w'), Some("wrap"), 0, usize::MAX),
];

fn base64(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: &ShellPipeReader,
) -> Result<Vec<u8>, (i32, String)> {
    let parsed = PosixArgParser::parse("base64", BASE64_FLAGS, args, ParseOptions::default())
        .map_err(|e| (1, e))?;
    let (decode, ignore_garbage) = (parsed.has("decode"), parsed.has("ignore_garbage"));
    let wrap = parsed.last_usize("wrap").unwrap_or(76);
    let files = parsed.into_positionals();
    if let Some(extra) = files.get(1) {
        return Err((1, format!("base64: extra operand '{extra}'")));
    }
    let data = match files.first().map(String::as_str) {
        None | Some("-") => {
            read_stdin(stdin, ctx, 0).map_err(|e| (1, format!("base64: stdin: {e}")))?
        }
        Some(f) if is_null_device(f) => Vec::new(),
        Some(f) => {
            let full = ctx.resolve_path(cwd, f, PathAccess::Read).map_err(|m| (1, m))?;
            workspace_cache::global()
                .read_file_verified(&full)
                .map_err(|e| (1, format!("base64: {f}: {e}")))?
                .to_vec()
        }
    };
    if decode {
        b64_decode(&data, ignore_garbage).map_err(|m| (1, m))
    } else {
        Ok(b64_encode(&data, wrap))
    }
}

pub(super) fn run_base64_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: ShellPipeReader,
    stdout: &mut ShellPipeWriter,
    stderr: &mut ShellPipeWriter,
) -> i32 {
    finish(base64(args, cwd, ctx, &stdin), stdout, stderr)
}

const TREE_FLAGS: &[FlagSpec] = &[
    FlagSpec::usize_range("level", Some('L'), Some("level"), 1, usize::MAX),
    FlagSpec::flag("all", Some('a'), Some("all")),
    FlagSpec::flag("dirs_only", Some('d'), Some("dirs-only")),
];

#[derive(Default)]
struct TreeNode {
    is_dir: bool,
    kids: BTreeMap<(String, String), TreeNode>,
}

fn render_tree(node: &TreeNode, prefix: &str, out: &mut String, counts: &mut (usize, usize)) {
    let last = node.kids.len().saturating_sub(1);
    for (idx, ((_, name), kid)) in node.kids.iter().enumerate() {
        let (branch, pad) = if idx == last { ("└── ", "    ") } else { ("├── ", "│   ") };
        let _ = writeln!(out, "{prefix}{branch}{name}");
        if kid.is_dir {
            counts.0 += 1;
        } else {
            counts.1 += 1;
        }
        render_tree(kid, &format!("{prefix}{pad}"), out, counts);
    }
}

/// `tree [-L N] [-a] [-d] [DIR...]`. The listing comes from `fd` (same walk, ignore rules and
/// `--root` fence), so there is no tree-specific traversal to audit.
fn tree(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stderr: &mut ShellPipeWriter,
) -> Result<(i32, String), String> {
    // Windows' own `tree /F /A` means: with files, in ASCII. Files are always listed here.
    let args: Vec<String> = args
        .iter()
        .filter(|a| !a.eq_ignore_ascii_case("/f") && !a.eq_ignore_ascii_case("/a"))
        .cloned()
        .collect();
    let parsed = PosixArgParser::parse("tree", TREE_FLAGS, &args, ParseOptions::default())?;
    let level = parsed.last_usize("level");
    let (all, dirs_only) = (parsed.has("all"), parsed.has("dirs_only"));
    let mut targets = parsed.into_positionals();
    if targets.is_empty() {
        targets.push(".".to_string());
    }
    let mut out = String::new();
    let mut total = (0usize, 0usize);
    let mut status = 0;
    for t in &targets {
        let root = ctx.resolve_path(cwd, t, PathAccess::Read)?;
        if !root.is_dir() {
            let _ = writeln!(out, "{t} [error opening dir]");
            status = 2;
            continue;
        }
        let canon = canonicalize_clean(&root).unwrap_or(root);
        let mut fd_args: Vec<String> = vec!["--absolute-path".into()];
        if all {
            fd_args.push("-H".into());
        }
        if let Some(l) = level {
            fd_args.extend(["-d".into(), l.to_string()]);
        }
        if dirs_only {
            fd_args.extend(["-t".into(), "d".into()]);
        }
        fd_args.extend([".".into(), canon.to_string_lossy().into_owned()]);
        let found = run_fd_raw_sync(&fd_args, cwd, &HashMap::new(), ctx)?;
        if !found.stderr.is_empty() {
            let _ = stderr.write_all(&found.stderr);
            status = 2;
        }
        let prefix = canon.to_string_lossy().replace('\\', "/");
        let prefix = prefix.trim_end_matches('/');
        let mut top = TreeNode::default();
        for line in String::from_utf8_lossy(&found.stdout).lines() {
            if !line.get(..prefix.len()).is_some_and(|h| h.eq_ignore_ascii_case(prefix)) {
                continue;
            }
            let rel = line[prefix.len()..].trim_matches('/');
            if rel.is_empty() {
                continue;
            }
            let parts: Vec<&str> = rel.split('/').collect();
            let mut node = &mut top;
            for (i, part) in parts.iter().enumerate() {
                node = node.kids.entry((part.to_lowercase(), (*part).to_string())).or_default();
                if i + 1 < parts.len() {
                    node.is_dir = true;
                } else if !node.is_dir {
                    node.is_dir = fs::symlink_metadata(line).is_ok_and(|m| m.is_dir());
                }
            }
        }
        let _ = writeln!(out, "{t}");
        render_tree(&top, "", &mut out, &mut total);
    }
    let plural = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let _ = write!(out, "\n{}", plural(total.0, "directory", "directories"));
    if !dirs_only {
        let _ = write!(out, ", {}", plural(total.1, "file", "files"));
    }
    out.push('\n');
    Ok((status, out))
}

pub(super) fn run_tree_sync(
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    _stdin: ShellPipeReader,
    stdout: &mut ShellPipeWriter,
    stderr: &mut ShellPipeWriter,
) -> i32 {
    match tree(args, cwd, ctx, stderr) {
        Ok((code, out)) => {
            let _ = stdout.write_all(out.as_bytes());
            code
        }
        Err(e) if e.starts_with("[blocked by --root") => finish(Err((1, e)), stdout, stderr),
        Err(e) => {
            let e = e.strip_prefix("tree: ").unwrap_or(&e);
            finish(Err((2, format!("tree: {e}"))), stdout, stderr)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::{run_command, run_command_with_root};

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fastsh_small_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Runs `cmd` in `dir`, checks that no program was started for it, and returns its output.
    async fn builtin(dir: &Path, cmd: &str) -> String {
        let r = run_command(cmd, Some(&dir.to_string_lossy()), Some(20_000)).await.unwrap();
        assert_eq!((r.exit_code, r.used_external), (0, false), "{cmd}: {}", r.stderr);
        r.stdout
    }

    #[tokio::test]
    async fn tac_and_base64_work_on_files_and_pipes_and_respect_the_root_fence() {
        let d = tmp("text");
        let jail = d.join("jail");
        fs::create_dir_all(&jail).unwrap();
        fs::write(d.join("secret.txt"), "top\n").unwrap();
        fs::write(jail.join("in.txt"), "a\nb\nc\n").unwrap();
        fs::write(jail.join("crlf.txt"), "x\r\ny").unwrap();
        fs::write(jail.join("bin"), [0u8, 255, 10, 13]).unwrap();
        for (cmd, want) in [
            ("tac in.txt", "c\nb\na\n"),
            ("tac in.txt crlf.txt", "c\nb\na\ny\r\nx\r\n"),
            ("seq 3 | tac | head -1", "3\n"),
            ("printf hello | base64", "aGVsbG8=\n"),
            ("printf hello | base64 | base64 -d", "hello"),
            ("base64 -w0 in.txt", "YQpiCmMK"),
            ("base64 bin", "AP8KDQ==\n"),
            ("for f in in.txt; do tac $f | base64 -w0; done", "YwpiCmEK"),
        ] {
            assert_eq!(builtin(&jail, cmd).await, want, "{cmd}");
        }
        for cmd in ["tac ../secret.txt", "base64 ../secret.txt", "tree .."] {
            let cwd = jail.to_string_lossy();
            let r = run_command_with_root(cmd, Some(&cwd), Some(5_000), Some(&jail)).await.unwrap();
            assert_ne!(r.exit_code, 0, "{cmd}");
            assert!(r.stderr.contains("blocked by --root"), "{cmd}: {}", r.stderr);
            assert!(!r.stdout.contains("top") && !r.stdout.contains("secret"), "{cmd}: {}", r.stdout);
        }
        let _ = fs::remove_dir_all(d);
    }

    #[tokio::test]
    async fn tree_lists_nested_entries_with_depth_hidden_and_windows_switches() {
        let d = tmp("tree");
        fs::create_dir_all(d.join("proj/src/deep")).unwrap();
        fs::create_dir_all(d.join("proj/.hid")).unwrap();
        for f in ["a.txt", "src/m.rs", "src/deep/z.rs", ".dot"] {
            fs::write(d.join("proj").join(f), "x").unwrap();
        }
        let want = "proj\n├── a.txt\n└── src\n    ├── deep\n    │   └── z.rs\n    └── m.rs\n\n2 directories, 3 files\n";
        assert_eq!(builtin(&d, "tree proj").await, want);
        assert_eq!(builtin(&d, "tree /F /A proj").await, want);
        assert_eq!(builtin(&d, "tree -L 1 proj").await, "proj\n├── a.txt\n└── src\n\n1 directory, 1 file\n");
        assert_eq!(builtin(&d, "tree -d proj").await, "proj\n└── src\n    └── deep\n\n2 directories\n");
        let all = builtin(&d, "tree -a -L 1 proj").await;
        assert!(all.contains(".dot") && all.contains(".hid"), "{all}");
        let _ = fs::remove_dir_all(d);
    }

    /// `-P` runs here unless the pattern needs PCRE; only then the real program is asked.
    #[tokio::test]
    async fn perl_regexp_runs_built_in_unless_the_pattern_needs_pcre() {
        let d = tmp("perl");
        fs::write(d.join("f.txt"), "abc 123\nfoo7\nxyz\n").unwrap();
        assert_eq!(builtin(&d, r"grep -P '\d+' f.txt").await, "abc 123\nfoo7\n");
        assert_eq!(builtin(&d, r"grep -oP 'o+\d' f.txt").await, "oo7\n");
        assert_eq!(builtin(&d, r"rg -N -P '\bfoo\d' f.txt").await, "foo7\n");
        let gap = |name: &str, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            crate::shell::exec::check_unsupported_flag_for_fallback(name, &args).is_some()
        };
        assert!(gap("grep", &["-oP", r"\w+(?= )", "f.txt"]));
        assert!(gap("rg", &["-P", "-e", r"(a)\1", "f.txt"]));
        assert!(!gap("grep", &["-P", r"\d+", "f.txt"]));
        assert!(!gap("grep", &["-F", "-P", "(?=", "f.txt"]));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn base64_round_trips_and_matches_known_vectors() {
        for (plain, enc) in
            [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")]
        {
            let e = b64_encode(plain.as_bytes(), 0);
            assert_eq!(String::from_utf8(e.clone()).unwrap(), enc);
            assert_eq!(b64_decode(&e, false).unwrap(), plain.as_bytes());
        }
        let wrapped = b64_encode(&[7u8; 100], 76);
        assert_eq!(wrapped.split(|&b| b == b'\n').next().unwrap().len(), 76);
        assert_eq!(b64_decode(&wrapped, false).unwrap(), vec![7u8; 100]);
        assert!(b64_decode(b"Zm9v!", false).is_err());
        assert_eq!(b64_decode(b"Zm9v!", true).unwrap(), b"foo");
        assert!(b64_decode(b"Zm9", false).is_err());
    }
}
