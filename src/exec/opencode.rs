//! The opencode v2 CLI, decoded from its JSON event stream. opencode fronts many providers, so its
//! model string is opencode's own `provider/model`.

use super::proc::{self, Lines, Live, Spec};
use super::{EvKind, Opts, Request, RunResult, Runner, Sink, output_contract};
use crate::util::{Prefix, clamp, flatten, fmt_duration, json_prefix, tool_arg};
use serde_json::Value;
use std::time::Duration;

/// A closed tool set: everything denied, then the tools a reviewer reads with allowed. Closed rather
/// than a list of denies, because the user's global MCP servers and plugins still load. Rules apply in
/// order and the last match wins, so `*` comes first.
const PERMISSION: &str = concat!(
    r#"{"*":"deny","read":{"*":"allow","*.env":"ask","*.env.*":"ask","*.env.example":"allow"},"#,
    r#""grep":"allow","glob":"allow","shell":"allow","webfetch":"allow","websearch":"allow","external_directory":"allow"}"#
);

/// The per-run inline config. The rules are repeated on the build agent, which `args` pins the run to,
/// because an agent-level rule in the user's global config is applied after the top-level ones. `share`
/// is pinned off so no review is uploaded whatever the user's config says.
fn config() -> String {
    format!(r#"{{"share":"disabled","permission":{PERMISSION},"agent":{{"build":{{"permission":{PERMISSION}}}}}}}"#)
}

/// The environment every run adds. Both project switches are set, because opencode reads one and falls
/// back to the other. The project config is the reviewed repository's own, whose MCP servers and
/// plugins would be the change under review running code on the reviewer's machine. A relative
/// OPENCODE_CONFIG or OPENCODE_CONFIG_DIR would resolve in the reviewed checkout, so it is anchored to
/// the directory revrs was started in.
fn env() -> Vec<(String, String)> {
    let mut out = vec![
        ("OPENCODE_CONFIG_PROJECT_DISABLE".to_string(), "1".to_string()),
        ("OPENCODE_DISABLE_PROJECT_CONFIG".to_string(), "1".to_string()),
        ("OPENCODE_CONFIG_CONTENT".to_string(), config()),
    ];
    for name in ["OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR"] {
        let Ok(v) = std::env::var(name) else { continue };
        if v.is_empty() || std::path::Path::new(&v).is_absolute() {
            continue;
        }
        // cleared rather than left to resolve in the checkout when it cannot be anchored
        let abs = std::path::absolute(&v).map(|p| p.display().to_string()).unwrap_or_default();
        out.push((name.to_string(), abs));
    }
    out
}

pub struct Opencode {
    pub opts: Opts,
}

impl Opencode {
    /// `--standalone` runs a private server for this process alone; without it the prompt goes to a
    /// background service that never sees this run's environment. `--thinking` puts the reasoning on
    /// the stream, the only narration a run told to answer with nothing but JSON produces. The effort
    /// is the model's variant, `provider/model#high`.
    fn args(req: &Request<'_>) -> Vec<String> {
        let mut argv: Vec<String> =
            ["run", "--standalone", "--format", "json", "--archived", "--thinking", "--agent", "build"].map(String::from).to_vec();
        if !req.model.is_empty() {
            let model = if req.effort.is_empty() { req.model.to_string() } else { format!("{}#{}", req.model, req.effort) };
            argv.extend(["--model".to_string(), model]);
        }
        argv
    }
}

impl Runner for Opencode {
    fn run(&self, mut req: Request<'_>, sink: Sink<'_>) -> Result<RunResult, String> {
        let prompt = format!("{}{}", req.prompt, output_contract(req.schema));
        if !self.opts.idle_timeout.is_zero() {
            sink(EvKind::Info, format!("idle timeout: {}", fmt_duration(self.opts.idle_timeout)));
        }
        if !req.effort.is_empty() && req.model.is_empty() {
            sink(EvKind::Info, format!("effort {} not applied: no model to carry the variant", req.effort));
        }
        let mut state = Stream { shape: super::answer_key(req.schema), ..Default::default() };
        let mut lines = Lines::default();
        let spec = Spec {
            bin: "opencode",
            argv: Self::args(&req),
            env: env(),
            stdin: prompt,
            hold_stdin: None,
            cancel: req.cancel,
            tee: req.raw.take(),
            tee_err: req.raw_err.take(),
        };
        let out = {
            let mut handle = |line: &str| state.line(line, sink);
            let out = proc::run(&self.opts, spec, &Live::default(), &mut |chunk| lines.feed(chunk, &mut handle), &|_| {});
            lines.finish(&mut handle);
            match out {
                Ok(out) => out,
                Err(error) if state.res.cost.known_usd.is_some() => {
                    state.res.failure = Some(error);
                    state.res.structured = None;
                    if state.res.cost.unknown == 0 {
                        state.res.cost.record(None);
                    }
                    return Ok(state.res);
                }
                Err(error) => return Err(error),
            }
        };
        if out.exit_code != 0 {
            sink(EvKind::Finished, format!("exit {}", out.exit_code));
        }
        // opencode reports no model anywhere on the stream, so actual_model stays empty rather than
        // repeating the request back as if it had been confirmed
        let mut res = state.res;
        res.raw = out.raw;
        res.exit_code = out.exit_code;
        res.idle_timed_out = out.idle_timed_out;
        Ok(res)
    }
}

/// An object of the stage's shape found in a text part, and whether it stands on lines of its own, the
/// way an answer is written, rather than sitting inside a sentence.
#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    obj: String,
    at: usize,
    delimited: bool,
}

