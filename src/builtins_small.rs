//! Small coreutils the agent types out of habit: `seq`, `tac`, `base64`.
//! File operands go through `ExecCtx::resolve_path(.., PathAccess::Read)` like every other
//! reader, so `--root` applies.

use std::path::Path;
use std::sync::atomic::Ordering;

use deno_task_shell::{ExecuteResult, ShellCommand, ShellCommandContext, ShellPipeReader, ShellPipeWriter};
use futures::future::LocalBoxFuture;
use futures::FutureExt;

use crate::shell::{arg_strings, read_text_inputs, ExecCtx, PathAccess};
use crate::workspace_cache;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SmallKind {
    Seq,
    Tac,
    Base64,
}

pub struct SmallCommand {
    pub(crate) ctx: ExecCtx,
    pub(crate) kind: SmallKind,
}

impl ShellCommand for SmallCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let (ctx, kind) = (self.ctx.clone(), self.kind);
        async move {
            let args = arg_strings(&context.args);
            let cwd = context.state.cwd().clone();
            let stdin = context.stdin;
            let mut stdout = context.stdout;
            let mut stderr = context.stderr;
            let code = tokio::task::spawn_blocking(move || {
                run_small_sync(kind, &args, &cwd, &ctx, stdin, &mut stdout, &mut stderr)
            })
            .await
            .unwrap_or(1);
            ExecuteResult::from_exit_code(code)
        }
        .boxed_local()
    }
}

pub(crate) fn run_small_sync(
    kind: SmallKind,
    args: &[String],
    cwd: &Path,
    ctx: &ExecCtx,
    stdin: ShellPipeReader,
    stdout: &mut ShellPipeWriter,
    stderr: &mut ShellPipeWriter,
) -> i32 {
    let result = match kind {
        SmallKind::Seq => run_seq(args),
        SmallKind::Tac => run_tac(args, cwd, ctx, &stdin, stderr),
        SmallKind::Base64 => run_base64(args, cwd, ctx, &stdin),
    };
    match result {
        Ok(out) => {
            if !out.is_empty() {
                let _ = stdout.write_all(&out);
            }
            0
        }
        Err((code, msg)) => {
            if !msg.is_empty() {
                let _ = stderr.write_line(&msg);
            }
            code
        }
    }
}

type SmallResult = Result<Vec<u8>, (i32, String)>;

const SEQ_MAX_ITEMS: f64 = 10_000_000.0;

fn run_seq(args: &[String]) -> SmallResult {
    let (mut sep, mut equal) = ("\n".to_string(), false);
    let mut nums: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-s" | "--separator" => {
                sep = args.get(i + 1).ok_or((1, "seq: option requires an argument -- 's'".to_string()))?.clone();
                i += 1;
            }
            "-w" | "--equal-width" => equal = true,
            _ if a.starts_with("--separator=") => sep = a["--separator=".len()..].to_string(),
            _ if a.starts_with("-s") && a.len() > 2 && a[2..].parse::<f64>().is_err() => sep = a[2..].to_string(),
            _ => nums.push(a),
        }
        i += 1;
    }
    if nums.is_empty() || nums.len() > 3 {
        return Err((1, "seq: usage: seq [-w] [-s SEP] [FIRST [INCR]] LAST".to_string()));
    }
    let parse = |s: &str| -> Result<f64, (i32, String)> {
        s.parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())
            .ok_or_else(|| (1, format!("seq: invalid floating point argument: '{s}'")))
    };
    let (first, incr, last) = match nums.as_slice() {
        [l] => (1.0, 1.0, parse(l)?),
        [f, l] => (parse(f)?, 1.0, parse(l)?),
        [f, s, l] => (parse(f)?, parse(s)?, parse(l)?),
        _ => unreachable!(),
    };
    if incr == 0.0 {
        return Err((1, "seq: invalid Zero increment value: '0'".to_string()));
    }
    let decimals = nums
        .iter()
        .filter_map(|s| s.split_once('.').map(|(_, frac)| frac.chars().take_while(char::is_ascii_digit).count()))
        .max()
        .unwrap_or(0);
    let steps = ((last - first) / incr).floor();
    let count = if steps < 0.0 { 0.0 } else { steps + 1.0 };
    if count > SEQ_MAX_ITEMS {
        return Err((1, format!("seq: refusing to print more than {SEQ_MAX_ITEMS:.0} numbers")));
    }
    let fmt = |v: f64| format!("{v:.decimals$}");
    let width = if equal { fmt(first).len().max(fmt(last).len()) } else { 0 };
    let mut out = String::new();
    for k in 0..count as u64 {
        let mut s = fmt(first + incr * k as f64);
        if s.starts_with("-0") && s[1..].chars().all(|c| matches!(c, '0' | '.')) {
            s.remove(0);
        }
        if s.len() < width {
            let zeros = "0".repeat(width - s.len());
            s = match s.strip_prefix('-') {
                Some(rest) => format!("-{zeros}{rest}"),
                None => format!("{zeros}{s}"),
            };
        }
        if k > 0 {
            out.push_str(&sep);
        }
        out.push_str(&s);
    }
    if count > 0.0 {
        out.push('\n');
    }
    Ok(out.into_bytes())
}

