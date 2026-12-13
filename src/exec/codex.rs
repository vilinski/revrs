//! The codex CLI. Its stdout is prose rather than stream-json, so the output contract rides on the
//! prompt, the answer is extracted from whatever the process printed, and its activity is read from
//! the session rollout file — the only place codex writes anything while it works.

use super::proc::{self, Live, Spec};
use super::{EvKind, Opts, Request, RunResult, Runner, Sink, output_contract};
use crate::util::{clamp, flatten, json_answer};
use regex::Regex;
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// How much output the failure tiering looks at. A review agent's findings say "rate limit" whenever it
/// reviews code that handles one, so only the tail of a failed run is ever matched.
const PATTERN_TAIL_BYTES: usize = 2 << 10;
/// Transient hiccups worth another attempt. 500 is absent on purpose: it can be deterministic.
const RETRY_PATTERNS: [&str; 4] = ["api error: 529", "api error: 502", "api error: 503", "api error: 504"];
const LIMIT_PATTERNS: [&str; 6] = [
    "rate limit exceeded",
    "rate limit reached",
    "429 too many requests",
    "quota exceeded",
    "insufficient_quota",
    "you've hit your usage limit",
];
/// The resolved-configuration lines worth forwarding out of codex's noisy stderr.
const HEADER_KEYS: [&str; 3] = ["model", "sandbox", "reasoning effort"];
const TOKENS_MARKER: &str = "tokens used";
const ROLLOUT_POLL: Duration = Duration::from_millis(500);
/// Tools that run a shell command and carry it in the payload, so the name alone reports nothing.
const EXEC_TOOLS: [&str; 3] = ["exec", "exec_command", "shell"];

fn session_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bsession id:\s*([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\b").unwrap())
}

/// Digs the command out of a custom_tool_call's input, which is a JavaScript snippet rather than JSON.
fn cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#""?\bcmd"?\s*:\s*"((?:[^"\\]|\\.)*)""#).unwrap())
}

pub struct Codex {
    pub opts: Opts,
}

impl Codex {
    fn args(&self, req: &Request<'_>) -> Vec<String> {
        let sandbox = if self.opts.codex_sandbox.is_empty() { "read-only" } else { &self.opts.codex_sandbox };
        let mut argv: Vec<String> = ["exec", "--skip-git-repo-check", "--sandbox", sandbox].map(String::from).to_vec();
        if !req.model.is_empty() {
            argv.extend(["-m".to_string(), req.model.to_string()]);
        }
        if !req.effort.is_empty() {
            argv.extend(["-c".to_string(), format!("model_reasoning_effort={}", req.effort)]);
        }
        argv
    }
}

impl Runner for Codex {
    fn run(&self, mut req: Request<'_>, sink: Sink<'_>) -> Result<RunResult, String> {
        let prompt = format!("{}{}", req.prompt, output_contract(req.schema));
        let answer_key = super::answer_key(req.schema);
        let errs = Mutex::new(Stderr::default());
        let live = Live::default();
        let finished = AtomicBool::new(false);
        let spec = Spec {
            bin: "codex",
            argv: self.args(&req),
            env: vec![],
            stdin: prompt,
            cancel: req.cancel,
            tee: req.raw.take(),
            tee_err: req.raw_err.take(),
        };

        let out = std::thread::scope(|s| {
            // the rollout is codex's liveness, so it reaches the watchdog: both pipes stay silent
            // through a long review while the rollout fills. It is followed until the process is gone,
            // since the last reasoning step and the answer land after the last byte anyone waited on.
            s.spawn(|| tail_rollout(&errs, &finished, &live, sink));
            let mut first = true;
            let out = proc::run(
                &self.opts,
                spec,
                &live,
                &mut |_| {
                    // progress, not activity: it fires when codex finally answers, long after the
                    // rollout has narrated what it is doing. It still opens the stagger gate.
                    if std::mem::take(&mut first) {
                        sink(EvKind::Progress, "answering".into());
                    }
                },
                &|line| {
                    let ev = errs.lock().unwrap().line(line);
                    if let Some(text) = ev {
                        sink(EvKind::Info, text);
                    }
                },
            );
            finished.store(true, Ordering::SeqCst);
            out
        })?;

        let errs = errs.into_inner().unwrap();
        if out.exit_code != 0 {
            sink(EvKind::Finished, format!("exit {}", out.exit_code));
        }
        let mut res = RunResult {
            structured: json_answer(&out.raw, &answer_key),
            exit_code: out.exit_code,
            idle_timed_out: out.idle_timed_out,
            actual_model: errs.model.clone(),
            tokens: errs.total(),
            raw: out.raw,
            ..Default::default()
        };
        classify(&mut res, &errs.diag, sink)?;
        Ok(res)
    }
}

