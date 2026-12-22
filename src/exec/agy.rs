//! The agy (Antigravity) CLI in print mode, decoded from its stream-json output.

use super::proc::{self, Lines, Live, Spec};
use super::{EvKind, Opts, Request, RunResult, Runner, Sink, narration_contract, plain};
use crate::util::{Prefix, clamp, flatten, fmt_duration, json_prefix, tool_arg};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

/// Error substrings from agy that indicate a quota or rate limit rather than a generic crash.
const LIMIT_PATTERNS: [&str; 10] = [
    "usage limit",
    "rate limit",
    "limit reached",
    "quota exceeded",
    "insufficient_quota",
    "429 too many requests",
    "too many requests",
    "exhausted your capacity",
    "quota reached",
    "resource_exhausted",
];

fn is_rate_limit(s: &str) -> bool {
    let text = plain(s);
    LIMIT_PATTERNS.iter().any(|p| text.contains(p))
}

/// The per-run settings overlay. Denying write_file covers every file-writing tool and a subagent
/// inherits the rule. Allowing read_file(*) mounts the whole host read-only into the terminal sandbox:
/// without it a git config including a file outside the sandbox fails every git command.
const SETTINGS: &str = r#"{"permissions":{"allow":["read_file(*)"],"deny":["write_file(*)"]}}"#;

pub struct Agy {
    pub opts: Opts,
}

impl Agy {
    /// `--print=` is the empty prompt value stream-json input requires; stdin EOF after the one message
    /// ends the run.
    fn args(req: &Request<'_>) -> Vec<String> {
        let mut argv: Vec<String> = [
            "--print=",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--disable-slash-commands",
            "--settings",
            SETTINGS,
        ]
        .map(String::from)
        .to_vec();
        for (flag, val) in [("--model", req.model), ("--effort", req.effort), ("--json-schema", req.schema.unwrap_or(""))] {
            if !val.is_empty() {
                argv.extend([flag.to_string(), val.to_string()]);
            }
        }
        argv
    }
}

impl Runner for Agy {
    fn run(&self, mut req: Request<'_>, sink: Sink<'_>) -> Result<RunResult, String> {
        let mut prompt = req.prompt.to_string();
        if self.opts.narrate {
            prompt += narration_contract(req.schema);
        }
        // the prompt travels as the one stream-json message agy reads from stdin; a plain stdin prompt
        // is never read, and --print's own value would put it on argv
        let message = json!({"event": "user", "message": {"role": "user", "content": prompt}}).to_string() + "\n";
        // agy's idle timeout can differ from the other executors', so the value this run is killed at
        // goes on record; info, because it must not release the stagger gate
        if !self.opts.idle_timeout.is_zero() {
            sink(EvKind::Info, format!("idle timeout: {}", fmt_duration(self.opts.idle_timeout)));
        }
        let mut state = Stream { structured: req.schema.is_some(), shape: super::answer_key(req.schema), ..Default::default() };
        let mut lines = Lines::default();
        let err_limit = Mutex::new(String::new());
        let spec = Spec {
            bin: "agy",
            argv: Self::args(&req),
            env: vec![],
            stdin: message,
            hold_stdin: None,
            cancel: req.cancel,
            tee: req.raw.take(),
            tee_err: req.raw_err.take(),
        };
        let out = {
            let mut handle = |line: &str| state.line(line, sink);
            let out = proc::run(&self.opts, spec, &Live::default(), &mut |chunk| lines.feed(chunk, &mut handle), &|line| {
                let t = line.trim();
                if is_rate_limit(t) {
                    *err_limit.lock().unwrap() = t.to_string();
                }
            });
            lines.finish(&mut handle);
            out?
        };
        if out.exit_code != 0 {
            sink(EvKind::Finished, format!("exit {}", out.exit_code));
        }
        let mut res = state.res;
        res.raw = out.raw;
        res.exit_code = out.exit_code;
        res.idle_timed_out = out.idle_timed_out;
        if res.exit_code != 0 && !res.rate_limited && !res.idle_timed_out && res.structured.is_none() && !state.saw_result_error {
            let err_line = err_limit.into_inner().unwrap();
            if !err_line.is_empty() {
                res.limited(clamp(&flatten(&err_line)), sink);
            }
        }
        Ok(res)
    }
}

