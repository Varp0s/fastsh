//! End-to-end checks for the bash habits fastsh accepts (brace groups, heredocs, `timeout`, ...).

use std::fs;
use std::path::PathBuf;

use super::run_command;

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