/// Tiers a failed run: transient hiccup, quota, or a hard diagnostic. Patterns are consulted only on a
/// non-zero exit and only against the tail plus the one stderr diagnostic line, and an idle timeout
/// never becomes an error, since the caller retries that on its own.
fn classify(res: &mut RunResult, diag: &str, sink: Sink<'_>) -> Result<(), String> {
    if res.exit_code == 0 {
        return Ok(());
    }
    let mut start = res.raw.len().saturating_sub(PATTERN_TAIL_BYTES);
    while !res.raw.is_char_boundary(start) {
        start += 1;
    }
    let plain_diag = plain(diag);
    let text = format!("{}\n{plain_diag}", plain(&res.raw[start..]));
    let hit = |patterns: &[&'static str]| patterns.iter().copied().find(|p| text.contains(p));
    if let Some(p) = hit(&RETRY_PATTERNS).filter(|_| !res.idle_timed_out) {
        return Err(format!("codex transient failure: {p}"));
    }
    if let Some(p) = hit(&LIMIT_PATTERNS) {
        res.rate_limited = true;
        // the diagnostic, when it is the one that matched, says what the pattern cannot: when the limit resets
        res.rate_limit = if plain_diag.contains(p) { diag.to_string() } else { p.to_string() };
        sink(EvKind::RateLimit, res.rate_limit.clone());
        return Ok(());
    }
    if !diag.is_empty() && !res.idle_timed_out {
        return Err(format!("codex failed: {diag}"));
    }
    Ok(())
}

/// Lowercases text for pattern matching and folds typographic apostrophes to ASCII: codex prints
/// "You’ve hit your usage limit" with U+2019, which a pattern written with `'` never matches.
fn plain(s: &str) -> String {
    s.to_lowercase().replace(['’', '\u{2018}'], "'")
}

/// One run's stderr, filtered down to what is worth keeping. Per-run state, never a field on `Codex`,
/// which serves the whole roster concurrently.
#[derive(Default)]
struct Stderr {
    seen: Vec<String>,
    model: String,
    diag: String,
    tokens: u64,
    want_tokens: bool,
    /// the accepted count is still the last thing stderr printed
    at_end: bool,
    session: Option<String>,
}

impl Stderr {
    /// Handles one line: forwards the resolved model, sandbox and effort once each, counts the tokens
    /// the run reported, records the last CLI diagnostic and catches the session id. The last
    /// diagnostic wins, since codex echoes the whole prompt to stderr ahead of anything it reports itself.
    fn line(&mut self, l: &str) -> Option<String> {
        self.count(l);
        // gated on the prefix, which keeps a reasoning stream discussing a rate limit from reading as one;
        // the label itself says nothing a reader of the reason needs
        let t = l.trim();
        if t.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("error:")) {
            self.diag = t[6..].trim_start().to_string();
        }
        if self.session.is_none() {
            self.session = session_re().captures(l).map(|c| c[1].to_string());
        }
        let (key, val) = l.split_once(':')?;
        let (key, val) = (key.trim().to_lowercase(), val.trim());
        if val.is_empty() || self.seen.contains(&key) || !HEADER_KEYS.contains(&key.as_str()) {
            return None;
        }
        if key == "model" {
            self.model = val.to_string();
        }
        self.seen.push(key.clone());
        Some(format!("{key}: {val}"))
    }

    /// Reads the token footer. The marker and the count are separate lines, so the marker arms the next
    /// one and a non-number disarms it. Disarming alone is not enough — an echoed prompt can carry both
    /// on consecutive lines — which is why `total` also checks that nothing followed the count.
    fn count(&mut self, l: &str) {
        let t = l.trim();
        if t.is_empty() {
            return;
        }
        if t.eq_ignore_ascii_case(TOKENS_MARKER) {
            (self.want_tokens, self.at_end) = (true, false);
            return;
        }
        let armed = std::mem::take(&mut self.want_tokens);
        self.at_end = false;
        if armed {
            // Codex uses the local thousands separator, including dots on German systems.
            let separator = if t.contains('.') { '.' } else { ',' };
            let mut groups = t.split(separator);
            let first = groups.next().unwrap();
            if t.contains(separator) && (!(1..=3).contains(&first.len()) || groups.any(|g| g.len() != 3)) {
                return;
            }
            if let Ok(n) = t.replace(separator, "").parse::<u64>() {
                (self.tokens, self.at_end) = (n, true);
            }
        }
    }

    fn total(&self) -> u64 {
        if self.at_end { self.tokens } else { 0 }
    }
}