#[derive(Default)]
struct Stream {
    res: RunResult,
    texts: HashMap<i64, String>,
    structured: bool,
    shape: String,
    saw_result_error: bool,
}

impl Stream {
    fn line(&mut self, line: &str, sink: Sink<'_>) {
        let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else { return };
        if let Some(model) = ev.pointer("/init/model").and_then(Value::as_str) {
            // agy reports no per-model usage, so the model it says it started with is all there is
            self.res.actual_model = model.to_string();
        } else if let Some(step) = ev.get("step_update").filter(|v| v.is_object()) {
            self.step(step, sink);
        } else if let Some(r) = ev.get("result").filter(|v| v.is_object()) {
            let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
            if s("status") == "ERROR" && !s("error").is_empty() {
                self.saw_result_error = true;
                let msg = clamp(&flatten(s("error")));
                if is_rate_limit(&msg) {
                    self.res.limited(msg, sink);
                } else {
                    sink(EvKind::Info, clamp(&format!("agy error: {msg}")));
                }
            }
            // a run that ends without an answer reports structured_output as null; when narration
            // precedes the JSON, agy can fail its own finish step and omit structured_output even
            // though status is SUCCESS and the answer sits at the end of response
            if let Some(out) = r.get("structured_output").filter(|v| !v.is_null()) {
                self.res.structured = Some(out.to_string());
            } else if self.structured && s("status") == "SUCCESS" {
                self.res.structured = trailing_answer(s("response"), &self.shape);
            }
            let n = |k: &str| r.pointer(&format!("/usage/{k}")).and_then(Value::as_u64).unwrap_or(0);
            self.res.usage = crate::finding::Usage {
                input: n("input_tokens"),
                output: n("output_tokens"),
                cache_read: n("cache_read_tokens"),
                cache_write: 0,
            };
            self.res.tokens = self.res.usage.total();
        }
    }

    /// Turns one step_update into events. Text is held until its step is done: a delta is a fragment of
    /// a sentence, and a log line per fragment is unreadable.
    fn step(&mut self, step: &Value, sink: Sink<'_>) {
        let s = |k: &str| step.get(k).and_then(Value::as_str).unwrap_or("");
        let state = s("state");
        if s("step_type") == "agent_response" {
            let index = step.get("step_index").and_then(Value::as_i64).unwrap_or(0);
            let buf = self.texts.entry(index).or_default();
            buf.push_str(s("text_delta"));
            if state == "ACTIVE" {
                return;
            }
            let mut text = self.texts.remove(&index).unwrap_or_default();
            if self.structured {
                text = without_answer(&text);
            }
            let text = flatten(&text);
            if !text.is_empty() {
                sink(EvKind::Activity, clamp(&text));
            }
            return;
        }
        let name = s("tool_name");
        if name.is_empty() {
            return;
        }
        let arg = step.pointer("/tool_info/parameters").map(tool_arg).unwrap_or_default();
        let label = if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") };
        match state {
            "ACTIVE" => sink(EvKind::Progress, label),
            "ERROR" => {
                // a refused or failed tool call does not fail the agent, it carries on with less, so the
                // review narrows silently unless this is said; the reason tells a missing file from a
                // denied permission
                let mut text = format!("tool failed: {label}");
                if let Some(msg) = step.pointer("/tool_info/error/message").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                    text += &format!(": {}", flatten(msg));
                }
                sink(EvKind::Info, clamp(&text));
            }
            _ => {}
        }
    }
}

/// Splits a response into leading narration and a trailing JSON object. agy streams the structured
/// answer as the text of its last step, often right after a closing line of narration, and joins
/// every step into `result.response`. The first top-level `{` whose value runs to the end is the
/// answer; a truncated JSON prefix stops the search so a nested object inside it is never taken.
fn split_answer(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim();
    let mut i = 0;
    while let Some(off) = trimmed[i..].find('{') {
        let at = i + off;
        match json_prefix(&trimmed[at..]) {
            Prefix::Truncated => return None,
            Prefix::Invalid => i = at + 1,
            Prefix::Complete(n) if at + n == trimmed.len() => return Some((&trimmed[..at], &trimmed[at..])),
            Prefix::Complete(n) => i = at + n,
        }
    }
    None
}

