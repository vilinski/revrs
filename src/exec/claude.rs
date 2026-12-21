//! The claude CLI in print mode, decoded from its stream-json output.

use super::proc::{self, Lines, Live, Spec};
use super::{EvKind, Opts, Request, RunResult, Runner, Sink, narration_contract};
use crate::util::{clamp, flatten, tool_arg};
use serde_json::Value;

/// The tool `--json-schema` forces the model through. It is plumbing, never work.
const SCHEMA_TOOL: &str = "StructuredOutput";

pub struct Claude {
    pub opts: Opts,
}

impl Claude {
    /// Two flags trim what a reviewer carries before it reads anything: the `--tools` allowlist and
    /// `--strict-mcp-config` with no `--mcp-config`. `--tools` is variadic, so it is one argv element; it
    /// also drops Edit, Write and Task.
    /// The empty `--setting-sources` is a security boundary, not a trim: the work directory is the
    /// checkout under review, and with `project` a hook in its `.claude/settings.json` runs on this
    /// machine, with no trust dialog under `--print`. Managed settings still apply.
    /// `--include-partial-messages` is there for the idle watchdog: without it a large StructuredOutput
    /// call arrives as one line written after it is complete, and the stream goes quiet past the idle
    /// timeout with the agent working.
    fn args(req: &Request<'_>) -> Vec<String> {
        let mut argv: Vec<String> = [
            "--print",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "auto",
            "--tools=Bash,Read,Grep,Glob,WebFetch,WebSearch",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--include-partial-messages",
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

/// Short review processes rarely reuse a prefix after five minutes.
/// Respect explicit environment choices, including empty values.
fn prompt_cache_env() -> Vec<(String, String)> {
    const FORCE: &str = "FORCE_PROMPT_CACHING_5M";
    let overrides = [
        FORCE,
        "CLAUDE_CODE_PROMPT_CACHE_TTL",
        "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL",
        "ENABLE_PROMPT_CACHING_1H",
        "ENABLE_PROMPT_CACHING_1H_BEDROCK",
    ];
    if overrides.iter().any(|key| std::env::var_os(key).is_some()) { vec![] } else { vec![(FORCE.into(), "1".into())] }
}

impl Runner for Claude {
    fn run(&self, mut req: Request<'_>, sink: Sink<'_>) -> Result<RunResult, String> {
        let mut prompt = req.prompt.to_string();
        if self.opts.narrate {
            prompt += narration_contract(req.schema);
        }
        let mut res = RunResult::default();
        let mut lines = Lines::default();
        let spec = Spec {
            bin: "claude",
            argv: Self::args(&req),
            env: prompt_cache_env(),
            stdin: prompt,
            hold_stdin: None,
            cancel: req.cancel,
            tee: req.raw.take(),
            tee_err: req.raw_err.take(),
        };
        let out = {
            let mut handle = |line: &str| event(line, &mut res, sink);
            let out = proc::run(&self.opts, spec, &Live::default(), &mut |chunk| lines.feed(chunk, &mut handle), &|_| {});
            lines.finish(&mut handle);
            out?
        };
        if out.exit_code != 0 {
            sink(EvKind::Finished, format!("exit {}", out.exit_code));
        }
        res.raw = out.raw;
        res.exit_code = out.exit_code;
        res.idle_timed_out = out.idle_timed_out;
        Ok(res)
    }
}

/// Consumes one stream line. A line that fails to decode is skipped: a truncated stream must degrade to
/// a partial result rather than fail the run.
fn event(line: &str, res: &mut RunResult, sink: Sink<'_>) {
    let Ok(ev) = serde_json::from_str::<Value>(line.trim()) else { return };
    match ev.get("type").and_then(Value::as_str).unwrap_or("") {
        "assistant" => {
            let blocks = ev.pointer("/message/content").and_then(Value::as_array).cloned().unwrap_or_default();
            let of = |kind: &str| {
                blocks.iter().filter(move |b| b.get("type").and_then(Value::as_str) == Some(kind)).cloned().collect::<Vec<_>>()
            };
            // Synthetic API error frames (such as rate-limit notices) are not real agent activity and
            // must not open the stagger gate for follower agents.
            let is_api_error = ev.get("is_api_error_message").and_then(Value::as_bool) == Some(true) || ev.get("error").is_some();
            // two separate questions about one turn: what the model said, and whether it is alive
            if let Some(text) =
                of("text").iter().map(|b| flatten(b.get("text").and_then(Value::as_str).unwrap_or(""))).find(|t| !t.is_empty())
            {
                sink(if is_api_error { EvKind::Info } else { EvKind::Activity }, clamp(&text));
            }
            let tool = of("tool_use").into_iter().find(|b| {
                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                !name.is_empty() && name != SCHEMA_TOOL
            });
            if let Some(b) = tool {
                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                let arg = b.get("input").map(tool_arg).unwrap_or_default();
                sink(EvKind::Progress, if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") });
            }
        }
        "rate_limit_event" => {
            let Some(info) = ev.get("rate_limit_info") else { return };
            let Some(status) = info.get("status").and_then(Value::as_str) else { return };
            // allowed_warning rides along on a successful response; only rejected is a refusal
            res.rate_limited = status == "rejected";
            res.rate_limit = if res.rate_limited { refusal(info) } else { status.to_string() };
            if res.rate_limited {
                res.rate_limit_reset_at = info.get("resetsAt").and_then(Value::as_i64).and_then(|s| chrono::DateTime::from_timestamp(s, 0));
                sink(EvKind::RateLimit, res.rate_limit.clone());
            }
        }
        "result" => {
            // a refused tool call is reported, never swallowed: the agent works around it silently and
            // the review narrows without anything else saying so
            if let Some(denials) = ev.get("permission_denials").and_then(Value::as_array).filter(|d| !d.is_empty()) {
                let mut names: Vec<String> = Vec::new();
                for d in denials {
                    let mut name = d.get("tool_name").and_then(Value::as_str).unwrap_or("").to_string();
                    let cmd = flatten(d.pointer("/tool_input/command").and_then(Value::as_str).unwrap_or(""));
                    if !cmd.is_empty() {
                        name = format!("{name} {}", clamp(&cmd));
                    }
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                sink(EvKind::Info, clamp(&format!("denied {} tool call(s): {}", denials.len(), names.join(", "))));
            }
            res.structured = ev.get("structured_output").filter(|v| !v.is_null()).map(Value::to_string);
            // what ran rather than what was asked for: --model can be silently ignored. The busiest
            // entry wins, the name breaking ties so the answer does not depend on map order.
            if let Some(usage) = ev.get("modelUsage").and_then(Value::as_object) {
                let mut best: Option<(&String, i64)> = None;
                for (name, u) in usage {
                    let out = u.get("outputTokens").and_then(Value::as_i64).unwrap_or(0);
                    if best.is_none_or(|(b, n)| out > n || (out == n && name < b)) {
                        best = Some((name, out));
                    }
                }
                res.actual_model = best.map(|(n, _)| n.clone()).unwrap_or_default();
            }
            // the run's whole footprint, cache included; the CLI reports it, so nothing is estimated
            let n = |k: &str| ev.pointer(&format!("/usage/{k}")).and_then(Value::as_u64).unwrap_or(0);
            res.usage = crate::finding::Usage {
                input: n("input_tokens"),
                output: n("output_tokens"),
                cache_read: n("cache_read_input_tokens"),
                cache_write: n("cache_creation_input_tokens"),
            };
            res.cost = Default::default();
            res.cost.record(ev.get("total_cost_usd").and_then(Value::as_f64));
            res.tokens = res.usage.total();
        }
        _ => {}
    }
}

/// A refusal names the window that ran out and when it resets, in local time: the caller keeps
/// `--only` until then, and the status word alone says neither.
fn refusal(info: &Value) -> String {
    let window = info.get("rateLimitType").and_then(Value::as_str).unwrap_or("usage");
    match info.get("resetsAt").and_then(Value::as_i64).and_then(|s| chrono::DateTime::from_timestamp(s, 0)) {
        Some(at) => format!("{window} limit reached, resets {}", at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M %:z")),
        None => format!("{window} limit reached"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn recorded_stream_decodes() {
        let events = Mutex::new(Vec::new());
        let sink = |k: EvKind, t: String| events.lock().unwrap().push((k, t));
        let mut res = RunResult::default();
        for line in include_str!("../../tests/fixtures/claude-clean.jsonl").lines() {
            event(line, &mut res, &sink);
        }
        let out: Value = serde_json::from_str(res.structured.as_deref().expect("the result event carries the answer")).unwrap();
        assert!(out["findings"].is_array());
        assert_eq!(res.cost.known_usd, Some(0.5172575));
        assert_eq!(res.tokens, 119130);
        assert!(res.actual_model.starts_with("claude-"), "{}", res.actual_model);
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(k, _)| *k == EvKind::Activity));
        assert!(ev.iter().any(|(k, t)| *k == EvKind::Progress && t.starts_with("Read ")));
        assert!(!ev.iter().any(|(_, t)| t.contains(SCHEMA_TOOL)), "the schema tool is plumbing, not progress");
    }

    #[test]
    fn rate_limit_and_null_output() {
        let sink = |_: EvKind, _: String| {};
        let mut res = RunResult::default();
        event(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning"}}"#, &mut res, &sink);
        assert!(!res.rate_limited);
        event(r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}"#, &mut res, &sink);
        assert!(res.rate_limited);
        event(r#"{"type":"result","structured_output":null}"#, &mut res, &sink);
        assert!(res.structured.is_none());
        event("not json", &mut res, &sink);
    }

    #[test]
    fn a_recorded_refusal_names_the_window_and_its_reset() {
        let sink = |_: EvKind, _: String| {};
        let mut res = RunResult::default();
        for line in include_str!("../../tests/fixtures/claude-limit.jsonl").lines() {
            event(line, &mut res, &sink);
        }
        assert!(res.rate_limited);
        let at = chrono::DateTime::from_timestamp(1795640400, 0).unwrap().with_timezone(&chrono::Local);
        assert_eq!(res.rate_limit, format!("five_hour limit reached, resets {}", at.format("%Y-%m-%d %H:%M %:z")));
        assert!(res.structured.is_none());
    }

    #[test]
    fn argv_shape() {
        let cancel = crate::util::Cancel::new();
        let req = Request { prompt: "", model: "opus", effort: "high", schema: Some("{}"), raw: None, raw_err: None, cancel: &cancel };
        let argv = Claude::args(&req);
        assert!(argv.contains(&"--tools=Bash,Read,Grep,Glob,WebFetch,WebSearch".to_string()));
        assert_eq!(argv[argv.len() - 6..], ["--model", "opus", "--effort", "high", "--json-schema", "{}"]);
        let at = argv.iter().position(|a| a == "--setting-sources").unwrap();
        assert_eq!(argv[at + 1], "", "a hook in the reviewed checkout must never run");
        let bare = Request { prompt: "", model: "", effort: "", schema: None, raw: None, raw_err: None, cancel: &cancel };
        assert!(!Claude::args(&bare).iter().any(|a| a == "--model" || a == "--json-schema"));
    }
}