fn codex_home() -> Option<PathBuf> {
    // CODEX_HOME wins when set: a reviewer who relocates it would otherwise get a silent codex
    match std::env::var("CODEX_HOME") {
        Ok(h) if !h.trim().is_empty() => Some(PathBuf::from(h.trim())),
        _ => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")),
    }
}

/// Finds the session's rollout: `sessions/<y>/<m>/<d>/rollout-*-<id>.jsonl`. The id is searched for
/// rather than the path being reconstructed, since codex names the file by timestamp.
fn rollout_path(session: &str) -> Option<PathBuf> {
    let suffix = format!("-{session}.jsonl");
    let mut level = vec![codex_home()?.join("sessions")];
    for _ in 0..3 {
        level = level.iter().filter_map(|d| std::fs::read_dir(d).ok()).flat_map(|rd| rd.filter_map(Result::ok).map(|e| e.path())).collect();
    }
    level
        .into_iter()
        .flat_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-") && n.ends_with(&suffix)))
}

/// Follows the rollout and reports what the agent is doing. The file is looked for on every pass, not
/// once: codex prints the session id before it creates the rollout, and a single lookup losing that
/// race silences the source for the whole review. Liveness is the file advancing, not a record that
/// happens to render — several record kinds move the file without producing an event.
fn tail_rollout(errs: &Mutex<Stderr>, finished: &AtomicBool, live: &Live, sink: Sink<'_>) {
    let (mut path, mut offset): (Option<PathBuf>, u64) = (None, 0);
    loop {
        // read before the pass, so the pass after the process is gone still collects its last records
        let last = finished.load(Ordering::SeqCst);
        if path.is_none() {
            let session = errs.lock().unwrap().session.clone();
            path = session.and_then(|id| rollout_path(&id));
        }
        if let Some(p) = &path {
            let next = read_rollout(p, offset, sink);
            if next != offset && !last {
                live.touch();
            }
            offset = next;
        }
        if last {
            return;
        }
        std::thread::sleep(ROLLOUT_POLL);
    }
}

