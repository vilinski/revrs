//! The agy (Antigravity) CLI in print mode, decoded from its stream-json output.

use super::proc::{self, Lines, Live, Spec};
use super::{EvKind, Opts, Request, RunResult, Runner, Sink, narration_contract};
use crate::util::{Prefix, clamp, flatten, fmt_duration, json_prefix, tool_arg};
use serde_json::{Value, json};
use std::collections::HashMap;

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
        let mut state = Stream { structured: req.schema.is_some(), ..Default::default() };
        let mut lines = Lines::default();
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
            let out = proc::run(&self.opts, spec, &Live::default(), &mut |chunk| lines.feed(chunk, &mut handle), &|_| {});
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
        Ok(res)
    }
}

#[derive(Default)]
struct Stream {
    res: RunResult,
    texts: HashMap<i64, String>,
    structured: bool,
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
                sink(EvKind::Info, clamp(&format!("agy error: {}", flatten(s("error")))));
            }
            // a run that ends without an answer reports structured_output as null
            if let Some(out) = r.get("structured_output").filter(|v| !v.is_null()) {
                self.res.structured = Some(out.to_string());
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

/// Cuts the structured answer off the end of a response. agy streams it as the text of its last step,
/// often right after a closing line of narration; it is already on the result event, and as a log line
/// it is a wall of JSON. The first brace whose remainder is one valid JSON value is the answer.
fn without_answer(text: &str) -> String {
    let trimmed = text.trim();
    for (i, _) in trimmed.match_indices('{') {
        if matches!(json_prefix(&trimmed[i..]), Prefix::Complete(n) if n == trimmed.len() - i) {
            return trimmed[..i].to_string();
        }
    }
    text.to_string()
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
    }
}