/// Cuts the structured answer off the end of a response so a wall of JSON is not logged as activity.
fn without_answer(text: &str) -> String {
    split_answer(text).map_or_else(|| text.to_string(), |(prose, _)| prose.to_string())
}

/// Recovers the trailing structured JSON from `result.response` when agy omitted `structured_output`
/// on a successful run. Requiring `shape` keeps a prose-ending snippet of another shape from reading
/// as an answer.
fn trailing_answer(text: &str, shape: &str) -> Option<String> {
    let (_, answer) = split_answer(text)?;
    if !shape.is_empty() && !serde_json::from_str::<Value>(answer).is_ok_and(|v| v.get(shape).is_some()) {
        return None;
    }
    Some(answer.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn recorded_stream_decodes() {
        let events = Mutex::new(Vec::new());
        let sink = |k: EvKind, t: String| events.lock().unwrap().push((k, t));
        let mut st = Stream { structured: true, ..Default::default() };
        for line in include_str!("../../tests/fixtures/agy-clean.jsonl").lines() {
            st.line(line, &sink);
        }
        assert!(st.res.actual_model.starts_with("gemini-"));
        assert!(st.res.tokens > 0);
        assert!(crate::finding::answered(st.res.structured.as_deref().unwrap(), crate::finding::Stage::Find));
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(k, t)| *k == EvKind::Activity && t.starts_with("Sizing stream.go")), "deltas are joined per step");
        assert!(ev.iter().any(|(k, t)| *k == EvKind::Progress && t == "run_command wc -l stream.go"));
        assert!(!ev.iter().any(|(_, t)| t.contains("\"findings\"")), "the answer is not a log line");
    }

    #[test]
    fn answer_is_cut_from_narration() {
        assert_eq!(without_answer("Done {see above}.\n{\"findings\":[]}"), "Done {see above}.\n");
        assert_eq!(without_answer("no json here"), "no json here");
    }

    #[test]
    fn null_output_is_no_answer() {
        let mut st = Stream::default();
        st.line(r#"{"result":{"status":"ERROR","error":"boom","structured_output":null}}"#, &|_, _| {});
        assert!(st.res.structured.is_none());
        assert!(!st.res.rate_limited);
    }

    #[test]
    fn third_party_usage_limit_error_is_detected_with_reset_time() {
        let events = Mutex::new(Vec::new());
        let sink = |k: EvKind, t: String| events.lock().unwrap().push((k, t));
        let mut st = Stream { structured: true, shape: "verdicts".into(), ..Default::default() };
        let before = chrono::Utc::now();
        st.line(
            r#"{"event":"result","result":{"status":"ERROR","error":"5-hour third-party usage limit reached. Switch to Gemini models or wait for your limit to reset. Resets in 4h53m3s.","structured_output":null}}"#,
            &sink,
        );
        assert!(st.res.rate_limited);
        assert!(st.res.rate_limit.contains("5-hour third-party usage limit reached"), "{}", st.res.rate_limit);
        let reset = st.res.rate_limit_reset_at.expect("reset time parsed from Resets in 4h53m3s");
        let delta = (reset - before).num_seconds();
        assert!((4 * 3600 + 53 * 60..=4 * 3600 + 53 * 60 + 10).contains(&delta), "delta={delta}");
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(k, t)| *k == EvKind::RateLimit && t.contains("5-hour third-party usage limit reached")));
    }

    #[test]
    fn individual_quota_error_is_detected_with_reset_time() {
        let error = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 97h27m31s.";
        let mut st = Stream { structured: true, shape: "findings".into(), ..Default::default() };
        let before = chrono::Utc::now();
        st.line(&json!({"event": "result", "result": {"status": "ERROR", "error": error}}).to_string(), &|_, _| {});
        assert!(st.res.rate_limited);
        assert_eq!(st.res.rate_limit, error);
        let reset = st.res.rate_limit_reset_at.expect("reset time parsed from Resets in 97h27m31s");
        let expected = 97 * 3600 + 27 * 60 + 31;
        let delta = (reset - before).num_seconds();
        assert!((expected..=expected + 10).contains(&delta), "delta={delta}");
        // the status alone is enough, whatever words the message uses
        assert!(is_rate_limit(r#"AGY_ERROR: {"status":"RESOURCE_EXHAUSTED","error_code":429}"#));
        assert!(!is_rate_limit("Please upgrade your subscription to use this model."));
    }

    #[test]
    fn narration_before_json_recovers_when_structured_output_is_omitted() {
        let events = Mutex::new(Vec::new());
        let sink = |k: EvKind, t: String| events.lock().unwrap().push((k, t));
        let mut st = Stream { structured: true, shape: "findings".into(), ..Default::default() };
        let finding = json!({
            "file": "src/lib.rs",
            "line": 12,
            "evidence": "let x = 1;",
            "severity": "major",
            "confidence": 85,
            "title": "Stale value",
            "body": "Uses old value.",
            "lenses": ["bugs"]
        });
        let answer = json!({"findings": [finding]}).to_string();
        let response = format!("Checking {{\"sample\": 1}} in config.\nFound one issue; finishing review.{answer}\n");
        let lines = [
            json!({"event": "init", "init": {"model": "gemini-4-neon"}}).to_string(),
            json!({"event": "step_update", "step_update": {"step_index": 1, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "Checking {\"sample\": 1} in config."}}).to_string(),
            json!({"event": "step_update", "step_update": {"step_index": 1, "state": "DONE", "step_type": "agent_response", "text_delta": "\n"}}).to_string(),
            json!({"event": "step_update", "step_update": {"step_index": 2, "state": "ACTIVE", "step_type": "agent_response", "text_delta": "Found one issue; finishing review."}}).to_string(),
            json!({"event": "step_update", "step_update": {"step_index": 2, "state": "DONE", "step_type": "agent_response", "text_delta": format!("{answer}\n")}}).to_string(),
            json!({"event": "step_update", "step_update": {"step_index": 3, "state": "ERROR", "step_type": "finish"}}).to_string(),
            json!({"event": "result", "result": {
                "status": "SUCCESS",
                "response": response,
                "usage": {"input_tokens": 100, "output_tokens": 50, "cache_read_tokens": 20},
                "denied_actions": [{"action": "custom", "display_name": "Finish"}]
            }})
            .to_string(),
        ];
        for line in &lines {
            st.line(line, &sink);
        }
        let structured = st.res.structured.as_deref().expect("trailing JSON recovered from result.response");
        assert!(crate::finding::answered(structured, crate::finding::Stage::Find));
        let parsed: Value = serde_json::from_str(structured).unwrap();
        assert_eq!(parsed["findings"][0]["title"], "Stale value");
        assert_eq!(st.res.actual_model, "gemini-4-neon");
        assert_eq!(st.res.tokens, 170);
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(k, t)| *k == EvKind::Activity && t == "Found one issue; finishing review."));
        assert!(!ev.iter().any(|(_, t)| t.contains("\"findings\"")), "the answer is not a log line");

        // null structured_output on SUCCESS with an empty findings array recovers too
        let mut empty = Stream { structured: true, shape: "findings".into(), ..Default::default() };
        empty.line(
            r#"{"event":"result","result":{"status":"SUCCESS","response":"Done.{\"findings\":[]}\n","structured_output":null}}"#,
            &|_, _| {},
        );
        assert_eq!(empty.res.structured.as_deref(), Some("{\"findings\":[]}"));
    }

    #[test]
    fn missing_truncated_or_errored_response_stays_unanswered() {
        for (structured, status, response) in [
            (true, "SUCCESS", "Narrated progress and stopped without answering.\n"),
            (true, "SUCCESS", "Done.{\"findings\":[{\"file\":\"a.rs\"}"),
            (true, "SUCCESS", "Checking {\"other\": 1}\n"),
            (true, "ERROR", "Done.{\"findings\":[]}\n"),
            (false, "SUCCESS", "Done.{\"findings\":[]}\n"),
        ] {
            let mut st = Stream { structured, shape: "findings".into(), ..Default::default() };
            let line = json!({"event": "result", "result": {"status": status, "response": response}}).to_string();
            st.line(&line, &|_, _| {});
            assert!(st.res.structured.is_none(), "expected None for structured={structured} status={status} response={response:?}");
        }
    }
}