#[derive(Default)]
struct Stream {
    res: RunResult,
    shape: String,
    candidates: Vec<Candidate>,
    /// a candidate or a cut JSON prefix appeared, so a length finish cut the answer itself
    answer_text: bool,
    /// a JSON prefix ran to the end of its part unclosed, so the answer is incomplete
    cut: bool,
    answer_cut: bool,
    step_open: bool,
}

impl Stream {
    fn reset_step(&mut self) {
        self.candidates.clear();
        (self.answer_text, self.cut) = (false, false);
    }

    /// Only a step that finishes with `stop` carries the answer. A step finishing with `length` was cut
    /// off, and opencode then asks the model to carry on in a new step, so once a step that had started
    /// its answer is cut, a later stop holds at best the rest of it and the run is unanswered.
    fn line(&mut self, line: &str, sink: Sink<'_>) {
        let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else { return };
        let part = |k: &str| ev.pointer(&format!("/part/{k}")).and_then(Value::as_str).unwrap_or("");
        match ev.get("type").and_then(Value::as_str).unwrap_or("") {
            "step_start" => {
                // A step has an unknown price until we receive its finish event.
                self.res.cost.record(None);
                self.step_open = true;
                // a step after the one that answered means the run went on
                self.res.structured = None;
                self.reset_step();
            }
            "reasoning" => {
                // the first line only: this is raw reasoning, a paragraph per step
                let first = part("text").trim().lines().next().unwrap_or("").trim().to_string();
                if !first.is_empty() {
                    sink(EvKind::Activity, clamp(&first));
                }
            }
            "text" => self.text(part("text"), sink),
            "tool_use" => {
                // a step that calls a tool is not the final one, whatever reason it finishes with
                self.reset_step();
                let mut label = part("tool").to_string();
                let Some(st) = ev.pointer("/part/state").filter(|v| v.is_object()) else {
                    return sink(EvKind::Progress, label);
                };
                let arg = st.get("input").map(tool_arg).unwrap_or_default();
                if !arg.is_empty() {
                    label = format!("{label} {arg}");
                }
                if st.get("status").and_then(Value::as_str) != Some("error") {
                    return sink(EvKind::Progress, label);
                }
                let mut text = format!("tool failed: {label}");
                if let Some(e) = st.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                    text += &format!(": {}", flatten(e));
                }
                sink(EvKind::Info, clamp(&text));
            }
            "step_finish" => {
                if std::mem::take(&mut self.step_open) {
                    self.res.cost.unknown -= 1;
                }
                self.res.cost.record(ev.pointer("/part/cost").and_then(Value::as_f64));
                // each step reports its own usage and v2 sends no total, so the run is the sum
                let n = |p: &str| ev.pointer(&format!("/part/tokens/{p}")).and_then(Value::as_u64).unwrap_or(0);
                // reasoning is output the model wrote, so it is counted there
                self.res.usage.add(crate::finding::Usage {
                    input: n("input"),
                    output: n("output") + n("reasoning"),
                    cache_read: n("cache/read"),
                    cache_write: n("cache/write"),
                });
                self.res.tokens = self.res.usage.total();
                match part("reason") {
                    "length" if self.answer_text => self.answer_cut = true,
                    "stop" if !self.answer_cut && !self.cut => self.res.structured = pick(&self.candidates),
                    _ => {}
                }
                self.reset_step();
            }
            "retry" => {
                // nothing else is written while it waits, so without this a run sitting out a rate
                // limit looks like one that stalled
                let mut text = format!("retrying (attempt {})", ev.get("attempt").and_then(Value::as_i64).unwrap_or(0));
                let at = |k: &str| ev.get(k).and_then(Value::as_i64).unwrap_or(0);
                let wait = at("nextRetryAt") - at("timestamp");
                if at("nextRetryAt") > 0 && wait > 0 {
                    text += &format!(" in {}", fmt_duration(Duration::from_secs(((wait + 500) / 1000) as u64)));
                }
                if let Some(e) = error_text(&ev) {
                    text += &format!(": {}", flatten(&e));
                }
                sink(EvKind::Info, clamp(&text));
            }
            "error" => {
                // a failed request is not answered, whatever an earlier step's narration decoded to
                self.res.structured = None;
                self.reset_step();
                if let Some(e) = error_text(&ev) {
                    sink(EvKind::Info, clamp(&format!("opencode error: {}", flatten(&e))));
                }
            }
            _ => {}
        }
    }

    /// Handles one finished text part. Whatever prose sits before the first candidate is worth a line;
    /// the object itself, a wall of JSON, is not.
    fn text(&mut self, text: &str, sink: Sink<'_>) {
        let (found, cut) = candidates(text, &self.shape);
        self.cut |= cut.is_some();
        self.answer_text |= !found.is_empty() || cut.is_some();
        // the prose ends where the answer starts: one on its own lines when there is one, since an
        // object inside a sentence is the sentence's
        let mut end = found.iter().find(|c| c.delimited).or(found.first()).map_or(text.len(), |c| c.at);
        if let Some(c) = cut {
            end = end.min(c);
        }
        self.candidates.extend(found);
        let prose = text[..end].trim();
        let prose = prose.strip_suffix("```json").or(prose.strip_suffix("```")).unwrap_or(prose);
        let prose = flatten(prose);
        if !prose.is_empty() {
            sink(EvKind::Activity, clamp(&prose));
        }
    }
}

