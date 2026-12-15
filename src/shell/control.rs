//! `for` / `while` / `until` / `if` / `break` / `continue` / `read`.
//!
//! `rewrite_ctl.rs` turns each construct into one ordinary simple command whose arguments are
//! the single-quoted pieces (`__fastsh_for 'BODY' VAR WORDS...`). While the outer command is
//! walked (`collect_control`), every piece is prepared exactly like a command typed directly: the
//! same rewrites, the same `--root` walk, the same registration of built-ins and externals. At run
//! time the built-ins execute a prepared piece with `execute_with_pipes` on a clone of their
//! `context.state`, so the pieces use the same command table, `ExecCtx` and kill signal.
//!
//! State: `execute_with_pipes` does not return its shell state, so every prepared piece ends with a
//! hidden `__fastsh_ctl_end` that stores its final `ShellState` in a thread-local slot (one slot per
//! running construct, found through the shell variable `__FASTSH_CTL`). The construct keeps that
//! full state for the next iteration and, when it finishes, reports the differences from its entry
//! state as `EnvChange`s. `break`/`continue` store a signal plus their state in the slot and end the
//! nested list with `Exit`; each enclosing construct sees the signal and either consumes it (loops)
//! or hands it on to its parent slot (`if`, outer loops for `break N`). A nested list that ends
//! without a captured state and without a signal was ended by `exit` (or `set -e`): the construct
//! ends too with `ExecuteResult::Exit`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use deno_task_shell::parser::{self, SequentialList};
use deno_task_shell::{
    execute_with_pipes, EnvChange, ExecuteResult, ShellCommand, ShellCommandContext, ShellOptions,
    ShellPipeReader, ShellPipeWriter, ShellState, SignalKind,
};
use futures::future::LocalBoxFuture;
use futures::FutureExt;

use super::exec::{format_shell_parse_error, sequential_list_has_async};
use super::fence::ExecCtx;
use super::preprocess::{
    collect_ast_commands_inner, literal_word_text, preprocess_arithmetic, preprocess_command_cow,
    preprocess_multiple_redirects, preprocess_param_expansions, rewrite_dynamic_commands,
    rewrite_shell_words_into, uppercase_var_names, validate_shell_complexity, AstWalkInfo,
    RewriteTable,
};
use super::rewrite::rewrite_brace_groups;
use super::rewrite_ctl::{
    is_control_name, rewrite_control_flow, CASE_CMD, END_CMD, FOR_CMD, MAX_CTL_DEPTH, UNTIL_CMD,
    WHILE_CMD,
};
use super::write_pipes_async;

const CTL_VAR: &str = "__FASTSH_CTL";

/// A piece of a construct, rewritten and parsed, ready to run (with the capture trailer).
pub(super) struct Prepared {
    list: SequentialList,
    /// Upper-cased identifiers appearing in the piece: the candidates for shell-variable changes.
    names: Vec<String>,
}

pub(super) type Bodies = HashMap<String, Arc<Prepared>>;

fn ident_names(src: &str, out: &mut Vec<String>) {
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphabetic() || b[i] == b'_' {
            let st = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let n = src[st..i].to_ascii_uppercase();
            if !out.contains(&n) {
                out.push(n);
            }
        } else {
            i += 1;
        }
    }
}

