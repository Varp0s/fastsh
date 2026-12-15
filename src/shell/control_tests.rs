//! End-to-end checks for `for` / `while` / `until` / `if`, `break` / `continue` and `read`.

use std::fs;
use std::path::PathBuf;

use super::{run_command, run_command_with_root};

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("fastsh_ctl_{tag}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

/// Runs `cmd` in `dir` and returns (stdout with LF endings, stderr, exit code).
async fn run(dir: &std::path::Path, cmd: &str) -> (String, String, i32) {
    let r = run_command(cmd, Some(&dir.to_string_lossy()), Some(20_000)).await.unwrap();
    (r.stdout.replace("\r\n", "\n"), r.stderr, r.exit_code)
}

/// Like `run`, but a rejected command (parse error) comes back as its message in stderr.
async fn run_any(dir: &std::path::Path, cmd: &str) -> (String, String, i32) {
    match run_command(cmd, Some(&dir.to_string_lossy()), Some(20_000)).await {
        Ok(r) => (r.stdout.replace("\r\n", "\n"), r.stderr, r.exit_code),
        Err(e) => (String::new(), e.to_string(), 1),
    }
}

async fn check(dir: &std::path::Path, cases: &[(&str, &str, i32)]) {
    for (cmd, want, code) in cases {
        let (o, e, c) = run(dir, cmd).await;
        assert_eq!((o.as_str(), c), (*want, *code), "{cmd}\nstderr: {e}");
    }
}

#[tokio::test]
async fn for_loops_over_literals_globs_and_substitutions() {
    let d = tmp("for");
    fs::write(d.join("a.txt"), "x").unwrap();
    fs::write(d.join("b.txt"), "x").unwrap();
    fs::write(d.join("c.log"), "x").unwrap();
    check(
        &d,
        &[
            ("for i in a b c; do echo $i; done", "a\nb\nc\n", 0),
            ("for i in a b c\ndo\n  echo $i\ndone", "a\nb\nc\n", 0),
            ("for f in *.txt; do echo $f; done", "a.txt\nb.txt\n", 0),
            ("for w in $(echo p q r); do echo got $w; done", "got p\ngot q\ngot r\n", 0),
            ("for w in $(seq 1 3); do echo $w; done", "1\n2\n3\n", 0),
            ("for i in; do echo never; done; echo end", "end\n", 0),
            ("for i in 'a b' c; do echo \"[$i]\"; done", "[a b]\n[c]\n", 0),
            ("n=$(for i in 1 2 3; do echo -n $i; done); echo \"[$n]\"", "[123]\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn state_survives_iterations_and_is_visible_after_the_construct() {
    let d = tmp("state");
    fs::create_dir_all(d.join("sub")).unwrap();
    check(
        &d,
        &[
            ("n=0; for x in 1 2 3; do n=$((n+x)); done; echo n=$n x=$x", "n=6 x=3\n", 0),
            ("i=0; while [ $i -lt 3 ]; do i=$((i+1)); done; echo $i", "3\n", 0),
            ("i=0; until [ $i -ge 4 ]; do i=$((i+1)); done; echo $i", "4\n", 0),
            ("for x in 1 2; do y=$x; done; echo $y", "2\n", 0),
            ("if true; then z=set; fi; echo $z", "set\n", 0),
            ("export E1=a; for x in 1; do export E1=b; export E2=c; done; echo $E1 $E2", "b c\n", 0),
            ("for x in 1; do unset V1; done; V1=q; for x in 1; do unset V1; done; echo \"[$V1]\"", "[]\n", 0),
            ("for x in sub; do cd $x; done; pwd | sed 's|.*[/\\\\]||'", "sub\n", 0),
            ("false; for x in 1; do echo $?; done", "1\n", 0),
            ("for x in 1 2; do echo ${zz:-def} ${yy:=set}; done; echo $yy", "def set\ndef set\nset\n", 0),
            ("a=1; for x in 1; do for y in 1; do a=$((a+10)); done; done; echo $a", "11\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn while_read_consumes_lines_from_redirects_and_pipes() {
    let d = tmp("read");
    fs::write(d.join("f.txt"), "one two\n  three   four five\nlast").unwrap();
    fs::write(d.join("g.txt"), "l1\nl2\nl3\nl4\n").unwrap();
    check(
        &d,
        &[
            // a last line without a trailing newline ends the loop (read returns 1), like bash
            ("while read -r a b; do echo \"[$a|$b]\"; done < f.txt", "[one|two]\n[three|four five]\n", 0),
            // ... and the usual idiom keeps it
            (
                "while read -r a b || [ -n \"$a\" ]; do echo \"[$a|$b]\"; done < f.txt",
                "[one|two]\n[three|four five]\n[last|]\n",
                0,
            ),
            ("printf 'x y\\nz\\n' | while read a b; do echo \"$b-$a\"; done", "y-x\n-z\n", 0),
            ("cat g.txt | while read l; do echo \"> $l\"; done", "> l1\n> l2\n> l3\n> l4\n", 0),
            // successive reads take successive lines
            ("while read l; do read x; echo \"$l-$x\"; done < g.txt", "l1-l2\nl3-l4\n", 0),
            ("while IFS= read -r l; do echo \"[$l]\"; done < f.txt", "[one two]\n[  three   four five]\n", 0),
            ("read -r a b < g.txt; echo \"$a $b|\"", "l1 |\n", 0),
            ("read a < g.txt; echo $?; read b < /dev/null; echo \"[$b] $?\"", "0\n[] 1\n", 0),
            ("echo 'a b c' | { read x y; echo \"$y|$x\"; }", "b c|a\n", 0),
            ("echo 'a:b:c' | { IFS=: read x y; echo \"$x $y\"; }", "a b:c\n", 0),
            ("printf 'a\\\\\\nb\\n' > bs.txt; read l < bs.txt; echo \"[$l]\"; read -r l < bs.txt; echo \"[$l]\"", "[ab]\n[a\\]\n", 0),
            ("echo hi there | { read; echo \"[$REPLY]\"; }", "[hi there]\n", 0),
        ],
    )
    .await;
    let (_, e, c) = run(&d, "read -t 1 x").await;
    assert!(c != 0 && e.contains("not supported"), "{e}");
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn loop_output_goes_through_pipes_and_redirects() {
    let d = tmp("pipes");
    check(
        &d,
        &[
            ("for i in 2 1 3; do echo $i; done | sort", "1\n2\n3\n", 0),
            ("for i in 1 2 3; do echo $i; done | head -1", "1\n", 0),
            ("for i in 1 2; do echo $i; done > out.txt; cat out.txt", "1\n2\n", 0),
            ("for i in 1 2; do echo $i; done >> out.txt; wc -l < out.txt | tr -d ' '", "4\n", 0),
            ("for i in 1; do echo err >&2; done 2>&1 | cat", "err\n", 0),
            ("while read l; do echo \"<$l>\"; done < out.txt | tail -1", "<2>\n", 0),
            ("for i in 1 2; do echo $i; done && echo ok || echo bad", "1\n2\nok\n", 0),
            ("false || for i in 1; do echo in; done", "in\n", 0),
            ("if true; then echo a; fi | tr a b", "b\n", 0),
            ("for i in 1; do echo o; echo e >&2; done > o2.txt 2> e2.txt; cat o2.txt e2.txt", "o\ne\n", 0),
            ("for i in 1 2 3; do echo $i; done | while read x; do echo got $x; done", "got 1\ngot 2\ngot 3\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn if_elif_else_pick_one_branch_and_report_status() {
    let d = tmp("if");
    check(
        &d,
        &[
            ("if true; then echo a; elif true; then echo b; else echo c; fi", "a\n", 0),
            ("if false; then echo a; elif true; then echo b; else echo c; fi", "b\n", 0),
            ("if false; then echo a; elif false; then echo b; else echo c; fi", "c\n", 0),
            ("if false; then echo a; fi; echo st=$?", "st=0\n", 0),
            ("if true; then false; fi; echo st=$?", "st=1\n", 0),
            ("if false; then :; else exit 5; fi; echo no", "", 5),
            ("if [ 1 -lt 2 ]\nthen\n  echo lt\nfi", "lt\n", 0),
            ("if ! false; then echo neg; fi", "neg\n", 0),
            ("if echo cond-out; then echo then; fi", "cond-out\nthen\n", 0),
            ("x=1; if x=2; true; then echo $x; fi", "2\n", 0),
            ("if true && false; then echo a; else echo b; fi", "b\n", 0),
            ("if grep -q one f.txt 2>/dev/null; then echo found; else echo none; fi", "none\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn nested_constructs_and_loop_control() {
    let d = tmp("nest");
    check(
        &d,
        &[
            (
                "for i in 1 2 3; do if [ $i = 2 ]; then for j in a b; do echo $i$j; done; fi; done",
                "2a\n2b\n",
                0,
            ),
            ("for i in 1 2 3; do if [ $i = 2 ]; then continue; fi; echo $i; done", "1\n3\n", 0),
            ("for i in 1 2 3; do if [ $i = 2 ]; then break; fi; echo $i; done; echo end $i", "1\nend 2\n", 0),
            (
                "for i in 1 2; do for j in a b c; do if [ $j = b ]; then break; fi; echo $i$j; done; done",
                "1a\n2a\n",
                0,
            ),
            (
                "for i in 1 2; do for j in a b; do if [ $j = b ]; then break 2; fi; echo $i$j; done; done; echo done",
                "1a\ndone\n",
                0,
            ),
            (
                "for i in 1 2; do for j in a b; do if [ $j = a ]; then continue 2; fi; echo no; done; echo no; done; echo end",
                "end\n",
                0,
            ),
            ("i=0; while :; do i=$((i+1)); [ $i -ge 5 ] && break; done; echo $i", "5\n", 0),
            ("i=0; while [ $i -lt 5 ]; do i=$((i+1)); [ $i -lt 3 ] && continue; echo $i; done", "3\n4\n5\n", 0),
            ("i=0; while [ $i -lt 3 ]; do i=$((i+1)); if [ $i = 2 ]; then if true; then continue; fi; fi; echo $i; done", "1\n3\n", 0),
            ("for i in 1 2; do break; done; echo $?", "0\n", 0),
            ("for a in 1 2; do for b in 1 2; do for c in 1 2; do n=$((n+1)); done; done; done; echo $n", "8\n", 0),
            ("while break; do echo no; done; echo ok", "ok\n", 0),
            ("echo before; break; echo after", "before\nafter\n", 0),
        ],
    )
    .await;
    let (_, e, _) = run(&d, "break").await;
    assert!(e.contains("only meaningful"), "{e}");
    let (_, e, _) = run(&d, "if true; then continue; fi").await;
    assert!(e.contains("only meaningful"), "{e}");
    let (_, e, _) = run(&d, "for i in 1; do break x; done").await;
    assert!(e.contains("numeric argument"), "{e}");
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn exit_and_statuses_inside_constructs() {
    let d = tmp("exit");
    check(
        &d,
        &[
            ("for i in 1 2 3; do echo $i; exit 7; done; echo not", "1\n", 7),
            ("for i in 1; do if true; then while true; do exit 4; done; fi; done; echo not", "", 4),
            ("while true; do echo once; exit 0; done; echo not", "once\n", 0),
            ("for i in 1 2 3; do false; done; echo st=$?", "st=1\n", 0),
            ("for i in 1 2 3; do true; done; echo st=$?", "st=0\n", 0),
            ("for i in; do false; done; echo st=$?", "st=0\n", 0),
            ("while false; do :; done; echo st=$?", "st=0\n", 0),
            ("i=0; while [ $i -lt 2 ]; do i=$((i+1)); false; done; echo st=$?", "st=1\n", 0),
            ("until true; do :; done; echo st=$?", "st=0\n", 0),
            ("for i in 1 2; do false; done", "", 1),
            ("set -e; for i in 1 2; do false; echo no; done; echo after", "", 1),
            ("for i in 1; do (echo sub; exit 3); echo back $?; done", "sub\nback 3\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn pieces_round_trip_exactly_through_quoting() {
    let d = tmp("quote");
    check(
        &d,
        &[
            (
                "for i in 1; do echo 'it'\"'\"'s' \"a\\\\b\" '$HOME' $((1+2)) `echo bt`; done",
                "it's a\\b $HOME 3 bt\n",
                0,
            ),
            ("for i in 1 2; do echo a\necho \"b $i\"\ndone", "a\nb 1\na\nb 2\n", 0),
            ("for f in a; do echo 'C:\\dir\\x'; done", "C:\\dir\\x\n", 0),
            ("for i in 1; do echo \"$(echo 'q q') $(( 2 * 3 ))\"; done", "q q 6\n", 0),
            ("for i in 1; do printf '%s|' 'a b' \"c d\"; echo; done", "a b|c d|\n", 0),
            ("for i in 1; do { echo a$i; echo b; }; done", "a1\nb\n", 0),
            ("for i in 1 2; do\ncat <<EOF\nhello $i\nEOF\ndone", "hello 1\nhello 2\n", 0),
            ("for i in 1; do # note: done fi\n echo ok # trailing\ndone", "ok\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn reserved_words_as_ordinary_words_are_left_alone() {
    let d = tmp("words");
    fs::write(d.join("done"), "in a file named done\n").unwrap();
    fs::write(d.join("data.txt"), "if x\nfor y\nwhile z\n").unwrap();
    check(
        &d,
        &[
            ("echo if for while until done fi then else", "if for while until done fi then else\n", 0),
            ("cat done", "in a file named done\n", 0),
            ("echo 'for i in a; do x; done'", "for i in a; do x; done\n", 0),
            ("echo \"if x; then y; fi\"", "if x; then y; fi\n", 0),
            ("done=1; fi=2; echo $done$fi", "12\n", 0),
            ("grep -c while data.txt", "1\n", 0),
            ("rg -n '^if' data.txt", "1:if x\n", 0),
            ("awk 'BEGIN { if (1) print \"awk-if\" }'", "awk-if\n", 0),
            ("echo '{\"a\":1}' | jq 'if .a == 1 then \"one\" else \"other\" end' -r", "one\n", 0),
            ("echo for-loop | sed 's/for/FOR/'", "FOR-loop\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn endless_loops_stop_at_the_timeout_and_cancel() {
    let d = tmp("timeout");
    for cmd in ["while true; do :; done", "for i in $(seq 1 100000); do :; done", "until false; do :; done"] {
        let t = std::time::Instant::now();
        let r = run_command(cmd, Some(&d.to_string_lossy()), Some(800)).await.unwrap();
        assert_eq!(r.exit_code, 124, "{cmd}");
        assert!(r.timed_out, "{cmd}");
        assert!(t.elapsed().as_secs() < 8, "{cmd} took {:?}", t.elapsed());
    }
    // work after the loop in the same command does not run once the deadline passed
    let r = run_command("while true; do :; done; echo after", Some(&d.to_string_lossy()), Some(500))
        .await
        .unwrap();
    assert!(!r.stdout.contains("after"), "{}", r.stdout);
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn bodies_stay_inside_the_root_fence() {
    let outer = tmp("fence");
    let root = outer.join("root");
    fs::create_dir_all(root.join("in")).unwrap();
    fs::write(outer.join("secret.txt"), "secret\n").unwrap();
    fs::write(root.join("ok.txt"), "ok\n").unwrap();
    let go = |cmd: &'static str| {
        let root = root.clone();
        async move {
            let r = run_command_with_root(cmd, Some(&root.to_string_lossy()), Some(20_000), Some(&root)).await;
            match r {
                Ok(o) => (o.stdout.replace("\r\n", "\n"), o.stderr),
                Err(e) => (String::new(), e.to_string()),
            }
        }
    };
    for cmd in [
        "for i in 1; do cat ../secret.txt; done",
        "if true; then cat ../secret.txt; fi",
        "while true; do cat ../secret.txt; break; done",
        "for i in 1; do for j in 1; do cat ../secret.txt; done; done",
        "for i in 1; do x=$(cat ../secret.txt); echo $x; done",
        "for i in 1; do echo x > ../out.txt; done",
        "for i in 1; do cd ..; cat secret.txt; done",
        "for f in ../*; do echo $f; done",
        "while read l; do echo $l; done < ../secret.txt",
        "for i in 1; do cd in; echo hi > z.txt; done",
    ] {
        let (o, e) = go(cmd).await;
        assert!(!o.contains("secret"), "{cmd}: leaked {o}");
        assert!(e.contains("blocked by --root"), "{cmd}: {e}");
    }
    assert!(!outer.join("out.txt").exists());
    assert!(!root.join("in").join("z.txt").exists());
    // the same constructs work inside the root
    let (o, e) = go("for f in *.txt; do cat $f; done").await;
    assert_eq!((o.as_str(), e.as_str()), ("ok\n", ""));
    let (o, _) = go("for i in 1 2; do echo $i; done > made.txt; while read l; do echo \"<$l>\"; done < made.txt").await;
    assert_eq!(o, "<1>\n<2>\n");
    let _ = fs::remove_dir_all(outer);
}

#[tokio::test]
async fn unsupported_forms_fail_with_a_clear_parse_error() {
    let d = tmp("unsupported");
    for (cmd, needle) in [
        ("for ((i=0; i<3; i++)); do echo $i; done", "C-style"),
        ("for x; do echo $x; done", "positional"),
        ("select x in a b; do echo $x; done", "select"),
        ("function f { echo hi; }", "functions"),
        ("f() { echo hi; }", "functions"),
        ("for i in a b; do echo $i", "done"),
        ("while true; do echo x", "done"),
        ("if true; then echo x", "fi"),
        ("fi", "unexpected"),
        ("done", "unexpected"),
        ("for i in 1; do done", "empty"),
        ("for i in a; do echo $i; done &", "background"),
        ("for i in 1; do sleep 1 & done", "background"),
        ("for i in a | b; do :; done", "operator"),
        ("for 1x in a; do :; done", "variable name"),
    ] {
        let (_, e, c) = run_any(&d, cmd).await;
        assert!(c != 0, "{cmd}");
        assert!(e.contains("shell parse error") && e.contains(needle), "{cmd}: {e}");
    }
    let deep = "if true; then ".repeat(12) + "echo x" + &"; fi".repeat(12);
    let (_, e, c) = run_any(&d, &deep).await;
    assert!(c != 0 && e.contains("nesting"), "{e}");
    let ok = "if true; then ".repeat(8) + "echo deep" + &"; fi".repeat(8);
    let (o, e, c) = run(&d, &ok).await;
    assert_eq!((o.as_str(), c), ("deep\n", 0), "{e}");
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn names_that_collide_with_the_environment_are_refused() {
    let d = tmp("collide");
    for cmd in ["for path in a b; do echo $path; done", "echo x | while read path; do echo $path; done"] {
        let (_, e, c) = run_any(&d, cmd).await;
        assert!(c != 0 && e.contains("collides with an environment variable"), "{cmd}: {e}");
    }
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn case_matches_glob_patterns_alternatives_and_quoted_text() {
    let d = tmp("case");
    check(
        &d,
        &[
            ("case foo in f*) echo glob;; bar) echo no;; esac", "glob\n", 0),
            ("x=hello; case $x in h*|j*) echo hj;; *) echo other;; esac", "hj\n", 0),
            ("x=zzz; case $x in h*|j*) echo hj;; *) echo other;; esac", "other\n", 0),
            ("case 'a b' in 'a b') echo exact;; esac", "exact\n", 0),
            ("x='a b'; case $x in a) echo split;; 'a b') echo whole;; esac", "whole\n", 0),
            ("case '*' in '*') echo literal-star;; esac", "literal-star\n", 0),
            ("case abc in '*') echo wrong;; *) echo right;; esac", "right\n", 0),
            ("case Z in [a-z]) echo lower;; [A-Z]) echo upper;; esac", "upper\n", 0),
            ("case 7 in [!0-6]) echo high;; esac", "high\n", 0),
            ("case a/b in *) echo any;; esac", "any\n", 0),
            ("case x in a) echo a;; esac; echo st=$?", "st=0\n", 0),
            ("case q in a|b) :;; q) false;; esac; echo st=$?", "st=1\n", 0),
            ("case $unset in '') echo empty;; esac", "empty\n", 0),
            ("case x in a) echo a\necho multi\n;;\nx) echo y\nesac", "y\n", 0),
            ("case x in (x) echo paren;; esac", "paren\n", 0),
            ("x=1; case 1 in 1) x=2; y=3;; esac; echo $x $y", "2 3\n", 0),
            ("for f in a.txt b.log c.txt; do case $f in *.txt) echo txt:$f;; *.log) echo log:$f;; esac; done", "txt:a.txt\nlog:b.log\ntxt:c.txt\n", 0),
            ("for i in a b; do case $i in a) continue;; esac; echo $i; done", "b\n", 0),
            ("for i in a b; do case $i in a) break;; esac; echo $i; done; echo end", "end\n", 0),
            ("case x in x) exit 6;; esac; echo no", "", 6),
            ("case x in x) echo hit;; esac | tr h H", "Hit\n", 0),
        ],
    )
    .await;
    for (cmd, needle) in [
        ("case x in [[:alpha:]]) echo a;; esac", "character class"),
        ("case x in a$y) echo a;; esac", "expansion"),
        ("case x in @(a|b)) echo a;; esac", "extended globs"),
        ("case x in a) echo a", "esac"),
    ] {
        let (_, e, c) = run_any(&d, cmd).await;
        assert!(c != 0 && e.contains("shell parse error") && e.contains(needle), "{cmd}: {e}");
    }
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn double_bracket_maps_onto_plain_tests_or_fails_loudly() {
    let d = tmp("dbracket");
    fs::write(d.join("here.txt"), "x").unwrap();
    check(
        &d,
        &[
            ("if [[ -f here.txt ]]; then echo yes; fi", "yes\n", 0),
            ("[[ -f nope.txt ]] || echo missing", "missing\n", 0),
            ("x=abc; [[ $x == abc ]] && echo eq", "eq\n", 0),
            ("x='a b'; [[ $x == 'a b' ]] && echo eq-space", "eq-space\n", 0),
            ("x=; [[ -z $x ]] && echo empty; [[ -n $x ]] || echo not-n", "empty\nnot-n\n", 0),
            ("[[ -f here.txt && -d . ]] && echo both", "both\n", 0),
            ("[[ -f nope.txt || -d . ]] && echo either", "either\n", 0),
            ("n=5; [[ $n -gt 3 ]] && echo gt; [[ $n -lt 3 ]] || echo not-lt", "gt\nnot-lt\n", 0),
            ("[[ ! -e nope.txt ]] && echo gone", "gone\n", 0),
            ("x=hi; [[ $x ]] && echo set", "set\n", 0),
            ("x=hi; [[ $x != other ]] && echo ne", "ne\n", 0),
            // an unquoted variable never splits or globs inside [[ ]]
            ("x='a b'; [[ -n $x ]] && echo one-word", "one-word\n", 0),
            ("x='*'; [[ $x == '*' ]] && echo star", "star\n", 0),
            ("false || [[ -f here.txt && -d . ]] && echo prec", "prec\n", 0),
            ("[[ -f nope.txt && -d . ]]; echo st=$?", "st=1\n", 0),
            ("for f in here.txt nope.txt; do [[ -f $f ]] && echo have $f || echo miss $f; done", "have here.txt\nmiss nope.txt\n", 0),
            ("while [[ ${n:-0} -lt 3 ]]; do n=$(( ${n:-0} + 1 )); done; echo $n", "3\n", 0),
            ("echo [[ not a test ]]", "[[ not a test ]]\n", 0),
        ],
    )
    .await;
    for (cmd, needle) in [
        ("[[ abc =~ b ]]", "regex"),
        ("x=abc; [[ $x == a* ]]", "glob pattern"),
        ("x=abc; [[ $x == $x ]]", "glob pattern"),
        ("[[ -f a && -d b || -e c ]]", "mixing"),
        ("[[ ( -f a ) ]]", "parentheses"),
        ("[[ a < b ]]", "not supported"),
        ("[[ -v x ]]", "not supported"),
        ("[[ -f a", "[["),
    ] {
        let (_, e, c) = run_any(&d, cmd).await;
        assert!(c != 0 && e.contains("shell parse error") && e.contains(needle), "{cmd}: {e}");
    }
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn break_and_continue_inside_groups_are_refused_not_misapplied() {
    let d = tmp("sub_break");
    for cmd in [
        "for i in 1 2; do (break); echo $i; done",
        "for i in 1 2; do x=$(continue); done",
        "for i in 1 2; do echo a | break; done",
        "for i in 1 2; do { echo a; break; }; done",
        "for i in 1 2; do ( if true; then continue; fi ); done",
    ] {
        let (o, e, c) = run_any(&d, cmd).await;
        assert!(c != 0 && o.is_empty() && e.contains("not supported"), "{cmd}: {o} {e}");
    }
    // a loop inside a group is its own scope
    check(
        &d,
        &[
            ("( for i in 1 2; do echo $i; break; done )", "1\n", 0),
            ("for i in 1 2; do (for j in 1 2; do break; done; echo in$i); done", "in1\nin2\n", 0),
            ("echo x | while read l; do break; done; echo ok", "ok\n", 0),
        ],
    )
    .await;
    let _ = fs::remove_dir_all(d);
}

#[tokio::test]
async fn internal_control_built_ins_cannot_be_reached_by_a_dynamic_name() {
    let d = tmp("dyn");
    for cmd in [
        "c=__fastsh_for; $c 'echo hi' i 1",
        "c=__FASTSH_IF; $c true 'echo hi'",
        "c=__fastsh_while; $c false 'echo hi'",
        "timeout 5 __fastsh_for 'echo hi' i 1",
        "env __fastsh_if true 'echo hi'",
        "echo 'echo hi' | xargs __fastsh_for i",
    ] {
        let (o, e, c) = run_any(&d, cmd).await;
        assert!(c != 0 && !o.contains("hi") && e.contains("not found"), "{cmd}: {o} {e}");
    }
    let _ = fs::remove_dir_all(d);
}