fn error_text(ev: &Value) -> Option<String> {
    let e = ev.get("error").filter(|v| v.is_object())?;
    let s = |k: &str| e.get(k).and_then(Value::as_str).unwrap_or("");
    Some(if s("message").is_empty() { s("type") } else { s("message") }.to_string())
}

/// Finds every top-level object in `text` carrying the key `shape` requires, and the offset of a JSON
/// prefix that runs to the end without closing. A cut prefix is answer text even though it does not
/// decode, and nothing after it can be found.
fn candidates(text: &str, shape: &str) -> (Vec<Candidate>, Option<usize>) {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(off) = text[i..].find('{') {
        let at = i + off;
        match json_prefix(&text[at..]) {
            Prefix::Truncated => return (out, Some(at)),
            Prefix::Invalid => i = at + 1,
            Prefix::Complete(n) => {
                let end = at + n;
                if let Ok(v) = serde_json::from_str::<Value>(&text[at..end]) {
                    if shape.is_empty() || v.get(shape).is_some() {
                        // compacted so one answer written twice, once fenced and pretty-printed, is
                        // not two answers to pick between
                        out.push(Candidate { obj: v.to_string(), at, delimited: own_lines(text, at, end) });
                    }
                }
                // a nested object is part of this one, never an answer of its own
                i = end;
            }
        }
    }
    (out, None)
}

/// Whether `text[start..end]` starts and ends a line, a fence's backticks aside.
fn own_lines(text: &str, start: usize, end: usize) -> bool {
    let before = &text[text[..start].rfind('\n').map_or(0, |i| i + 1)..start];
    let after = text[end..].split('\n').next().unwrap_or("");
    before.trim().is_empty() && after.trim().trim_matches('`').is_empty()
}