fn is_ident(s: &str) -> bool {
    let mut it = s.bytes();
    matches!(it.next(), Some(c) if c.is_ascii_alphabetic() || c == b'_')
        && it.all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

// ---------------------------------------------------------------------------------------------
// Collect-time preparation (runs while the outer command is walked, before anything executes)
// ---------------------------------------------------------------------------------------------

/// Same collision rule as a plain `name=value` assignment.
fn check_var_name(name: &str, info: &AstWalkInfo) -> Result<(), String> {
    if name.bytes().any(|b| b.is_ascii_lowercase()) {
        let upper = name.to_ascii_uppercase();
        if upper == "PWD" || std::env::var_os(name).is_some() || info.extra_env_upper.contains(&upper) {
            return Err(format!(
                "`{name}` collides with an environment variable (names are case-insensitive on Windows): use another name, or `export` to override it"
            ));
        }
    }
    Ok(())
}

fn prepare_piece(
    src: &str,
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    let r1 = rewrite_control_flow(src)?;
    let r2 = rewrite_brace_groups(&r1)?;
    validate_shell_complexity(&r2)?;
    let n = preprocess_command_cow(&r2);
    let m = preprocess_multiple_redirects(&n, table).map_err(format_shell_parse_error)?;
    let p = preprocess_param_expansions(&m).map_err(format_shell_parse_error)?;
    let a = preprocess_arithmetic(&p).map_err(format_shell_parse_error)?;
    let mut list = parser::parse(&a).map_err(format_shell_parse_error)?;

    collect_ast_commands_inner(&list, cwd, root, table, info, true)?;
    uppercase_var_names(&mut list);
    rewrite_shell_words_into(&mut list, table, root.is_some());
    rewrite_dynamic_commands(&mut list);
    if sequential_list_has_async(&list) {
        return Err("shell parse error: background `&` inside a for/while/until/if body is not supported".to_string());
    }
    list.items.push(parser::SequentialListItem {
        is_async: false,
        ends_line: true,
        sequence: parser::Command::from(parser::SimpleCommand {
            env_vars: Vec::new(),
            args: vec![parser::Word::new_word(END_CMD)],
        })
        .into(),
    });
    let mut names = Vec::new();
    ident_names(src, &mut names);
    info.ctl_bodies.insert(src.to_string(), Arc::new(Prepared { list, names }));
    Ok(())
}

/// Called by the AST walk for `__fastsh_for|while|until|if`: prepares every piece (recursively
/// through nested constructs) and applies the same static checks as for a typed command.
pub(super) fn collect_control(
    name: &str,
    args: &[parser::Word],
    cwd: &Path,
    root: Option<&Path>,
    table: &RewriteTable,
    info: &mut AstWalkInfo,
) -> Result<(), String> {
    debug_assert!(is_control_name(name));
    let lit = |w: &parser::Word| {
        literal_word_text(w).ok_or_else(|| format!("{name}: internal arguments must be literal"))
    };
    let mut pieces: Vec<String> = Vec::new();
    match name {
        FOR_CMD => {
            let (Some(body), Some(var)) = (args.get(1), args.get(2)) else {
                return Err("shell parse error: malformed `for` (internal)".to_string());
            };
            pieces.push(lit(body)?);
            let var = lit(var)?;
            if !is_ident(&var) {
                return Err(format!("shell parse error: `{var}` is not a valid variable name"));
            }
            check_var_name(&var, info)?;
        }
        CASE_CMD => {
            if args.len() < 2 || !args.len().is_multiple_of(2) {
                return Err("shell parse error: malformed `case` (internal)".to_string());
            }
            for pair in args[2..].chunks(2) {
                check_case_pattern(&lit(&pair[0])?).map_err(|m| format!("shell parse error: {m}"))?;
                pieces.push(lit(&pair[1])?);
            }
        }
        WHILE_CMD | UNTIL_CMD => {
            if args.len() != 3 {
                return Err("shell parse error: malformed loop (internal)".to_string());
            }
            for w in &args[1..] {
                pieces.push(lit(w)?);
            }
        }
        _ => {
            if args.len() < 3 {
                return Err("shell parse error: malformed `if` (internal)".to_string());
            }
            for w in &args[1..] {
                pieces.push(lit(w)?);
            }
        }
    }
    // a loop is its own `break` / `continue` scope: groups around the loop do not count
    let saved_sub = if matches!(name, FOR_CMD | WHILE_CMD | UNTIL_CMD) { std::mem::take(&mut info.sub_depth) } else { info.sub_depth };
    info.ctl_depth += 1;
    if info.ctl_depth > MAX_CTL_DEPTH {
        return Err(format!("shell parse error: control-flow nesting exceeds the maximum depth ({MAX_CTL_DEPTH})"));
    }
    let before = info.sim_cwd.clone();
    let mut res = Ok(());
    for p in &pieces {
        res = prepare_piece(p, cwd, root, table, info);
        if res.is_err() {
            break;
        }
    }
    // A body repeats, so a `cd` in it changes where the next pass starts: fail closed by walking
    // again from an unknown cwd, which makes relative redirects under --root an error.
    if res.is_ok() && info.sim_cwd != before {
        info.sim_cwd = None;
        for p in &pieces {
            res = prepare_piece(p, cwd, root, table, info);
            if res.is_err() {
                break;
            }
        }
    }
    info.ctl_depth -= 1;
    info.sub_depth = saved_sub;
    res
}

/// Compiles the glob alternatives of one `case` pattern. Quoted parts and backslash escapes are
/// literal; `*`, `?` and `[...]` are globs; anything that would need expansion or extended globs
/// is refused.
fn compile_case_pattern(raw: &str) -> Result<Vec<glob::Pattern>, String> {
    let chars: Vec<char> = raw.chars().collect();
    let n = chars.len();
    let unsupported = |what: &str| format!("{what} in a `case` pattern is not supported");
    let mut alts: Vec<glob::Pattern> = Vec::new();
    let (mut cur, mut lit) = (String::new(), String::new());
    let mut i = 0;
    let finish = |cur: &mut String, lit: &mut String, alts: &mut Vec<glob::Pattern>| -> Result<(), String> {
        cur.push_str(&glob::Pattern::escape(lit));
        lit.clear();
        alts.push(glob::Pattern::new(cur).map_err(|e| format!("invalid `case` pattern `{raw}`: {e}"))?);
        cur.clear();
        Ok(())
    };
    while i < n {
        match chars[i] {
            '\\' => {
                i += 1;
                if let Some(&c) = chars.get(i) {
                    lit.push(c);
                }
                i += 1;
            }
            '\'' => {
                let end = chars[i + 1..].iter().position(|&c| c == '\'').ok_or("unterminated quote in a `case` pattern")? + i + 1;
                lit.extend(&chars[i + 1..end]);
                i = end + 1;
            }
            '"' => {
                i += 1;
                while i < n && chars[i] != '"' {
                    match chars[i] {
                        '$' | '`' => return Err(unsupported("variable or command expansion")),
                        '\\' if matches!(chars.get(i + 1), Some('"' | '\\' | '$' | '`')) => {
                            lit.push(chars[i + 1]);
                            i += 2;
                        }
                        c => {
                            lit.push(c);
                            i += 1;
                        }
                    }
                }
                i += 1;
            }
            '|' => {
                finish(&mut cur, &mut lit, &mut alts)?;
                i += 1;
            }
            '*' | '?' => {
                cur.push_str(&glob::Pattern::escape(&lit));
                lit.clear();
                cur.push(chars[i]);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                if matches!(chars.get(j), Some('!' | '^')) {
                    j += 1;
                }
                if chars.get(j) == Some(&']') {
                    j += 1;
                }
                while j < n && chars[j] != ']' {
                    j += 1;
                }
                if j >= n {
                    lit.push('[');
                    i += 1;
                    continue;
                }
                let body: String = chars[i + 1..j].iter().collect();
                if body.contains("[:") || body.contains("[.") || body.contains("[=") {
                    return Err(unsupported("a POSIX character class"));
                }
                cur.push_str(&glob::Pattern::escape(&lit));
                lit.clear();
                cur.push('[');
                match body.strip_prefix('^') {
                    Some(rest) => {
                        cur.push('!');
                        cur.push_str(rest);
                    }
                    None => cur.push_str(&body),
                }
                cur.push(']');
                i = j + 1;
            }
            '$' | '`' => return Err(unsupported("variable or command expansion")),
            '(' | ')' => return Err(unsupported("a parenthesis (extended glob)")),
            c => {
                lit.push(c);
                i += 1;
            }
        }
    }
    finish(&mut cur, &mut lit, &mut alts)?;
    Ok(alts)
}

pub(super) fn check_case_pattern(raw: &str) -> Result<(), String> {
    compile_case_pattern(raw).map(|_| ())
}

/// `break` / `continue` act on the enclosing loop through the shared slot, so inside a subshell,
/// a command substitution, a `{ }` group (a subshell here) or a pipeline stage they would end the
/// loop although bash would not: refuse instead of guessing.
pub(super) fn check_loop_ctl_context(name: &str, info: &AstWalkInfo) -> Result<(), String> {
    if info.sub_depth > 0 {
        return Err(format!(
            "shell parse error: `{name}` inside `( )`, `$( )`, a `{{ }}` group or a pipeline stage is not supported (it would not act on the loop as in bash); move it out of the group, e.g. `if cond; then {name}; fi`"
        ));
    }
    Ok(())
}

/// `read` variable names must be literal identifiers (and not collide with the environment).
pub(super) fn collect_read(args: &[parser::Word], info: &AstWalkInfo) -> Result<(), String> {
    for w in args.iter().skip(1) {
        let Some(t) = literal_word_text(w) else {
            return Err("read: variable names must be literal".to_string());
        };
        if t.starts_with('-') || t.is_empty() {
            continue;
        }
        if is_ident(&t) {
            check_var_name(&t, info)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Run-time slots
// ---------------------------------------------------------------------------------------------

struct Signal {
    cont: bool,
    levels: u32,
    state: ShellState,
}

struct Slot {
    is_loop: bool,
    parent: Option<u64>,
    captured: Option<ShellState>,
    signal: Option<Signal>,
}

thread_local! {
    static SLOTS: RefCell<HashMap<u64, Slot>> = RefCell::new(HashMap::new());
    static NEXT_SLOT: Cell<u64> = const { Cell::new(1) };
}

struct SlotGuard(u64);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        SLOTS.with(|s| s.borrow_mut().remove(&self.0));
    }
}

/// The slot of the construct whose nested list `state` belongs to.
fn current_slot(state: &ShellState) -> Option<u64> {
    let id = state.get_var(OsStr::new(CTL_VAR))?.to_str()?.parse::<u64>().ok()?;
    SLOTS.with(|s| s.borrow().contains_key(&id)).then_some(id)
}

fn slot_chain_len(mut id: Option<u64>) -> usize {
    SLOTS.with(|s| {
        let s = s.borrow();
        let mut n = 0;
        while let Some(i) = id {
            n += 1;
            id = s.get(&i).and_then(|sl| sl.parent);
        }
        n
    })
}

fn loops_in_chain(mut id: Option<u64>) -> u32 {
    SLOTS.with(|s| {
        let s = s.borrow();
        let mut n = 0;
        while let Some(i) = id {
            let Some(sl) = s.get(&i) else { break };
            n += u32::from(sl.is_loop);
            id = sl.parent;
        }
        n
    })
}

/// Opens a slot for a construct entered with `state`; returns the guard and the working state.
fn open_slot(state: &ShellState, is_loop: bool) -> Result<(SlotGuard, ShellState), String> {
    let parent = current_slot(state);
    if slot_chain_len(parent) >= MAX_CTL_DEPTH + 2 {
        return Err(format!("control-flow nesting exceeds the maximum depth ({MAX_CTL_DEPTH})"));
    }
    let id = NEXT_SLOT.with(|n| {
        let v = n.get();
        n.set(v + 1);
        v
    });
    SLOTS.with(|s| {
        s.borrow_mut().insert(id, Slot { is_loop, parent, captured: None, signal: None });
    });
    let mut st = state.clone();
    st.apply_change(&EnvChange::SetShellVar(OsString::from(CTL_VAR), OsString::from(id.to_string())));
    Ok((SlotGuard(id), st))
}

/// Hands a signal to the parent construct and stops the current nested list.
fn pass_up(entry: &ShellState, sig: Signal) -> ExecuteResult {
    if let Some(pid) = current_slot(entry) {
        SLOTS.with(|s| {
            if let Some(sl) = s.borrow_mut().get_mut(&pid) {
                sl.signal = Some(sig);
            }
        });
    }
    ExecuteResult::Exit(0, Vec::new())
}

/// Drives the nested runs of one construct: owns the construct's slot id, its working state
/// (`cur`, which keeps the original kill signal) and the pipes the pieces run on.
struct Runner<'a> {
    ctx: &'a ExecCtx,
    id: u64,
    io: (ShellPipeReader, ShellPipeWriter, ShellPipeWriter),
    names: Vec<String>,
    cur: ShellState,
    steps: u32,
}

enum Step {
    Done(i32),
    Sig(Signal),
}

/// What a loop does with a signal that reached it.
enum Act {
    Next,
    Stop,
    Up(Signal),
}

impl Runner<'_> {
    /// Brings `captured` (the final state of a nested run) into `cur`. A nested run gets a child
    /// kill signal (its final status may raise SIGTERM on it), so its state is never reused
    /// directly: only the differences are applied to `cur`.
    fn absorb(&mut self, captured: &ShellState) {
        let changes = diff_state(&self.cur, captured, &self.names);
        self.cur.apply_changes(&changes);
    }

    fn set_status(&mut self, code: i32) {
        self.cur.apply_env_var(OsStr::new("?"), OsStr::new(&code.to_string()));
    }

    /// Runs one prepared piece. `cond` pieces are exempt from `set -e`. `Err` carries the result
    /// the whole construct must return (`exit`, abort).
    async fn step(&mut self, prep: &Prepared, cond: bool) -> Result<Step, ExecuteResult> {
        if let Some(r) = aborted(self.ctx, &self.cur) {
            return Err(r);
        }
        tokio::task::yield_now().await;
        // Every child signal stays registered (as a dead `Weak`) with its parent until the parent
        // next sends something; a non-abort signal between steps lets it drop them.
        self.steps = self.steps.wrapping_add(1);
        if self.steps.is_multiple_of(128) {
            self.cur.kill_signal().send(SignalKind::Other(0));
        }
        let mut st = self.cur.with_child_signal();
        let errexit = cond && st.shell_options().contains(ShellOptions::ERREXIT);
        if errexit {
            st.set_shell_option(ShellOptions::ERREXIT, false);
        }
        let (stdin, stdout, stderr) = (self.io.0.clone(), self.io.1.clone(), self.io.2.clone());
        let code = execute_with_pipes(prep.list.clone(), st, stdin, stdout, stderr).await;
        let (signal, captured) = SLOTS.with(|s| {
            s.borrow_mut()
                .get_mut(&self.id)
                .map_or((None, None), |sl| (sl.signal.take(), sl.captured.take()))
        });
        if let Some(sig) = signal {
            return Ok(Step::Sig(sig));
        }
        let Some(captured) = captured else {
            return Err(ExecuteResult::Exit(code, Vec::new()));
        };
        self.absorb(&captured);
        if errexit {
            self.cur.set_shell_option(ShellOptions::ERREXIT, true);
        }
        self.set_status(code);
        Ok(Step::Done(code))
    }

    /// A signal reached a loop: `break`/`continue` of this loop, or one meant for an outer loop.
    fn loop_signal(&mut self, sig: Signal) -> Act {
        if sig.levels > 1 {
            return Act::Up(Signal { levels: sig.levels - 1, ..sig });
        }
        self.absorb(&sig.state);
        self.set_status(0);
        if sig.cont {
            Act::Next
        } else {
            Act::Stop
        }
    }

    fn finish(&self, entry: &ShellState, code: i32) -> ExecuteResult {
        ExecuteResult::Continue(code, diff_state(entry, &self.cur, &self.names), Vec::new())
    }
}

