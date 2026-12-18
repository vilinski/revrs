//! The machinery every executor shares: start, idle and hard watchdogs, the verbatim tee and
//! process-group teardown.

use super::Opts;
use crate::util::Cancel;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Bounds one stream line. A result event carrying structured output runs well past 64k, and a line
/// with no end must not grow without limit.
const MAX_LINE_BYTES: usize = 8 << 20;
/// How long a process group gets between SIGTERM and SIGKILL. A normal exit never pays it.
const KILL_GRACE: Duration = Duration::from_millis(200);
const WATCH_INTERVAL: Duration = Duration::from_millis(100);
const HOLD_INTERVAL: Duration = Duration::from_millis(20);

const STOP_IDLE: u8 = 1;
const STOP_HARD: u8 = 2;
const STOP_CANCEL: u8 = 3;

/// The run's liveness clock. Anything that proves the process is alive touches it: a stdout read, a
/// stderr line, or — for codex, which writes to neither for minutes — its rollout file advancing.
#[derive(Clone)]
pub struct Live {
    start: Instant,
    last_ms: Arc<AtomicU64>,
}

impl Default for Live {
    fn default() -> Self {
        Self { start: Instant::now(), last_ms: Arc::new(AtomicU64::new(0)) }
    }
}

impl Live {
    pub fn touch(&self) {
        self.last_ms.store(self.start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    fn idle_for(&self) -> Duration {
        self.start.elapsed().saturating_sub(Duration::from_millis(self.last_ms.load(Ordering::Relaxed)))
    }
}

/// The per-run wiring beyond the executor's own options.
pub struct Spec<'a> {
    pub bin: &'a str,
    pub argv: Vec<String>,
    /// Appended to the scrubbed environment, for a CLI whose per-run settings travel there.
    pub env: Vec<(String, String)>,
    pub stdin: String,
    /// Keeps stdin open after `stdin` was written until the flag is set, for a process that stops at its
    /// end before it has answered. `None` closes it at once.
    pub hold_stdin: Option<&'a AtomicBool>,
    pub cancel: &'a Cancel,
    pub tee: Option<Box<dyn Write + Send>>,
    /// The verbatim stderr, line by line as it arrives. Separate from `tee`: stdout comes in chunks that
    /// do not end on a line, so a stderr line written between two of them would split the answer.
    pub tee_err: Option<Box<dyn Write + Send>>,
}

#[derive(Debug, Default)]
pub struct Outcome {
    pub raw: String,
    pub exit_code: i32,
    pub idle_timed_out: bool,
}

/// The binary to start for an executor: `REVRS_<NAME>_BIN` when set, else the name on PATH. The
/// override is how a wrapper that adds `--settings` is slotted in, and how tests avoid a real model.
pub fn binary(name: &str) -> String {
    std::env::var(format!("REVRS_{}_BIN", name.to_uppercase())).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| name.into())
}

/// The file a start of `command` in `workdir` finds: a path as it is, a bare name over PATH.
pub fn locate(command: &str, workdir: &Path) -> Option<PathBuf> {
    let executable = |file: &PathBuf| std::fs::metadata(file).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if command.contains('/') {
        return Some(workdir.join(command)).filter(executable);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).map(|dir| workdir.join(dir).join(command)).find(executable)
}