/// Chooses the answer among a finished step's candidates: the one standing on its own lines when there
/// is exactly one, else the only one there is. Two that differ are no answer at all, since guessing
/// could pass a sample object off as the review.
fn pick(cands: &[Candidate]) -> Option<String> {
    let delimited: Vec<&Candidate> = cands.iter().filter(|c| c.delimited).collect();
    let pool: Vec<&Candidate> = if delimited.is_empty() { cands.iter().collect() } else { delimited };
    let first = pool.first()?;
    pool.iter().all(|c| c.obj == first.obj).then(|| first.obj.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn feed(lines: &[&str]) -> (RunResult, Vec<(EvKind, String)>) {
        let events = Mutex::new(Vec::new());
        let mut st = Stream { shape: "findings".into(), ..Default::default() };
        for l in lines {
            st.line(l, &|k, t| events.lock().unwrap().push((k, t)));
        }
        (st.res, events.into_inner().unwrap())
    }

    #[test]
    fn recorded_stream_decodes() {
        let lines: Vec<&str> = include_str!("../../tests/fixtures/opencode-clean.jsonl").lines().collect();
        let (res, ev) = feed(&lines);
        assert!(crate::finding::answered(
            res.structured.as_deref().expect("the final step carries the answer"),
            crate::finding::Stage::Find
        ));
        let recorded: f64 = lines
            .iter()
            .filter_map(|line| {
                let ev: Value = serde_json::from_str(line).unwrap();
                ev.pointer("/part/cost").and_then(Value::as_f64)
            })
            .sum();
        assert_eq!(res.cost.known_usd, Some(recorded));
        assert_eq!(res.cost.unknown, 0);
        assert!(res.tokens > 0);
        assert!(res.actual_model.is_empty());
        assert!(ev.iter().any(|(k, _)| *k == EvKind::Progress));
        assert!(ev.iter().any(|(k, _)| *k == EvKind::Activity));
    }

    #[test]
    fn answer_selection() {
        let (c, cut) = candidates("see {\"findings\":[1]} inline\n```json\n{\"findings\": []}\n```\n", "findings");
        assert_eq!((c.len(), cut), (2, None));
        assert!(!c[0].delimited && c[1].delimited);
        assert_eq!(pick(&c).as_deref(), Some("{\"findings\":[]}"));
        // the same answer twice is one answer; two different ones are none
        let (c, _) = candidates("{\"findings\":[]}\n{\"findings\": [ ]}", "findings");
        assert!(pick(&c).is_some());
        let (c, _) = candidates("{\"findings\":[]}\n{\"findings\":[{\"a\":1}]}", "findings");
        assert!(pick(&c).is_none());
        // an object of another shape is prose; a nested one is never its own answer
        let (c, _) = candidates("{\"other\":{\"findings\":[]}}", "findings");
        assert!(c.is_empty());
        assert_eq!(candidates("{\"findings\":[{\"a\":", "findings").1, Some(0));
    }

    #[test]
    fn step_semantics() {
        let stop = r#"{"type":"step_finish","part":{"reason":"stop","tokens":{"input":5,"output":2,"cache":{"read":1}}}}"#;
        let length = r#"{"type":"step_finish","part":{"reason":"length"}}"#;
        let answer = r#"{"type":"text","part":{"text":"Done.\n{\"findings\":[]}"}}"#;
        let (res, ev) = feed(&[answer, stop]);
        assert!(res.structured.is_some());
        assert_eq!(res.tokens, 8);
        assert_eq!(ev, vec![(EvKind::Activity, "Done.".into())]);
        // a later step means the earlier answer was not the last word
        assert!(feed(&[answer, stop, r#"{"type":"step_start"}"#]).0.structured.is_none());
        // an answer cut by length is unanswered even if a later step stops cleanly
        let half = r#"{"type":"text","part":{"text":"{\"findings\":[{"}}"#;
        assert!(feed(&[half, length, answer, stop]).0.structured.is_none());
        // a length that cut only a tool call leaves the next step free to answer
        let tool =
            r#"{"type":"tool_use","part":{"tool":"read","state":{"status":"completed","input":{"filePath":"x","path":"a/b/c.go"}}}}"#;
        let (res, ev) = feed(&[tool, length, answer, stop]);
        assert!(res.structured.is_some());
        assert_eq!(ev[0], (EvKind::Progress, "read b/c.go".into()));
        assert!(feed(&[answer, stop, r#"{"type":"error","error":{"type":"X","message":""}}"#]).0.structured.is_none());
    }

    #[test]
    fn argv_and_env() {
        let cancel = crate::util::Cancel::new();
        let req = Request { prompt: "", model: "openrouter/x", effort: "high", schema: None, raw: None, raw_err: None, cancel: &cancel };
        assert_eq!(Opencode::args(&req).last().unwrap(), "openrouter/x#high");
        let cfg: Value = serde_json::from_str(&config()).unwrap();
        assert_eq!(cfg["share"], "disabled");
        assert_eq!(cfg["permission"]["*"], "deny");
        assert_eq!(cfg["agent"]["build"]["permission"]["shell"], "allow");
        assert_eq!(super::super::answer_key(Some(crate::finding::schema(crate::finding::Stage::Verify))), "verdicts");
    }
}