/// Changes that turn `entry` into `cur`: cwd, options, every environment variable and the
/// candidate shell variables (`names`, upper-cased identifiers that occur in the construct).
fn diff_state(entry: &ShellState, cur: &ShellState, names: &[String]) -> Vec<EnvChange> {
    let skip = |k: &OsStr| k == "?" || k == "PWD" || k == CTL_VAR;
    let mut ch = Vec::new();
    if entry.cwd() != cur.cwd() {
        ch.push(EnvChange::Cd(cur.cwd().clone()));
    }
    let (ee, ce) = (entry.env_vars(), cur.env_vars());
    for (k, v) in ce {
        if !skip(k) && ee.get(k) != Some(v) {
            ch.push(EnvChange::SetEnvVar(k.clone(), v.clone()));
        }
    }
    for k in ee.keys() {
        if !skip(k) && !ce.contains_key(k) {
            ch.push(EnvChange::UnsetVar(k.clone()));
        }
    }
    for n in names {
        let key = OsStr::new(n);
        if skip(key) || ce.contains_key(key) {
            continue;
        }
        let (old, new) = (entry.get_var(key), cur.get_var(key));
        if old != new {
            ch.push(match new {
                Some(v) => EnvChange::SetShellVar(OsString::from(n), v.clone()),
                None => EnvChange::UnsetVar(OsString::from(n)),
            });
        }
    }
    for flag in [
        ShellOptions::NULLGLOB,
        ShellOptions::FAILGLOB,
        ShellOptions::PIPEFAIL,
        ShellOptions::GLOBSTAR,
        ShellOptions::ERREXIT,
    ] {
        let now = cur.shell_options().contains(flag);
        if entry.shell_options().contains(flag) != now {
            ch.push(EnvChange::SetOption(flag, now));
        }
    }
    ch
}