/// Runs one supervised process to completion. `on_stdout` sees every chunk after it was teed;
/// `on_stderr` sees every stderr line. Stderr is always drained: an unread pipe fills and blocks the child.
///
/// Returns `Err` when the process could not start, the run was canceled, the hard timeout fired or the
/// tee failed. An idle timeout and a non-zero exit come back on the outcome instead.
pub fn run(
    opts: &Opts,
    mut spec: Spec<'_>,
    live: &Live,
    on_stdout: &mut dyn FnMut(&[u8]),
    on_stderr: &(dyn Fn(&str) + Sync),
) -> Result<Outcome, String> {
    let bin = binary(spec.bin);
    let mut cmd = Command::new(&bin);
    cmd.args(&spec.argv).current_dir(&opts.workdir).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    scrub(&mut cmd, opts.preserve_api_key);
    cmd.env(GIT_PARAMETERS, no_git_hooks(std::env::var(GIT_PARAMETERS).ok().as_deref()));
    cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
    // SAFETY: setsid is async-signal-safe and touches no memory. A new session rather than a new
    // group: a descendant touching terminal I/O would otherwise stop the whole group with SIGTTIN.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("start {bin}: {e}"))?;
    let pgid = child.id() as i32;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    let done = AtomicBool::new(false);
    let killed = AtomicBool::new(false);
    let stop = AtomicU8::new(0);
    let started = Instant::now();
    live.touch();
    let prompt = std::mem::take(&mut spec.stdin);
    let mut out_tee = Tee { w: spec.tee.take(), what: "raw output", err: None };
    let mut err_tee = Tee { w: spec.tee_err.take(), what: "stderr", err: None };
    let mut raw: Vec<u8> = Vec::new();

    let (status, err_tee_err) = std::thread::scope(|s| {
        // the prompt is written from its own thread: one longer than the pipe buffer would otherwise
        // block here while the child blocks writing output nobody is reading yet
        s.spawn(|| {
            if let Some(mut w) = stdin.take() {
                let _ = w.write_all(prompt.as_bytes());
                while spec.hold_stdin.is_some_and(|answered| !answered.load(Ordering::SeqCst)) && !done.load(Ordering::SeqCst) {
                    std::thread::sleep(HOLD_INTERVAL);
                }
            }
        });
        let err_reader = s.spawn(move || {
            let mut r = BufReader::new(stderr);
            let mut line = Vec::new();
            loop {
                line.clear();
                match (&mut r).take(MAX_LINE_BYTES as u64).read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        live.touch();
                        err_tee.write(&line);
                        on_stderr(String::from_utf8_lossy(&line).trim_end_matches(['\n', '\r']));
                    }
                }
            }
            err_tee.finish()
        });
        s.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                let why = if spec.cancel.is_set() {
                    STOP_CANCEL
                } else if !opts.hard_timeout.is_zero() && started.elapsed() >= opts.hard_timeout {
                    STOP_HARD
                } else if !opts.idle_timeout.is_zero() && live.idle_for() >= opts.idle_timeout {
                    STOP_IDLE
                } else {
                    std::thread::sleep(WATCH_INTERVAL);
                    continue;
                };
                stop.store(why, Ordering::SeqCst);
                kill_group(pgid, &killed);
                break;
            }
        });

        let mut buf = vec![0u8; 32 << 10];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    out_tee.write(&buf[..n]);
                    raw.extend_from_slice(&buf[..n]);
                    live.touch();
                    on_stdout(&buf[..n]);
                }
            }
        }
        let status = child.wait();
        done.store(true, Ordering::SeqCst);
        // killed even on a normal exit: that is what reaps the subagents and MCP servers a model CLI
        // leaves behind, and what closes a stderr pipe one of them still holds
        kill_group(pgid, &killed);
        // the group is gone, so whatever still held the stderr pipe has let go of it
        let err_tee_err = err_reader.join().unwrap_or_else(|_| Some("stderr reader panicked".into()));
        (status, err_tee_err)
    });

    let tee_err = out_tee.finish();
    let out = Outcome {
        raw: String::from_utf8_lossy(&raw).into_owned(),
        exit_code: status.ok().and_then(|s| s.code()).unwrap_or(-1),
        idle_timed_out: stop.load(Ordering::SeqCst) == STOP_IDLE,
    };
    match stop.load(Ordering::SeqCst) {
        STOP_CANCEL => Err(format!("{} run stopped: {}", spec.bin, spec.cancel.cause())),
        STOP_HARD => Err(format!("{} run stopped: hard timeout", spec.bin)),
        _ => match tee_err.or(err_tee_err) {
            Some(e) => Err(e),
            None => Ok(out),
        },
    }
}

/// A verbatim copy of one output stream. A failed write does not stop the run it copies; the first error
/// is kept and fails the run once the process is done.
struct Tee {
    w: Option<Box<dyn Write + Send>>,
    what: &'static str,
    err: Option<String>,
}

impl Tee {
    fn write(&mut self, bytes: &[u8]) {
        if let (Some(w), None) = (self.w.as_mut(), &self.err) {
            if let Err(e) = w.write_all(bytes) {
                self.err = Some(format!("tee {}: {e}", self.what));
            }
        }
    }

    fn finish(mut self) -> Option<String> {
        if let (Some(w), None) = (self.w.as_mut(), &self.err) {
            if let Err(e) = w.flush() {
                self.err = Some(format!("flush {}: {e}", self.what));
            }
        }
        self.err
    }
}

/// Drops the variables that break or misroute a child model CLI. CLAUDECODE always goes: revrs normally
/// runs inside a coding session and the child refuses to start as a nested one.
fn scrub(cmd: &mut Command, preserve_api_key: bool) {
    cmd.env_remove("CLAUDECODE");
    if !preserve_api_key {
        cmd.env_remove("ANTHROPIC_API_KEY");
    }
}

/// What `git -c` hands to the git commands it starts, and they to theirs.
const GIT_PARAMETERS: &str = "GIT_CONFIG_PARAMETERS";

