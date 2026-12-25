//! `FASTSH_DENY`: an opt-in list of commands that fastsh refuses to start.
//!
//! The host approves the MCP call, not each command in it. A user who wants some commands stopped
//! whatever the host allows sets, in the `env` of the MCP entry, patterns separated by `;`:
//! `FASTSH_DENY="rm -rf *; git push*"`. The variable is read once, so a script cannot change it.
//!
//! This guards against mistakes. It is not a sandbox: `python -c` can still delete a file.

use std::sync::OnceLock;

/// Shells whose arguments are commands again.
const SHELLS: &[&str] = &[
    "sh", "bash", "dash", "zsh", "cmd", "powershell", "pwsh", "wsl", "fastsh",
];

/// How many arguments of a shell are read as the start of a command.
const MAX_NESTED_ARGS: usize = 12;

fn parse_patterns(raw: &str) -> Vec<String> {
    raw.split([';', '\n'])
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase())
        .filter(|p| !p.is_empty())
        .collect()
}

fn patterns() -> &'static [String] {
    static PATTERNS: OnceLock<Vec<String>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        #[cfg(test)]
        {
            parse_patterns("*fastsh_deny_probe*; touch *fastsh_deny_inner*")
        }
        #[cfg(not(test))]
        {
            // A value that is not Unicode must not turn the guard off without a word.
            let raw = std::env::var_os("FASTSH_DENY").unwrap_or_default();
            parse_patterns(&raw.to_string_lossy())
        }
    })
}