fn aborted(ctx: &ExecCtx, st: &ShellState) -> Option<ExecuteResult> {
    if ctx.stats.abort_flag.load(Ordering::Acquire) || st.kill_signal().aborted_code().is_some() {
        return Some(ExecuteResult::Exit(st.kill_signal().aborted_code().unwrap_or(124), Vec::new()));
    }
    None
}

async fn fail(stdout: ShellPipeWriter, stderr: ShellPipeWriter, msg: String, code: i32) -> ExecuteResult {
    write_pipes_async(stdout, stderr, Vec::new(), format!("{msg}\n").into_bytes()).await;
    ExecuteResult::from_exit_code(code)
}

fn lookup(bodies: &Bodies, src: &OsStr) -> Option<Arc<Prepared>> {
    bodies.get(src.to_string_lossy().as_ref()).cloned()
}

fn merge_names(preps: &[&Prepared]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for p in preps {
        for n in &p.names {
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
    }
    names
}

macro_rules! step {
    ($runner:expr, $prep:expr, $cond:expr) => {
        match $runner.step($prep, $cond).await {
            Ok(s) => s,
            Err(r) => return r,
        }
    };
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

pub(super) struct ForCommand {
    pub ctx: ExecCtx,
    pub bodies: Rc<Bodies>,
}

impl ShellCommand for ForCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let (ctx, bodies) = (self.ctx.clone(), self.bodies.clone());
        async move {
            let ShellCommandContext { args, state, stdin, stdout, stderr, .. } = context;
            let (Some(body), Some(var)) = (args.first(), args.get(1)) else {
                return fail(stdout, stderr, "for: internal usage error".into(), 2).await;
            };
            let var = var.to_string_lossy().into_owned();
            let Some(prep) = lookup(&bodies, body).filter(|_| is_ident(&var)) else {
                return fail(stdout, stderr, "for: unprepared body (internal built-in used outside a parsed `for`)".into(), 2).await;
            };
            let (guard, cur) = match open_slot(&state, true) {
                Ok(v) => v,
                Err(m) => return fail(stdout, stderr, format!("for: {m}"), 2).await,
            };
            let upper = var.to_ascii_uppercase();
            let mut names = prep.names.clone();
            names.push(upper.clone());
            let var_key = OsString::from(upper);
            let mut rn = Runner { ctx: &ctx, id: guard.0, io: (stdin, stdout, stderr), names, cur, steps: 0 };
            let mut code = 0;
            for w in &args[2..] {
                rn.cur.apply_change(&EnvChange::SetShellVar(var_key.clone(), w.clone()));
                match step!(rn, &prep, false) {
                    Step::Done(c) => code = c,
                    Step::Sig(sig) => {
                        code = 0;
                        match rn.loop_signal(sig) {
                            Act::Next => {}
                            Act::Stop => break,
                            Act::Up(sig) => return pass_up(&state, sig),
                        }
                    }
                }
            }
            rn.finish(&state, code)
        }
        .boxed_local()
    }
}