/// A reviewer's git commands must not run the hooks of the checkout: with a relative `core.hooksPath`,
/// git takes them from the reviewed tree. Not `GIT_CONFIG_COUNT`: codex drops every variable whose
/// name holds `KEY` from the commands it starts, and git refuses a count without its keys. The entry is in the
/// one-quote form: git before 2.31 reads only that form, and later git still reads it.
fn no_git_hooks(given: Option<&str>) -> String {
    let off = "'core.hooksPath=/dev/null'";
    match given.map(str::trim) {
        Some(g) if !g.is_empty() => format!("{g} {off}"),
        _ => off.into(),
    }
}

/// Signals the whole group, not just the direct child. A group that is already gone needs no grace
/// delay, and every normal exit takes that path.
fn kill_group(pgid: i32, killed: &AtomicBool) {
    if killed.swap(true, Ordering::SeqCst) {
        return;
    }
    // SAFETY: plain signal delivery to a process group this process started.
    unsafe {
        if libc::kill(-pgid, libc::SIGTERM) != 0 {
            return;
        }
        std::thread::sleep(KILL_GRACE);
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Splits a chunked byte stream into lines. A partial last line is held until its newline arrives, or
/// until `finish` flushes it: a truncated stream must still surface what it carried.
#[derive(Default)]
pub struct Lines {
    buf: Vec<u8>,
}

impl Lines {
    pub fn feed(&mut self, chunk: &[u8], f: &mut dyn FnMut(&str)) {
        self.buf.extend_from_slice(chunk);
        let mut start = 0;
        while let Some(i) = self.buf[start..].iter().position(|b| *b == b'\n') {
            f(String::from_utf8_lossy(&self.buf[start..start + i]).trim_end_matches('\r'));
            start += i + 1;
        }
        self.buf.drain(..start);
        if self.buf.len() > MAX_LINE_BYTES {
            self.buf.clear();
        }
    }

    pub fn finish(&mut self, f: &mut dyn FnMut(&str)) {
        if !self.buf.is_empty() {
            f(String::from_utf8_lossy(&self.buf).trim_end_matches('\r'));
            self.buf.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn opts(idle_ms: u64, hard_ms: u64) -> Opts {
        Opts {
            idle_timeout: Duration::from_millis(idle_ms),
            hard_timeout: Duration::from_millis(hard_ms),
            codex_sandbox: String::new(),
            workdir: PathBuf::from("/"),
            preserve_api_key: false,
            narrate: false,
        }
    }

    fn sh<'a>(script: &str, stdin: &str, cancel: &'a Cancel) -> Spec<'a> {
        Spec {
            bin: "sh",
            argv: vec!["-c".into(), script.into()],
            env: vec![],
            stdin: stdin.into(),
            hold_stdin: None,
            cancel,
            tee: None,
            tee_err: None,
        }
    }

    #[test]
    fn lines_hold_a_partial_tail() {
        let mut got = Vec::new();
        let mut l = Lines::default();
        l.feed(b"a\nb", &mut |s| got.push(s.to_string()));
        l.feed(b"c\r\nd", &mut |s| got.push(s.to_string()));
        assert_eq!(got, vec!["a", "bc"]);
        l.finish(&mut |s| got.push(s.to_string()));
        assert_eq!(got.last().unwrap(), "d");
    }

    #[test]
    fn echoes_stdin_and_reports_exit_and_stderr() {
        let cancel = Cancel::new();
        let errs = Mutex::new(Vec::new());
        let mut out = Vec::new();
        let big = "x".repeat(200_000); // longer than a pipe buffer
        let res =
            run(&opts(0, 0), sh("cat; echo oops >&2; exit 3", &big, &cancel), &Live::default(), &mut |c| out.extend_from_slice(c), &|l| {
                errs.lock().unwrap().push(l.to_string())
            })
            .unwrap();
        assert_eq!(res.exit_code, 3);
        assert_eq!(res.raw.len(), 200_000);
        assert_eq!(out.len(), 200_000);
        assert_eq!(*errs.lock().unwrap(), vec!["oops"]);
        assert!(!res.idle_timed_out);
    }

    #[test]
    fn held_stdin_stays_open_until_the_answer() {
        let cancel = Cancel::new();
        let answered = AtomicBool::new(false);
        // the second read ends only when stdin closes, so "closed" must wait for the flag
        let mut spec = sh("read line; echo answer; read rest; echo closed", "ask\n", &cancel);
        spec.hold_stdin = Some(&answered);
        let t = Instant::now();
        let mut early = false;
        let out = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(300));
                answered.store(true, Ordering::SeqCst);
            });
            let mut seen = |chunk: &[u8]| early |= chunk.ends_with(b"closed\n") && !answered.load(Ordering::SeqCst);
            run(&opts(0, 5000), spec, &Live::default(), &mut seen, &|_| {}).unwrap()
        });
        assert_eq!(out.raw, "answer\nclosed\n");
        assert!(!early, "stdin closed before the answer");
        assert!(t.elapsed() < Duration::from_secs(4));
        // a process that ends without an answer does not wait for one
        let mut spec = sh("exit 0", "", &cancel);
        let never = AtomicBool::new(false);
        spec.hold_stdin = Some(&never);
        assert_eq!(run(&opts(0, 5000), spec, &Live::default(), &mut |_| {}, &|_| {}).unwrap().exit_code, 0);
    }

    /// A shared buffer a test can read back after the run has taken ownership of the writer.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn tees_stdout_and_stderr_to_separate_writers() {
        let cancel = Cancel::new();
        let (out, err) = (Shared::default(), Shared::default());
        let mut spec = sh("printf 'answer'; echo 'ERROR: You’ve hit your usage limit' >&2; printf 'tail' >&2; exit 1", "", &cancel);
        spec.tee = Some(Box::new(out.clone()));
        spec.tee_err = Some(Box::new(err.clone()));
        let res = run(&opts(0, 0), spec, &Live::default(), &mut |_| {}, &|_| {}).unwrap();
        assert_eq!(res.exit_code, 1);
        assert_eq!(String::from_utf8(out.0.lock().unwrap().clone()).unwrap(), "answer");
        // verbatim, the last line kept without the newline it never had
        assert_eq!(String::from_utf8(err.0.lock().unwrap().clone()).unwrap(), "ERROR: You’ve hit your usage limit\ntail");
    }

    #[test]
    fn idle_timeout_kills_the_group_and_keeps_partial_output() {
        let cancel = Cancel::new();
        let t = Instant::now();
        // the grandchild holds the pipes open; only a group kill ends this
        let res =
            run(&opts(300, 0), sh("echo partial; (sleep 30 &) ; sleep 30", "", &cancel), &Live::default(), &mut |_| {}, &|_| {}).unwrap();
        assert!(res.idle_timed_out);
        assert_eq!(res.raw, "partial\n");
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn hard_timeout_and_cancel_are_errors() {
        let cancel = Cancel::new();
        let err = run(&opts(0, 200), sh("sleep 30", "", &cancel), &Live::default(), &mut |_| {}, &|_| {}).unwrap_err();
        assert!(err.contains("hard timeout"), "{err}");
        cancel.cancel();
        let err = run(&opts(0, 0), sh("sleep 30", "", &cancel), &Live::default(), &mut |_| {}, &|_| {}).unwrap_err();
        assert!(err.contains("interrupt"), "{err}");
        assert!(
            run(&opts(0, 0), Spec { bin: "/no/such/bin", ..sh("", "", &Cancel::new()) }, &Live::default(), &mut |_| {}, &|_| {}).is_err()
        );
    }

    #[test]
    fn scrubs_the_environment() {
        // read off the command rather than by mutating this process's environment under other tests
        let removed = |preserve: bool| {
            let mut cmd = Command::new("true");
            scrub(&mut cmd, preserve);
            cmd.get_envs().filter(|(_, v)| v.is_none()).map(|(k, _)| k.to_string_lossy().into_owned()).collect::<Vec<_>>()
        };
        assert_eq!(removed(false), vec!["ANTHROPIC_API_KEY", "CLAUDECODE"]);
        assert_eq!(removed(true), vec!["CLAUDECODE"]);
        let cancel = Cancel::new();
        let mut spec = sh("echo \"[$EXTRA]\"", "", &cancel);
        spec.env.push(("EXTRA".into(), "e".into()));
        assert_eq!(run(&opts(0, 0), spec, &Live::default(), &mut |_| {}, &|_| {}).unwrap().raw, "[e]\n");
    }

    #[test]
    fn a_reviewer_runs_no_hook_of_the_checkout() {
        let dir = std::env::temp_dir().join(format!("revrs-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("hooks")).unwrap();
        let hook = dir.join("hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\ntouch ran\n").unwrap();
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let git = "git -c user.name=t -c user.email=t@t -c commit.gpgsign=false";
        let script = format!(
            "cd '{}' && git init -q && git config core.hooksPath hooks && {git} commit -q --allow-empty -m x && git config --get core.hooksPath",
            dir.display()
        );
        let cancel = Cancel::new();
        let out = run(&opts(0, 0), sh(&script, "", &cancel), &Live::default(), &mut |_| {}, &|_| {}).unwrap();
        assert_eq!(out.raw, "/dev/null\n");
        assert!(!dir.join("ran").exists(), "the hook of the checkout ran");
        let _ = std::fs::remove_dir_all(&dir);
        // what the caller set itself stays in force
        assert_eq!(no_git_hooks(Some("'a.b'='c'")), "'a.b'='c' 'core.hooksPath=/dev/null'");
        assert_eq!(no_git_hooks(Some(" ")), "'core.hooksPath=/dev/null'");
    }
}
