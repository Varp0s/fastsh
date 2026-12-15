//! End-to-end checks for the bash habits fastsh accepts (brace groups, heredocs, `timeout`, ...).

use std::fs;
use std::path::PathBuf;

use super::{run_command, run_command_with_root};

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fastsh_habit_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Runs `cmd` in `dir` and returns (stdout with LF endings, stderr, exit code).
async fn run(dir: &std::path::Path, cmd: &str) -> (String, String, i32) {
    let r = run_command(cmd, Some(&dir.to_string_lossy()), Some(20_000)).await.unwrap();
    (r.stdout.replace("\r\n", "\n"), r.stderr, r.exit_code)
}

#[tokio::test]
async fn brace_groups_run_as_groups_or_fail_loudly() {
    let d = tmp("brace");
    for (cmd, want) in [
        ("{ echo a; echo b; } | wc -l", "2\n"),
        ("{ echo a; echo b; }", "a\nb\n"),
        ("true && { echo x\necho y\n}", "x\ny\n"),
        ("{ echo a; } > out.txt; cat out.txt", "a\n"),
        ("echo '{ not; a group; }'", "{ not; a group; }\n"),
    ] {
        let (o, e, c) = run(&d, cmd).await;
        assert_eq!((o.as_str(), c), (want, 0), "{cmd}: {e}");
    }
    let r = run_command("{ echo a }", Some(&d.to_string_lossy()), Some(5_000)).await;
    let msg = match r {
        Ok(o) => o.stderr,
        Err(e) => e.to_string(),
    };
    assert!(msg.contains("unterminated"), "{msg}");
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn timeout_runs_commands_and_returns_124_on_expiry() {
    let d = tmp("timeout");
    let (o, e, c) = run(&d, "timeout 5 echo hi").await;
    assert_eq!((o.as_str(), c), ("hi\n", 0), "{e}");
    let (_, _, c) = run(&d, "timeout 5 false").await;
    assert_eq!(c, 1);
    for cmd in ["timeout 0.3 sleep 10", "timeout 0.5 ping -n 30 127.0.0.1"] {
        let t = std::time::Instant::now();
        let (_, e, c) = run(&d, cmd).await;
        assert_eq!(c, 124, "{cmd}: {e}");
        assert!(t.elapsed().as_secs() < 8, "{cmd} took {:?}", t.elapsed());
    }
    // the rest of the script still runs after an expiry
    let (o, _, _) = run(&d, "timeout 0.2 sleep 5; echo after").await;
    assert!(o.contains("after"), "{o}");
    let (_, e, c) = run(&d, "timeout abc echo hi").await;
    assert_eq!(c, 125, "{e}");
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn tree_lists_nested_entries_with_depth_hidden_and_fence_rules() {
    let d = tmp("tree");
    fs::create_dir_all(d.join("proj/src/deep")).unwrap();
    fs::create_dir_all(d.join("proj/.hid")).unwrap();
    fs::write(d.join("proj/a.txt"), "x").unwrap();
    fs::write(d.join("proj/src/m.rs"), "x").unwrap();
    fs::write(d.join("proj/src/deep/z.rs"), "x").unwrap();
    fs::write(d.join("proj/.dot"), "x").unwrap();
    let want = "proj\n├── a.txt\n└── src\n    ├── deep\n    │   └── z.rs\n    └── m.rs\n\n2 directories, 3 files\n";
    let (o, e, c) = run(&d, "tree proj").await;
    assert_eq!((o.as_str(), c), (want, 0), "{e}");
    let (o, _, _) = run(&d, "tree -L 1 proj").await;
    assert_eq!(o, "proj\n├── a.txt\n└── src\n\n1 directory, 1 file\n");
    let (o, _, _) = run(&d, "tree -a -L 1 proj").await;
    assert!(o.contains(".dot") && o.contains(".hid"), "{o}");
    let (o, _, _) = run(&d, "tree -d proj").await;
    assert_eq!(o, "proj\n└── src\n    └── deep\n\n2 directories\n");
    let root = d.join("proj");
    let r = run_command_with_root("tree ..", Some(&root.to_string_lossy()), Some(5_000), Some(&root)).await.unwrap();
    assert_ne!(r.exit_code, 0);
    assert!(r.stderr.contains("blocked by --root"), "{}", r.stderr);
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn grep_include_exclude_and_exclude_dir_filter_recursive_searches() {
    let d = tmp("grepglob");
    fs::create_dir_all(d.join("src/gen")).unwrap();
    fs::create_dir_all(d.join("vendor")).unwrap();
    for f in ["src/a.rs", "src/b.txt", "src/gen/g.rs", "src/skip_me.rs", "vendor/v.rs"] {
        fs::write(d.join(f), "needle\n").unwrap();
    }
    let files = |o: &str| {
        let mut v: Vec<String> = o
            .lines()
            .map(|l| l.replace(char::from(92), "/").trim_start_matches("./").to_string())
            .collect();
        v.sort();
        v
    };
    let (o, e, c) = run(&d, "grep -rl --include='*.rs' needle .").await;
    assert_eq!(c, 0, "{e}");
    assert_eq!(files(&o), ["src/a.rs", "src/gen/g.rs", "src/skip_me.rs", "vendor/v.rs"]);
    let (o, _, _) = run(&d, "grep -rl --include='*.rs' --exclude='skip_*' --exclude-dir=gen --exclude-dir=vendor needle .").await;
    assert_eq!(o.lines().count(), 1, "{o}");
    assert!(o.contains("a.rs"), "{o}");
    let (o, _, _) = run(&d, "grep -rl --exclude-dir vendor needle src").await;
    assert!(!o.contains("vendor") && o.contains("b.txt"), "{o}");
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn perl_regexp_flag_accepts_plain_patterns_and_rejects_pcre_only_features() {
    let d = tmp("perl");
    fs::write(d.join("f.txt"), "abc 123\nfoo7\nxyz\n").unwrap();
    for cmd in [r"grep -P '\d+' f.txt", r"rg -P '\bfoo\d' f.txt"] {
        let (o, e, c) = run(&d, cmd).await;
        assert_eq!(c, 0, "{cmd}: {e}");
        assert!(o.contains("123") || o.contains("foo7"), "{o}");
    }
    for cmd in [r"grep -oP '\w+(?= )' f.txt", r"rg -P '(a)\1' f.txt", r"grep -P '(?<=abc )\d' f.txt"] {
        let (_, e, c) = run(&d, cmd).await;
        assert_eq!(c, 2, "{cmd}");
        assert!(e.contains("PCRE lookaround and backreferences are not supported"), "{e}");
    }
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn rg_multiline_matches_across_lines_and_numbers_each_line() {
    let d = tmp("multiline");
    fs::write(d.join("f.rs"), "fn a() {\n    one();\n}\nfn b() {\n    two();\n}\n").unwrap();
    let (o, e, c) = run(&d, r"rg -U -n 'fn a\(\) \{\n.*\n\}' f.rs").await;
    assert_eq!(c, 0, "{e}");
    assert_eq!(o, "1:fn a() {\n2:    one();\n3:}\n");
    let (o, _, _) = run(&d, r"rg -U -o -n 'one\(\);\n\}' f.rs").await;
    assert_eq!(o, "2:one();\n}\n");
    let (_, _, c) = run(&d, r"rg -U 'nope\nnope' f.rs").await;
    assert_eq!(c, 1);
    let (_, e, c) = run(&d, r"rg -U --counts 'a' f.rs").await;
    assert_eq!(c, 2, "{e}");
    // a plain `\n` pattern also matches CRLF files; `\n` inside a class is left alone
    fs::write(d.join("crlf.rs"), "fn a() {\r\n    one();\r\n}\r\n").unwrap();
    let (o, e, c) = run(&d, r"rg -U -n 'fn a\(\) \{\n[^\n]*one' crlf.rs").await;
    assert_eq!(c, 0, "{e}");
    assert!(o.starts_with("1:fn a() {") && o.contains("2:    one();"), "{o}");
    // without -U a pattern spanning lines is not silently wrong
    let (_, _, c) = run(&d, r"rg -n 'a\(\) \{\n' f.rs").await;
    assert_ne!(c, 0);
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn heredocs_feed_stdin_for_quoted_unquoted_and_tab_stripped_forms() {
    let d = tmp("heredoc");
    let cases: &[(&str, &str)] = &[
        ("cat <<EOF\nhello\nworld\nEOF", "hello\nworld\n"),
        ("X=42; cat <<EOF\nv=$X \"q\" 'a'\nEOF", "v=42 \"q\" 'a'\n"),
        ("cat <<'EOF'\n$X and ${Y} and `z` and 'q'\nEOF", "$X and ${Y} and `z` and 'q'\n"),
        ("cat <<-EOF\n\tindented\n\tEOF", "indented\n"),
        ("cat <<EOF | wc -l\na\nb\nc\nEOF", "3\n"),
        ("cat <<EOF > out.txt\nsaved\nEOF\ncat out.txt", "saved\n"),
        ("echo first; cat <<EOF\nbody\nEOF\necho last", "first\nbody\nlast\n"),
        ("grep b <<EOF\na\nb\nEOF", "b\n"),
        ("cat <<'EOF'\nC:\\temp\\x and \\$X\nEOF", "C:\\temp\\x and \\$X\n"),
        ("echo $((1 << 2))", "4\n"),
    ];
    for (cmd, want) in cases {
        let (o, e, c) = run(&d, cmd).await;
        assert_eq!((o.as_str(), c), (*want, 0), "{cmd:?}: {e}");
    }
    for bad in ["echo x | cat <<EOF\nhi\nEOF", "cat <<A <<B\nx\nA\ny\nB", "cat <<EOF\n$(echo hi)\nEOF"] {
        let err = run_command(bad, Some(&d.to_string_lossy()), Some(5_000)).await.unwrap_err().to_string();
        assert!(err.contains("heredoc form is not supported"), "{bad:?}: {err}");
    }
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn seq_tac_and_base64_work_in_pipelines_and_respect_the_root_fence() {
    let d = tmp("small");
    fs::create_dir_all(d.join("jail")).unwrap();
    fs::write(d.join("secret.txt"), "top\n").unwrap();
    fs::write(d.join("jail/in.txt"), "a\nb\nc\n").unwrap();
    for (cmd, want) in [
        ("seq 3", "1\n2\n3\n"),
        ("seq 2 2 6 | tac", "6\n4\n2\n"),
        ("seq -s, 3", "1,2,3\n"),
        ("tac jail/in.txt", "c\nb\na\n"),
        ("printf hello | base64", "aGVsbG8=\n"),
        ("printf hello | base64 | base64 -d", "hello"),
        ("base64 -w0 jail/in.txt", "YQpiCmMK"),
    ] {
        let (o, e, c) = run(&d, cmd).await;
        assert_eq!((o.as_str(), c), (want, 0), "{cmd}: {e}");
    }
    let jail = d.join("jail");
    for cmd in ["tac ../secret.txt", "base64 ../secret.txt"] {
        let r = run_command_with_root(cmd, Some(&jail.to_string_lossy()), Some(5_000), Some(&jail)).await.unwrap();
        assert_ne!(r.exit_code, 0, "{cmd}");
        assert!(r.stderr.contains("blocked by --root") && !r.stdout.contains("top"), "{cmd}: {}", r.stderr);
    }
    let _ = fs::remove_dir_all(d);
}