pub(super) struct WhileCommand {
    pub ctx: ExecCtx,
    pub bodies: Rc<Bodies>,
    pub until: bool,
}

impl ShellCommand for WhileCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let (ctx, bodies, until) = (self.ctx.clone(), self.bodies.clone(), self.until);
        async move {
            let ShellCommandContext { args, state, stdin, stdout, stderr, .. } = context;
            let (Some(cond), Some(body)) = (args.first(), args.get(1)) else {
                return fail(stdout, stderr, "while: internal usage error".into(), 2).await;
            };
            let (Some(cond), Some(body)) = (lookup(&bodies, cond), lookup(&bodies, body)) else {
                return fail(stdout, stderr, "while: unprepared body (internal built-in used outside a parsed loop)".into(), 2).await;
            };
            let (guard, cur) = match open_slot(&state, true) {
                Ok(v) => v,
                Err(m) => return fail(stdout, stderr, format!("while: {m}"), 2).await,
            };
            let names = merge_names(&[&cond, &body]);
            let mut rn = Runner { ctx: &ctx, id: guard.0, io: (stdin, stdout, stderr), names, cur, steps: 0 };
            let mut code = 0;
            loop {
                let status = match step!(rn, &cond, true) {
                    Step::Done(c) => c,
                    Step::Sig(sig) => {
                        code = 0;
                        match rn.loop_signal(sig) {
                            Act::Next => continue,
                            Act::Stop => break,
                            Act::Up(sig) => return pass_up(&state, sig),
                        }
                    }
                };
                if (status == 0) == until {
                    break;
                }
                match step!(rn, &body, false) {
                    Step::Done(c) => code = c,
                    Step::Sig(sig) => {
                        code = 0;
                        match rn.loop_signal(sig) {
                            Act::Next => {}
                            Act::Stop => break,
                            Act::Up(sig) => return pass_up(&state, sig),
                        }
                    }
                }
            }
            rn.finish(&state, code)
        }
        .boxed_local()
    }
}