fn run_tac(args: &[String], cwd: &Path, ctx: &ExecCtx, stdin: &ShellPipeReader, stderr: &mut ShellPipeWriter) -> SmallResult {
    let files: Vec<String> = args.iter().filter(|a| a.as_str() != "--").cloned().collect();
    if let Some(bad) = files.iter().find(|a| a.starts_with('-') && a.len() > 1) {
        return Err((1, format!("tac: unsupported flag '{bad}'")));
    }
    let lines = read_text_inputs(&files, cwd, ctx, stdin, "tac", stderr).map_err(|c| (c, String::new()))?;
    let mut out = String::with_capacity(lines.iter().map(|l| l.len() + 1).sum());
    for line in lines.iter().rev() {
        out.push_str(line);
        out.push('\n');
    }
    Ok(out.into_bytes())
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

fn run_base64(args: &[String], cwd: &Path, ctx: &ExecCtx, stdin: &ShellPipeReader) -> SmallResult {
    let (mut decode, mut ignore_garbage, mut wrap) = (false, false, 76usize);
    let mut files: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let wrap_val = match a {
            "-w" | "--wrap" => {
                i += 1;
                Some(args.get(i).map_or("", String::as_str))
            }
            _ if a.starts_with("--wrap=") => Some(&a["--wrap=".len()..]),
            _ if a.starts_with("-w") => Some(&a[2..]),
            _ => None,
        };
        if let Some(v) = wrap_val {
            wrap = v.parse().map_err(|_| (1, format!("base64: invalid wrap size: '{v}'")))?;
        } else {
            match a {
                "-d" | "-D" | "--decode" => decode = true,
                "-i" | "--ignore-garbage" => ignore_garbage = true,
                "-" => files.push(a),
                _ if a.starts_with('-') && a.len() > 1 => return Err((1, format!("base64: unsupported flag '{a}'"))),
                _ => files.push(a),
            }
        }
        i += 1;
    }
    if files.len() > 1 {
        return Err((1, format!("base64: extra operand '{}'", files[1])));
    }
    let data: Vec<u8> = match files.first().copied() {
        None | Some("-") => {
            let mut buf = Vec::new();
            stdin.clone().pipe_to(&mut buf).map_err(|e| (2, format!("base64: stdin: {e}")))?;
            buf
        }
        Some(f) if crate::shell::fence::is_null_device(f) => Vec::new(),
        Some(f) => {
            let full = ctx.resolve_path(cwd, f, PathAccess::Read).map_err(|m| (1, m))?;
            workspace_cache::global()
                .read_file_verified(&full)
                .map_err(|e| (2, format!("base64: {f}: {e}")))?
                .to_vec()
        }
    };
    if decode {
        b64_decode(&data, ignore_garbage).map_err(|m| (1, m))
    } else {
        Ok(b64_encode(&data, wrap))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(args: &[&str]) -> String {
        let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        String::from_utf8(run_seq(&a).unwrap()).unwrap()
    }

    #[test]
    fn seq_counts_up_down_and_formats() {
        assert_eq!(seq(&["3"]), "1\n2\n3\n");
        assert_eq!(seq(&["2", "4"]), "2\n3\n4\n");
        assert_eq!(seq(&["1", "2", "7"]), "1\n3\n5\n7\n");
        assert_eq!(seq(&["3", "-1", "1"]), "3\n2\n1\n");
        assert_eq!(seq(&["0", "0.5", "1.5"]), "0.0\n0.5\n1.0\n1.5\n");
        assert_eq!(seq(&["-s", ",", "3"]), "1,2,3\n");
        assert_eq!(seq(&["-w", "8", "10"]), "08\n09\n10\n");
        assert_eq!(seq(&["5", "1"]), "");
        assert!(run_seq(&["1".into(), "0".into(), "5".into()]).is_err());
        assert!(run_seq(&["x".into()]).is_err());
        assert!(run_seq(&["1e9".into()]).is_err());
    }

    #[test]
    fn base64_round_trips_and_matches_known_vectors() {
        for (plain, enc) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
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