/// Consumes whatever was appended since `offset` and returns the new offset. A partial last line is
/// left for the next pass rather than parsed half-written.
fn read_rollout(path: &std::path::Path, offset: u64, sink: Sink<'_>) -> u64 {
    let Ok(mut f) = std::fs::File::open(path) else { return offset };
    if f.seek(SeekFrom::Start(offset)).is_err() {
        return offset;
    }
    let mut data = Vec::new();
    if f.read_to_end(&mut data).is_err() {
        return offset;
    }
    let Some(end) = data.iter().rposition(|b| *b == b'\n') else { return offset };
    for line in data[..end].split(|b| *b == b'\n') {
        if let Some((kind, text)) = rollout_line(&String::from_utf8_lossy(line)) {
            sink(kind, text);
        }
    }
    offset + end as u64 + 1
}

/// Turns one rollout record into an event. Reasoning summaries are activity — codex titles each step,
/// the closest thing it has to streamed prose — and tool calls are progress.
fn rollout_line(line: &str) -> Option<(EvKind, String)> {
    let ev: Value = serde_json::from_str(line).ok()?;
    // only response_item/reasoning, never event_msg/agent_reasoning: codex writes both for every step
    if ev.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let p = ev.get("payload")?;
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("");
    match s("type") {
        "reasoning" => p.get("summary")?.as_array()?.iter().find_map(|x| {
            // the first line only: some versions append a whole paragraph after the title
            let title = x.get("text")?.as_str()?.trim().lines().next()?.trim().trim_matches('*').trim().to_string();
            (!title.is_empty()).then(|| (EvKind::Activity, clamp(&title)))
        }),
        "function_call" | "custom_tool_call" => {
            let name = s("name");
            if name.is_empty() {
                return None;
            }
            // the two shapes carry the command differently: JSON arguments, or a JavaScript snippet
            let from_args = serde_json::from_str::<Value>(s("arguments")).ok().and_then(|a| {
                ["cmd", "command"].iter().find_map(|k| a.get(*k).and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_string))
            });
            let cmd = from_args.or_else(|| cmd_re().captures(s("input")).map(|c| c[1].to_string()));
            match cmd {
                Some(c) => Some((EvKind::Progress, clamp(&flatten(&c)))),
                // a shell call whose command cannot be recovered is dropped rather than shown as a bare "exec"
                None if EXEC_TOOLS.contains(&name) => None,
                None => Some((EvKind::Progress, name.to_string())),
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_stderr_and_stdout_decode() {
        let mut errs = Stderr::default();
        let infos: Vec<String> = include_str!("../../tests/fixtures/codex-clean.err.txt").lines().filter_map(|l| errs.line(l)).collect();
        assert_eq!(errs.model, "gpt-5.6-sol");
        assert_eq!(errs.session.as_deref(), Some("019f9d7b-8724-7610-883e-0153227b0396"));
        assert!(errs.total() > 0, "the token footer is the last thing stderr printed");
        assert_eq!(infos.len(), 3, "model, sandbox and effort once each: {infos:?}");
        let out = json_answer(include_str!("../../tests/fixtures/codex-clean.txt"), "findings").unwrap();
        assert!(crate::finding::answered(&out, crate::finding::Stage::Find));
    }

    #[test]
    fn localized_token_footer() {
        for (text, expected) in [("152.254", 152254), ("1.234.567", 1234567), ("152254", 152254), ("1.5", 0), ("1.000,000", 0)] {
            let mut err = Stderr::default();
            err.line("tokens used");
            err.line(text);
            assert_eq!(err.total(), expected, "{text}");
        }
    }

    #[test]
    fn token_footer_must_be_last() {
        let mut e = Stderr::default();
        for l in ["tokens used", "1,234"] {
            e.line(l);
        }
        assert_eq!(e.total(), 1234);
        e.line("something after");
        assert_eq!(e.total(), 0, "a count something followed came from the echoed prompt");
        for l in ["tokens used", "not a number", "55"] {
            e.line(l);
        }
        assert_eq!(e.total(), 0);
    }

    #[test]
    fn failure_tiers() {
        let sink = |_: EvKind, _: String| {};
        let mut ok = RunResult { exit_code: 0, raw: "rate limit exceeded".into(), ..Default::default() };
        assert!(classify(&mut ok, "", &sink).is_ok() && !ok.rate_limited, "patterns are consulted only on failure");
        let mut transient = RunResult { exit_code: 1, raw: "API Error: 503".into(), ..Default::default() };
        assert!(classify(&mut transient, "", &sink).unwrap_err().contains("transient"));
        let mut limited = RunResult { exit_code: 1, ..Default::default() };
        classify(&mut limited, "ERROR: You've hit your usage limit", &sink).unwrap();
        assert!(limited.rate_limited);
        // the line codex 0.174 printed in a live run: a typographic apostrophe, and the reset time
        let live = "ERROR: You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit \
                    https://chatgpt.com/settings/usage to purchase more credits or try again at Dec 10th, 2026 8:48 AM.";
        let mut curly = RunResult { exit_code: 1, ..Default::default() };
        let mut errs = Stderr::default();
        errs.line(live);
        classify(&mut curly, &errs.diag, &sink).unwrap();
        assert!(curly.rate_limited, "a usage limit is not a hard failure");
        assert!(curly.rate_limit.starts_with("You’ve hit") && curly.rate_limit.ends_with("8:48 AM."), "{}", curly.rate_limit);
        // a limit found only in stdout keeps the pattern, there being no diagnostic to quote
        let mut tail = RunResult { exit_code: 1, raw: "quota exceeded".into(), ..Default::default() };
        classify(&mut tail, "", &sink).unwrap();
        assert_eq!(tail.rate_limit, "quota exceeded");
        let mut hard = RunResult { exit_code: 1, ..Default::default() };
        assert!(classify(&mut hard, "error: bad flag", &sink).unwrap_err().contains("bad flag"));
        let mut stalled = RunResult { exit_code: -1, idle_timed_out: true, ..Default::default() };
        assert!(classify(&mut stalled, "error: x", &sink).is_ok(), "an idle timeout never becomes an error");
    }

    #[test]
    fn rollout_records() {
        let r = |s: &str| rollout_line(s);
        assert_eq!(
            r(r#"{"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"**Checking the lock**\n\nlong paragraph"}]}}"#),
            Some((EvKind::Activity, "Checking the lock".into()))
        );
        assert_eq!(r(r#"{"type":"event_msg","payload":{"type":"agent_reasoning","text":"dup"}}"#), None);
        assert_eq!(
            r(r#"{"type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"rg -n foo\\n src\"}"}}"#),
            Some((EvKind::Progress, "rg -n foo src".into()))
        );
        assert_eq!(
            r(
                r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"tools.exec_command({cmd:\"git diff\"})"}}"#
            ),
            Some((EvKind::Progress, "git diff".into()))
        );
        assert_eq!(r(r#"{"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"[a,b]"}}"#), None);
        assert_eq!(
            r(r#"{"type":"response_item","payload":{"type":"function_call","name":"web_search","arguments":"{}"}}"#),
            Some((EvKind::Progress, "web_search".into()))
        );
    }

    #[test]
    fn rollout_tail_reads_whole_lines_only() {
        let dir = std::env::temp_dir().join(format!("revrs-rollout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("r.jsonl");
        let rec = r#"{"type":"response_item","payload":{"type":"function_call","name":"view","arguments":"{}"}}"#;
        std::fs::write(&p, format!("{rec}\n{}", &rec[..20])).unwrap();
        let n = Mutex::new(0);
        let sink = |_: EvKind, _: String| *n.lock().unwrap() += 1;
        let off = read_rollout(&p, 0, &sink);
        assert_eq!((off, *n.lock().unwrap()), (rec.len() as u64 + 1, 1));
        assert_eq!(read_rollout(&p, off, &sink), off, "a partial trailing line is retried whole");
        std::fs::write(&p, format!("{rec}\n{rec}\n")).unwrap();
        assert_eq!(read_rollout(&p, off, &sink), 2 * (rec.len() as u64 + 1));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