pub(super) struct IfCommand {
    pub ctx: ExecCtx,
    pub bodies: Rc<Bodies>,
}

impl ShellCommand for IfCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let (ctx, bodies) = (self.ctx.clone(), self.bodies.clone());
        async move {
            let ShellCommandContext { args, state, stdin, stdout, stderr, .. } = context;
            let mut preps = Vec::with_capacity(args.len());
            for a in &args {
                match lookup(&bodies, a) {
                    Some(p) => preps.push(p),
                    None => {
                        return fail(stdout, stderr, "if: unprepared body (internal built-in used outside a parsed `if`)".into(), 2).await;
                    }
                }
            }
            if preps.len() < 2 {
                return fail(stdout, stderr, "if: internal usage error".into(), 2).await;
            }
            let (guard, cur) = match open_slot(&state, false) {
                Ok(v) => v,
                Err(m) => return fail(stdout, stderr, format!("if: {m}"), 2).await,
            };
            let names = merge_names(&preps.iter().map(|p| &**p).collect::<Vec<_>>());
            let mut rn = Runner { ctx: &ctx, id: guard.0, io: (stdin, stdout, stderr), names, cur, steps: 0 };
            let mut chosen: Option<&Arc<Prepared>> = None;
            for k in 0..preps.len() / 2 {
                match step!(rn, &preps[2 * k], true) {
                    Step::Done(0) => {
                        chosen = Some(&preps[2 * k + 1]);
                        break;
                    }
                    Step::Done(_) => {}
                    Step::Sig(sig) => return pass_up(&state, sig),
                }
            }
            if chosen.is_none() && preps.len() % 2 == 1 {
                chosen = preps.last();
            }
            let mut code = 0;
            if let Some(body) = chosen {
                match step!(rn, body, false) {
                    Step::Done(c) => code = c,
                    Step::Sig(sig) => return pass_up(&state, sig),
                }
            }
            rn.finish(&state, code)
        }
        .boxed_local()
    }
}

pub(super) struct CaseCommand {
    pub ctx: ExecCtx,
    pub bodies: Rc<Bodies>,
}

impl ShellCommand for CaseCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let (ctx, bodies) = (self.ctx.clone(), self.bodies.clone());
        async move {
            let ShellCommandContext { args, state, stdin, stdout, stderr, .. } = context;
            if args.is_empty() || args.len().is_multiple_of(2) {
                return fail(stdout, stderr, "case: internal usage error".into(), 2).await;
            }
            let word = args[0].to_string_lossy().into_owned();
            let opts = glob::MatchOptions { case_sensitive: true, require_literal_separator: false, require_literal_leading_dot: false };
            let mut preps: Vec<Arc<Prepared>> = Vec::new();
            let mut chosen: Option<usize> = None;
            for (k, pair) in args[1..].chunks(2).enumerate() {
                let pats = compile_case_pattern(&pair[0].to_string_lossy());
                let (Ok(pats), Some(prep)) = (pats, lookup(&bodies, &pair[1])) else {
                    return fail(stdout, stderr, "case: unprepared clause (internal built-in used outside a parsed `case`)".into(), 2).await;
                };
                if chosen.is_none() && pats.iter().any(|p| p.matches_with(&word, opts)) {
                    chosen = Some(k);
                }
                preps.push(prep);
            }
            let (guard, cur) = match open_slot(&state, false) {
                Ok(v) => v,
                Err(m) => return fail(stdout, stderr, format!("case: {m}"), 2).await,
            };
            let names = merge_names(&preps.iter().map(|p| &**p).collect::<Vec<_>>());
            let mut rn = Runner { ctx: &ctx, id: guard.0, io: (stdin, stdout, stderr), names, cur, steps: 0 };
            let mut code = 0;
            if let Some(k) = chosen {
                match step!(rn, &preps[k], false) {
                    Step::Done(c) => code = c,
                    Step::Sig(sig) => return pass_up(&state, sig),
                }
            }
            rn.finish(&state, code)
        }
        .boxed_local()
    }
}