/// `*` is any text and `?` one character. Linear apart from restarts at the last `*`.
fn glob_matches(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if p.get(pi) == Some(&'*') {
            star = Some((pi, ti));
            pi += 1;
        } else if p.get(pi).is_some_and(|c| *c == '?' || *c == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// `C:\Tools\Git.EXE` is `git`.
fn program_name(raw: &str) -> String {
    let name = raw.rsplit(['/', '\\']).next().unwrap_or(raw).to_lowercase();
    match name.rsplit_once('.') {
        Some((stem, "exe" | "cmd" | "bat" | "com")) if !stem.is_empty() => stem.to_string(),
        _ => name,
    }
}

fn refuse_with(patterns: &[String], words: &[&str]) -> Option<String> {
    let (first, args) = words.split_first()?;
    let program = program_name(first);
    let line = std::iter::once(program.as_str())
        .chain(args.iter().copied())
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if let Some(hit) = patterns.iter().find(|p| glob_matches(p, &line)) {
        return Some(format!("[blocked by FASTSH_DENY: `{hit}` forbids this command]"));
    }
    if !SHELLS.contains(&program.as_str()) {
        return None;
    }
    (0..args.len().min(MAX_NESTED_ARGS))
        .find_map(|at| refuse_script_with(patterns, &args[at..].join(" ")))
}

/// Looks at each place in `text` where a command may start, without regard to quotes: the text is
/// for another shell, and a command refused for its quoted text is better than one that slips by.
fn refuse_script_with(patterns: &[String], text: &str) -> Option<String> {
    text.split([';', '|', '&', '\n', '{', '}', '(', ')', '`'])
        .find_map(|part| {
            let words: Vec<&str> = part
                .split_whitespace()
                .map(|w| w.trim_matches(['"', '\'']))
                .filter(|w| !w.is_empty())
                .skip_while(|w| {
                    matches!(*w, "do" | "then" | "else" | "!" | "if" | "while" | "until" | "sudo")
                        || w.split_once('=').is_some_and(|(n, _)| {
                            !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        })
                })
                .collect();
            refuse_with(patterns, &words)
        })
}

/// Why this command, a program and its expanded arguments, must not start.
pub(crate) fn refuse<S: AsRef<str>>(words: impl IntoIterator<Item = S>) -> Option<String> {
    let patterns = patterns();
    if patterns.is_empty() {
        return None;
    }
    let words: Vec<S> = words.into_iter().collect();
    refuse_with(patterns, &words.iter().map(AsRef::as_ref).collect::<Vec<_>>())
}

/// Why this script, which another shell runs whole, must not start.
pub(crate) fn refuse_script(text: &str) -> Option<String> {
    let patterns = patterns();
    if patterns.is_empty() {
        return None;
    }
    refuse_script_with(patterns, text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::run_command;

    #[test]
    fn patterns_match_the_whole_command_and_look_into_shells() {
        let list = parse_patterns(" rm -rf * ;git   push*;; *.PROD.* \n shutdown");
        assert_eq!(list, ["rm -rf *", "git push*", "*.prod.*", "shutdown"]);
        let blocked = |words: &[&str]| refuse_with(&list, words).is_some();
        for words in [
            &["rm", "-rf", "dist"][..],
            &["RM.exe", "-rf", "my dir"],
            &[r"C:\Program Files\Git\cmd\git.exe", "push", "origin"],
            &["git", "push"],
            &["curl", "https://api.prod.example.com"],
            &["shutdown"],
            &["bash", "-c", "cd x && rm -rf y"],
            &["bash", "-lc", "for f in a; do rm -rf $f; done"],
            &["cmd", "/d", "/c", "git push"],
            &["powershell.exe", "-NoProfile", "-Command", "if ($x) { git push }"],
            &["fastsh", "run", "A=1 rm -rf x"],
            &["sh", "-c", "bash -c 'git push'"],
        ] {
            assert!(blocked(words), "{words:?}");
        }
        for words in [
            &["rm", "a.txt"][..],
            &["git", "status"],
            &["echo", "git", "push"],
            &["shutdown", "/a"],
            &["bash", "-c", "git status"],
            &[""],
            &[],
        ] {
            assert!(!blocked(words), "{words:?}");
        }
        assert!(refuse_with(&[], &["rm", "-rf", "x"]).is_none());
    }

    #[test]
    fn a_long_line_with_many_stars_stays_fast() {
        let t = std::time::Instant::now();
        assert!(!glob_matches("*a*a*a*a*a*a*a*b", &"a".repeat(20_000)));
        assert!(t.elapsed().as_secs() < 5);
    }

    /// Every way to start a command asks the list. The probe pattern is set for all tests.
    #[tokio::test]
    async fn every_way_to_start_a_command_is_checked() {
        let dir = std::env::temp_dir().join(format!("fastsh_deny_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = dir.to_string_lossy().into_owned();
        for cmd in [
            "touch fastsh_deny_probe",
            "x=probe; touch fastsh_deny_$x",
            "echo fastsh_deny_probe | xargs touch",
            "env touch fastsh_deny_probe",
            "timeout 5 touch fastsh_deny_probe",
            "command touch fastsh_deny_probe",
            "f() { touch \"$1\"; }; f fastsh_deny_probe",
            "echo a > a.txt; find . -name a.txt -exec cp {} fastsh_deny_probe \\;",
            "cmd /c 'echo 1 > fastsh_deny_probe'",
            "powershell -NoProfile -Command \"New-Item fastsh_deny_probe\"",
            "New-Item fastsh_deny_probe -ItemType File",
            "FASTSH_DENY= touch fastsh_deny_probe",
            // Only the inner command matches here.
            "echo fastsh_deny_inner | xargs touch",
            "env A=1 touch fastsh_deny_inner",
            "timeout 5 touch fastsh_deny_inner",
            "time touch fastsh_deny_inner",
            "command touch fastsh_deny_inner",
            "find . -name a.txt -exec touch fastsh_deny_inner \\;",
            "fd a.txt -x touch fastsh_deny_inner",
            "eval 'touch fastsh_deny_inner'",
            "sh -c 'touch fastsh_deny_inner'",
        ] {
            let r = run_command(cmd, Some(&cwd), Some(20_000)).await.unwrap();
            let said = format!("{}{}", r.stdout, r.stderr);
            assert!(said.contains("blocked by FASTSH_DENY"), "{cmd}: {said}");
            for name in ["fastsh_deny_probe", "fastsh_deny_inner"] {
                assert!(!dir.join(name).exists(), "{cmd}");
            }
        }
        let alone = run_command("cmd.exe /c echo fastsh_deny_probe", Some(&cwd), None).await.unwrap();
        assert_eq!(alone.exit_code, 126, "{}", alone.stderr);
        let r = run_command("touch other; ls", Some(&cwd), Some(20_000)).await.unwrap();
        assert!(r.exit_code == 0 && r.stdout.contains("other"), "{}", r.stderr);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