/// Hidden trailer of every prepared piece: records the nested list's final state.
pub(super) struct CtlEndCommand;

impl ShellCommand for CtlEndCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        let prev = context
            .state
            .get_var(OsStr::new("?"))
            .and_then(|v| v.to_str())
            .and_then(|s| s.parse::<i32>().ok())
            .unwrap_or(0);
        if let Some(id) = current_slot(&context.state) {
            SLOTS.with(|s| {
                if let Some(sl) = s.borrow_mut().get_mut(&id) {
                    sl.captured = Some(context.state.clone());
                }
            });
        }
        Box::pin(futures::future::ready(ExecuteResult::from_exit_code(prev)))
    }
}

pub(super) struct BreakCommand {
    pub ctx: ExecCtx,
    pub cont: bool,
}

impl ShellCommand for BreakCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        let name = if self.cont { "continue" } else { "break" };
        let cont = self.cont;
        async move {
            let ShellCommandContext { args, state, stdout, stderr, .. } = context;
            let levels = match args.len() {
                0 => 1,
                1 => match args[0].to_string_lossy().parse::<u32>() {
                    Ok(n) if n >= 1 => n,
                    Ok(_) => return fail(stdout, stderr, format!("{name}: loop count out of range"), 1).await,
                    Err(_) => return fail(stdout, stderr, format!("{name}: numeric argument required"), 1).await,
                },
                _ => return fail(stdout, stderr, format!("{name}: too many arguments"), 1).await,
            };
            let id = current_slot(&state);
            let loops = loops_in_chain(id);
            let Some(id) = id.filter(|_| loops > 0) else {
                return fail(stdout, stderr, format!("{name}: only meaningful in a `for', `while', or `until' loop"), 1).await;
            };
            SLOTS.with(|s| {
                if let Some(sl) = s.borrow_mut().get_mut(&id) {
                    sl.signal = Some(Signal { cont, levels: levels.min(loops), state: state.clone() });
                }
            });
            ExecuteResult::Exit(0, Vec::new())
        }
        .boxed_local()
    }
}

// ---------------------------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------------------------

pub(super) struct ReadCommand {
    pub ctx: ExecCtx,
}

/// Reads one line without consuming more than the line from `stdin`: byte-wise from a pipe,
/// chunk-wise (then seeking back) from a seekable file. Returns the bytes and whether a newline
/// ended it.
fn read_line_raw(stdin: &mut ShellPipeReader) -> std::io::Result<(Vec<u8>, bool)> {
    let mut line = Vec::new();
    if let ShellPipeReader::StdFile(f) = stdin {
        if f.stream_position().is_ok() {
            let mut buf = [0u8; 4096];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    return Ok((line, false));
                }
                if let Some(p) = memchr::memchr(b'\n', &buf[..n]) {
                    line.extend_from_slice(&buf[..p]);
                    let extra = n - p - 1;
                    if extra > 0 {
                        f.seek(SeekFrom::Current(-(extra as i64)))?;
                    }
                    return Ok((line, true));
                }
                line.extend_from_slice(&buf[..n]);
            }
        }
    }
    let mut one = [0u8; 1];
    loop {
        let n = match stdin {
            ShellPipeReader::OsPipe(p) => p.read(&mut one)?,
            ShellPipeReader::StdFile(f) => f.read(&mut one)?,
        };
        if n == 0 {
            return Ok((line, false));
        }
        if one[0] == b'\n' {
            return Ok((line, true));
        }
        line.push(one[0]);
    }
}

/// One logical line: without `-r` a backslash escapes the next character and joins lines.
/// Returns characters with an "escaped" flag, and whether the line ended with a newline.
fn read_logical_line(stdin: &mut ShellPipeReader, raw: bool) -> std::io::Result<(Vec<(char, bool)>, bool)> {
    let mut out: Vec<(char, bool)> = Vec::new();
    loop {
        let (bytes, nl) = read_line_raw(stdin)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if raw {
            out.extend(text.chars().map(|c| (c, false)));
            return Ok((out, nl));
        }
        let mut chars = text.chars().peekable();
        let mut continued = false;
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some(n) => out.push((n, true)),
                    None => continued = nl,
                }
            } else {
                out.push((c, false));
            }
        }
        if !continued {
            return Ok((out, nl));
        }
    }
}

/// Splits per `IFS` into `n` fields (the last one takes the remainder), as bash `read` does.
fn split_fields(chars: &[(char, bool)], ifs: &str, n: usize) -> Vec<String> {
    let is_ws = |c: char| ifs.contains(c) && matches!(c, ' ' | '\t' | '\n');
    let is_other = |c: char| ifs.contains(c) && !matches!(c, ' ' | '\t' | '\n');
    let delim = |&(c, esc): &(char, bool)| !esc && ifs.contains(c);
    let s = |from: usize, to: usize| chars[from..to].iter().map(|(c, _)| *c).collect::<String>();
    let mut fields = Vec::new();
    let len = chars.len();
    let mut pos = 0;
    if !ifs.is_empty() {
        while pos < len && !chars[pos].1 && is_ws(chars[pos].0) {
            pos += 1;
        }
    }
    while fields.len() + 1 < n && pos < len {
        let start = pos;
        while pos < len && !delim(&chars[pos]) {
            pos += 1;
        }
        fields.push(s(start, pos));
        if pos < len {
            // consume the delimiter: IFS whitespace run, one non-whitespace delimiter, whitespace run
            while pos < len && !chars[pos].1 && is_ws(chars[pos].0) {
                pos += 1;
            }
            if pos < len && !chars[pos].1 && is_other(chars[pos].0) {
                pos += 1;
                while pos < len && !chars[pos].1 && is_ws(chars[pos].0) {
                    pos += 1;
                }
            }
        }
    }
    let mut end = len;
    if !ifs.is_empty() {
        while end > pos && !chars[end - 1].1 && is_ws(chars[end - 1].0) {
            end -= 1;
        }
    }
    if fields.len() < n {
        fields.push(s(pos.min(end), end));
    }
    while fields.len() < n {
        fields.push(String::new());
    }
    fields
}

impl ShellCommand for ReadCommand {
    fn execute(&self, context: ShellCommandContext) -> LocalBoxFuture<'static, ExecuteResult> {
        self.ctx.stats.used_builtin.store(true, Ordering::Relaxed);
        async move {
            let ShellCommandContext { args, state, mut stdin, stdout, stderr, .. } = context;
            let mut raw = false;
            let mut names: Vec<String> = Vec::new();
            let mut i = 0;
            let mut opts_done = false;
            while i < args.len() {
                let a = args[i].to_string_lossy().into_owned();
                if !opts_done && a == "--" {
                    opts_done = true;
                } else if !opts_done && a == "-r" {
                    raw = true;
                } else if !opts_done && a == "-s" {
                } else if !opts_done && a == "-p" {
                    i += 1;
                } else if !opts_done && a.starts_with('-') && a.len() > 1 {
                    let msg = format!("read: option `{a}` is not supported (supported: -r, -s, -p PROMPT)");
                    return fail(stdout, stderr, msg, 2).await;
                } else if is_ident(&a) {
                    names.push(a);
                } else {
                    return fail(stdout, stderr, format!("read: `{a}': not a valid identifier"), 1).await;
                }
                i += 1;
            }
            let ifs = state.get_var(OsStr::new("IFS")).map(|v| v.to_string_lossy().into_owned());
            let res = tokio::task::spawn_blocking(move || read_logical_line(&mut stdin, raw)).await;
            let (chars, nl) = match res {
                Ok(Ok(v)) => v,
                _ => return fail(stdout, stderr, "read: read error".into(), 1).await,
            };
            let ifs = ifs.unwrap_or_else(|| " \t\n".to_string());
            let mut changes = Vec::new();
            if names.is_empty() {
                let reply: String = chars.iter().map(|(c, _)| *c).collect();
                changes.push(EnvChange::SetShellVar(OsString::from("REPLY"), OsString::from(reply)));
            } else {
                let vals = split_fields(&chars, &ifs, names.len());
                for (n, v) in names.iter().zip(vals) {
                    changes.push(EnvChange::SetShellVar(OsString::from(n.to_ascii_uppercase()), OsString::from(v)));
                }
            }
            ExecuteResult::Continue(if nl { 0 } else { 1 }, changes, Vec::new())
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(line: &str, ifs: &str, n: usize) -> Vec<String> {
        let chars: Vec<(char, bool)> = line.chars().map(|c| (c, false)).collect();
        split_fields(&chars, ifs, n)
    }

    #[test]
    fn read_splits_like_bash() {
        let d = " \t\n";
        assert_eq!(fields("a b c", d, 2), ["a", "b c"]);
        assert_eq!(fields("  a   b  ", d, 2), ["a", "b"]);
        assert_eq!(fields("  hi  ", d, 1), ["hi"]);
        assert_eq!(fields("a", d, 3), ["a", "", ""]);
        assert_eq!(fields("", d, 2), ["", ""]);
        assert_eq!(fields("a::b", ":", 3), ["a", "", "b"]);
        assert_eq!(fields("  x y ", "", 1), ["  x y "]);
        assert_eq!(fields("k=v=w", "=", 2), ["k", "v=w"]);
    }

    #[test]
    fn identifiers_are_collected_upper_case_without_duplicates() {
        let mut v = Vec::new();
        ident_names("i=$((i+1)); echo $i read -r line", &mut v);
        assert_eq!(v, ["I", "ECHO", "READ", "R", "LINE"]);
    }
}
