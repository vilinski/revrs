//! The find stage: every roster entry runs its own process and returns structured findings.

use super::limit::Recovery;
use super::{Ctx, Event, K_DEGRADED, K_DONE, K_FINDINGS, K_NOTE, K_RETRIED, K_STARTED, MAX_ATTEMPTS};
use crate::check::quota_group;
use crate::exec::{Request, RunResult};
use crate::finding::{self, Finding, Report, SourceStat, SourceStatus, Stage};
use crate::prompt::{AgentSpec, Runner};
use crate::task;
use crate::util::fmt_duration;
use chrono::{DateTime, Utc};
use std::time::Duration;

/// One agent's outcome. It carries the spec because the report needs the roster entry alongside what
/// the process actually did.
pub(super) struct Source {
    pub spec: AgentSpec,
    pub findings: Vec<Finding>,
    pub stat: SourceStat,
    pub err: Option<String>,
}

impl Source {
    pub fn ok(&self) -> bool {
        self.err.is_none()
    }
}

pub(super) fn run(ctx: &Ctx<'_>) -> Result<Vec<Source>, String> {
    let roster = &ctx.cfg.roster;
    if roster.is_empty() {
        return Err("roster is empty".into());
    }
    // collected in roster order however the agents finish, so two runs of one roster do not produce
    // diff-noisy reports
    let out: Vec<Source> = std::thread::scope(|s| {
        let mut next = 0;
        let handles: Vec<_> = roster
            .iter()
            .map(|spec| {
                let cached = ctx.cfg.reused.as_ref().and_then(|rep| {
                    let stat = crate::reuse::successful(rep, &spec.name)?;
                    let findings =
                        rep.findings.iter().filter(|f| f.sources.as_slice() == std::slice::from_ref(&spec.name)).cloned().collect();
                    Some(Source { spec: spec.clone(), stat: stat.clone(), findings, err: None })
                });
                let index = next;
                next += usize::from(cached.is_none());
                s.spawn(move || {
                    cached.unwrap_or_else(|| {
                        let started = std::time::Instant::now();
                        let mut source = agent(ctx, spec, index);
                        source.stat.duration_ms = super::ms(started);
                        source
                    })
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("an agent thread does not panic")).collect()
    });
    if out.iter().any(Source::ok) {
        return Ok(out);
    }
    // a clean empty report would tell a scripted caller the code is fine
    Err("every source degraded, no review to report".into())
}

/// Runs one roster entry, retrying once when the first launch fails in a way a second might survive.
fn agent(ctx: &Ctx<'_>, spec: &AgentSpec, index: usize) -> Source {
    let cfg = ctx.cfg;
    let mut src = Source {
        spec: spec.clone(),
        findings: vec![],
        err: None,
        stat: SourceStat {
            name: spec.name.clone(),
            lenses: spec.lenses.clone(),
            executor: spec.runner.executor.clone(),
            requested_model: spec.runner.model.clone(),
            moved_from: spec.moved_from.clone(),
            effort: spec.runner.effort.clone(),
            ..Default::default()
        },
    };
    let degrade = |mut src: Source, err: String| {
        ctx.emit(Event::new(K_DEGRADED, &src.spec.name, err.clone()));
        src.err = Some(err);
        src
    };

    let text = match cfg.set.compose_agent(cfg.profile, spec, &cfg.compose) {
        Ok(t) => t,
        Err(e) => {
            if index == 0 {
                // a leader that never launches must not hold the rest of the roster for the whole delay
                ctx.stagger.leader_started();
            }
            return degrade(src, e);
        }
    };
    if let Err(e) = ctx.stagger.acquire(index, &cfg.cancel) {
        return degrade(src, e);
    }
    let mut active = spec.runner.clone();
    let save_prompt = |executor: &str| {
        // archived post-substitution, exactly the bytes the process receives, the executor's own appended
        // contract included: a reflection agent cannot judge a lens it cannot read
        ctx.save(
            &format!("{}/{}.md", task::AGENT_PROMPT_DIR, spec.name),
            format!("{text}{}", ctx.schema_suffix(executor, Stage::Find)).as_bytes(),
        );
    };
    let switch_runner = |src: &mut Source, active: &mut Runner, next: Runner| {
        let executor_changed = active.executor != next.executor;
        if src.stat.moved_from.is_empty() {
            src.stat.moved_from = active.to_string();
        }
        src.stat.executor = next.executor.clone();
        src.stat.requested_model = next.model.clone();
        src.stat.actual_model.clear();
        src.stat.effort = next.effort.clone();
        *active = next;
        if executor_changed {
            save_prompt(&active.executor);
        }
    };
    if let Some(next) = ctx.quota.resolve_initial(&active, &spec.fallbacks, &cfg.cancel) {
        ctx.emit(Event::new(K_NOTE, &spec.name, format!("{active} quota limited, falling back to {next}")));
        switch_runner(&mut src, &mut active, next);
    }
    save_prompt(&active.executor);
    // started means running, and is emitted after the slot is acquired for that reason
    ctx.emit(Event::new(K_STARTED, &spec.name, spec.lenses.join(", ")));

    let mut normal_attempts = 0usize;
    let mut attempt_idx = 0usize;
    let mut waits_done = 0usize;
    let mut tried_groups = vec![quota_group(&active)];
    let fault = loop {
        let result = attempt(ctx, spec, &active, &text, index == 0 && attempt_idx == 0, attempt_idx);
        attempt_idx += 1;
        src.stat.cost.attempt(&result);
        if let Ok(r) = &result {
            src.stat.tokens += r.tokens;
            src.stat.usage.add(r.usage);
            if !r.actual_model.is_empty() {
                src.stat.actual_model = r.actual_model.clone();
            }
        }
        let refused = result.as_ref().is_ok_and(|r| r.sandbox_refused);
        let blind = result.as_ref().is_ok_and(crate::exec::RunResult::blind);
        src.stat.sandbox_refused = refused;
        let judged = judge(&format!("agent {}", spec.name), result);
        // Open the leader gate after recording any rate-limit exhaustion so followers immediately
        // observe the exhausted quota group via `resolve_initial`.
        if index == 0 && !matches!(&judged, Err(f) if f.rate_limited) {
            ctx.stagger.leader_started();
        }
        let fault = match judged {
            Ok(payload) => {
                ctx.stagger.release();
                return match parse(spec, &payload, &cfg.workdir) {
                    // an agent that read nothing found nothing, which is not a clean review
                    Ok(list) if refused && list.is_empty() => degrade(src, could_not_read(&spec.name)),
                    Ok(list) => {
                        ctx.emit(Event::new(K_FINDINGS, &spec.name, "").with(&list));
                        ctx.emit(Event::new(K_DONE, &spec.name, format!("{} findings", list.len())));
                        src.findings = list;
                        src
                    }
                    // a payload that arrived but is not the answer: the process delivered, so a retry
                    // would only pay for the same answer again
                    Err(e) => degrade(src, e),
                };
            }
            // no retry: a relaunch meets the same sandbox
            Err(_) if blind => break could_not_read(&spec.name),
            Err(f) if f.rate_limited => {
                if cfg.cancel.is_set() {
                    if index == 0 {
                        ctx.stagger.leader_started();
                    }
                    break f.reason;
                }
                let recovery = ctx.quota.on_rate_limit(&active, &spec.fallbacks, f.reset_at, &tried_groups, waits_done, &cfg.cancel);
                if index == 0 {
                    ctx.stagger.leader_started();
                }
                match recovery {
                    Recovery::Fallback(next) => {
                        ctx.emit(Event::new(K_NOTE, &spec.name, format!("{active} rate limited, falling back to {next}")));
                        switch_runner(&mut src, &mut active, next);
                        let g = quota_group(&active);
                        if !tried_groups.contains(&g) {
                            tried_groups.push(g);
                        }
                        normal_attempts = 0;
                        continue;
                    }
                    Recovery::Wait { runner: next, wait } => {
                        waits_done += 1;
                        ctx.stagger.release();
                        ctx.emit(Event::new(
                            K_NOTE,
                            &spec.name,
                            format!("rate limited, waiting {} for quota reset (Ctrl-C to cancel)", fmt_duration(wait)),
                        ));
                        let ok = ctx.quota.wait(wait, &cfg.cancel, |rem| {
                            ctx.emit(Event::new(K_NOTE, &spec.name, format!("still waiting for quota reset ({} left)", fmt_duration(rem))));
                        });
                        if !ok {
                            return degrade(src, format!("wait for quota reset: {}", cfg.cancel.cause()));
                        }
                        ctx.quota.clear_group(&next, Utc::now());
                        if next != active {
                            switch_runner(&mut src, &mut active, next);
                        }
                        if let Err(e) = ctx.stagger.acquire(index.max(1), &cfg.cancel) {
                            return degrade(src, e);
                        }
                        normal_attempts = 0;
                        continue;
                    }
                    Recovery::GiveUp(extra) => {
                        if let Some(msg) = extra {
                            ctx.emit(Event::new(K_NOTE, &spec.name, msg));
                        }
                        break f.reason;
                    }
                }
            }
            Err(f) => {
                normal_attempts += 1;
                if !f.retry || cfg.cancel.is_set() || normal_attempts >= MAX_ATTEMPTS {
                    break f.reason;
                }
                f.reason
            }
        };
        // the wait comes before the event, because retries are counted from agent_retried entries: a
        // cancellation while waiting must not record one that never relaunched
        if !retry_pause(ctx) {
            break fault;
        }
        ctx.emit(Event::new(K_RETRIED, &spec.name, fault));
    };
    ctx.stagger.release();
    degrade(src, fault)
}

fn could_not_read(name: &str) -> String {
    format!("agent {name} could not read the change: its sandbox refused to start every command")
}

/// Waits out the retry delay, jittered up to twice its length so agents that failed together do not
/// relaunch in lockstep into the same collision. Returns false when canceled.
fn retry_pause(ctx: &Ctx<'_>) -> bool {
    let d = ctx.cfg.retry_delay;
    if d.is_zero() {
        return true;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.subsec_nanos()).unwrap_or(0);
    let jitter = Duration::from_nanos((d.as_nanos() as u64).saturating_mul(nanos as u64 % 1000) / 1000);
    ctx.cfg.cancel.sleep(d + jitter)
}

/// One launch. A retry writes its own tee file: appending would splice its first line onto the stalled
/// attempt's partial one, and truncating would discard the stream most worth having.
fn attempt(ctx: &Ctx<'_>, spec: &AgentSpec, runner: &Runner, prompt: &str, leader: bool, n: usize) -> Result<RunResult, String> {
    let ext = if runner.executor == "codex" { "log" } else { "jsonl" };
    let suffix = match n {
        0 => String::new(),
        1 => ".retry".into(),
        k => format!(".retry-{k}"),
    };
    let base = format!("{}/{}{suffix}", task::AGENTS_DIR, spec.name);
    let open = |path: String, what: &str| ctx.cfg.archive.writer(&path).map_err(|e| format!("open {what} for {}: {e}", spec.name));
    let raw = open(format!("{base}.{ext}"), "raw output")?;
    // a CLI that fails says why on stderr (codex leaves stdout empty), so the archive keeps it for every one
    let raw_err = std::io::BufWriter::new(open(format!("{base}.stderr.log"), "raw stderr")?);
    let req = Request {
        prompt,
        model: &runner.model,
        effort: &runner.effort,
        schema: Some(finding::schema(Stage::Find)),
        raw: Some(Box::new(raw)),
        raw_err: Some(Box::new(raw_err)),
        cancel: &ctx.cfg.cancel,
    };
    ctx.cfg.runners.get(&runner.executor).run(req, &|kind, text| ctx.forward(&spec.name, leader, kind, text))
}

/// Why an attempt delivered nothing, and whether a second attempt might deliver.
pub(super) struct Fault {
    pub reason: String,
    pub retry: bool,
    pub rate_limited: bool,
    pub reset_at: Option<DateTime<Utc>>,
}

impl From<String> for Fault {
    fn from(reason: String) -> Self {
        Fault { reason, retry: true, rate_limited: false, reset_at: None }
    }
}

/// Judges one attempt of `who`, an agent or a stage as a warning names it. `Ok` carries the payload the process delivered; `Err` is why it delivered none —
/// a stall, a rate limit, a dead process, a transport error, or a clean exit carrying nothing. Every one of
/// those but a rate limit is worth a retry: the limit that refused it still holds seconds later, and a
/// usage limit holds for days. A stall is named first and retried, whatever limit text its output carried.
/// Output present settles it before the exit code is consulted: a watchdog kill reaps by signal, so a
/// complete attempt can exit non-zero.
pub(super) fn judge(who: &str, result: Result<RunResult, String>) -> Result<String, Fault> {
    let res = result?.checked()?;
    if let Some(out) = res.structured.filter(|s| !s.trim().is_empty()) {
        return Ok(out);
    }
    let rate_limited = !res.idle_timed_out && res.rate_limited;
    let retry = !rate_limited;
    let reason = if res.idle_timed_out {
        format!("{who} stalled")
    } else if res.rate_limited {
        format!("{who} rate limited: {}", res.rate_limit)
    } else if res.exit_code != 0 {
        format!("{who} exited {}", res.exit_code)
    } else {
        format!("{who} returned no structured output")
    };
    Err(Fault { reason, retry, rate_limited, reset_at: rate_limited.then_some(res.rate_limit_reset_at).flatten() })
}

/// Turns one agent's structured output into findings, assigning both attribution fields here. `sources`
/// is overwritten with the executing agent's name: a source is a process, and one agent naming itself
/// twice is self-corroboration. `id` is rewritten for the same reason — four agents on one schema each
/// emit "1", and dedupe derives the sources union from the ids it grouped.
fn parse(spec: &AgentSpec, raw: &str, workdir: &std::path::Path) -> Result<Vec<Finding>, String> {
    #[derive(serde::Deserialize)]
    struct Out {
        #[serde(default)]
        findings: Vec<Finding>,
    }
    if !finding::answered(raw, Stage::Find) {
        return Err(format!("agent {} returned no findings object", spec.name));
    }
    let out: Out = serde_json::from_str(raw).map_err(|e| format!("decode findings from {}: {e}", spec.name))?;
    Ok(out
        .findings
        .into_iter()
        .enumerate()
        .map(|(i, mut f)| {
            f.id = format!("{}-{}", spec.name, i + 1);
            f.sources = vec![spec.name.clone()];
            // a lens the agent was never given is noise; none left falls back to its full set, which
            // raised the finding by definition
            f.lenses.retain(|l| spec.lenses.contains(l));
            if f.lenses.is_empty() {
                f.lenses = spec.lenses.clone();
            }
            // only the three kinds the schema names survive; the default says nothing
            if f.kind != finding::KIND_QUESTION && f.kind != finding::KIND_PRE_EXISTING {
                f.kind.clear();
            }
            (f.verdict, f.reason, f.fp, f.status, f.anchor) = Default::default();
            f.also.clear();
            // two agents must spell one file one way, or nothing downstream sees that they agree
            f.file = normalize(&f.file, workdir);
            (f.line, f.end_line, f.confidence) = (f.line.max(0), f.end_line.max(0), f.confidence.clamp(0, 100));
            f
        })
        .collect())
}

/// One spelling per file: relative to the working directory, forward slashes, no leading `./`.
fn normalize(file: &str, workdir: &std::path::Path) -> String {
    let mut f = file.trim().replace('\\', "/");
    if let Some(rest) = f.strip_prefix(&format!("{}/", workdir.display())) {
        f = rest.to_string();
    }
    while let Some(rest) = f.strip_prefix("./") {
        f = rest.to_string();
    }
    f
}

/// Assembles the passthrough report, which is what makes `--no-dedupe` work at this stage.
pub(super) fn report(sources: &[Source]) -> Report {
    let mut rep = Report { sources: SourceStatus { expected: sources.len(), ..Default::default() }, ..Default::default() };
    for s in sources {
        let mut stat = s.stat.clone();
        stat.raised = s.findings.len();
        stat.degraded = !s.ok();
        stat.reason = s.err.clone().unwrap_or_default();
        rep.stats.cost.add(stat.cost);
        rep.stats.tokens += stat.tokens;
        if stat.degraded {
            rep.sources.degraded.push(s.spec.name.clone());
        } else {
            rep.sources.reported += 1;
            if stat.sandbox_refused {
                rep.warnings.push(format!("{}, so check its findings against the code", could_not_read(&s.spec.name)));
            }
            rep.findings.extend(s.findings.iter().cloned());
        }
        rep.sources.agents.push(stat);
    }
    rep
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::Runner;

    fn spec() -> AgentSpec {
        AgentSpec { name: "bugs+impl".into(), lenses: vec!["bugs".into(), "impl".into()], runner: Runner::default(), ..Default::default() }
    }

    #[test]
    fn attribution_is_assigned_here_never_by_the_model() {
        let raw = r#"{"findings":[
            {"id":"1","file":"a.go","line":3,"severity":"major","confidence":80,"title":"t","body":"b",
             "lenses":["bugs","made-up"],"sources":["a","b","c"],"verdict":"confirmed","kind":"question"},
            {"file":"b.go","line":1,"severity":"minor","confidence":40,"title":"u","body":"c","lenses":[],"kind":"whatever"}]}"#;
        let got = parse(&spec(), raw, std::path::Path::new("/w")).unwrap();
        assert_eq!(got[0].id, "bugs+impl-1");
        assert_eq!(got[0].sources, vec!["bugs+impl"]);
        assert_eq!(got[0].lenses, vec!["bugs"]);
        assert_eq!((got[0].verdict.as_str(), got[0].kind.as_str()), ("", "question"));
        assert_eq!(got[1].lenses, vec!["bugs", "impl"]);
        assert_eq!(got[1].kind, "");
        assert!(parse(&spec(), r#"{"findings":[]}"#, std::path::Path::new("/w")).unwrap().is_empty(), "an empty list is an answer");
        let odd = r#"{"findings":[{"file":"./src/a.go","line":-4,"confidence":140,"also":["x:1"]},{"file":"/w/src/a.go"},{"file":" src\\a.go "}]}"#;
        let got = parse(&spec(), odd, std::path::Path::new("/w")).unwrap();
        assert!(got.iter().all(|f| f.file == "src/a.go"), "one file, one spelling");
        assert_eq!((got[0].line, got[0].confidence, got[0].also.len()), (0, 100, 0));
        assert!(parse(&spec(), r#"{"result":"something else"}"#, std::path::Path::new("/w")).is_err(), "another shape is not");
    }

    #[test]
    fn fault_judgement() {
        let r = |f: fn(&mut RunResult)| {
            let mut r = RunResult::default();
            f(&mut r);
            judge("a", Ok(r)).map_err(|f| f.reason)
        };
        let retry = |r: RunResult| judge("a", Ok(r)).err().unwrap().retry;
        assert!(r(|r| r.structured = Some("{}".into())).is_ok());
        // a stall or a kill that nonetheless carried the answer delivered
        assert!(r(|r| (r.structured, r.idle_timed_out, r.exit_code) = (Some("{}".into()), true, -1)).is_ok());
        assert!(r(|r| r.idle_timed_out = true).unwrap_err().contains("stalled"));
        assert!(r(|r| (r.rate_limited, r.rate_limit) = (true, "rejected".into())).unwrap_err().contains("rate limited"));
        assert!(r(|r| r.exit_code = 2).unwrap_err().contains("exited 2"));
        assert!(r(|_| {}).unwrap_err().contains("no structured output"));
        let transport = judge("a", Err("transport".into())).err().unwrap();
        assert_eq!((transport.reason.as_str(), transport.retry), ("transport", true));
        // only a limit stops the retry; every other fault above is worth a second attempt
        assert!(!retry(RunResult { rate_limited: true, ..Default::default() }));
        assert!(retry(RunResult { exit_code: 1, idle_timed_out: true, ..Default::default() }));
        assert!(retry(RunResult { exit_code: 2, ..Default::default() }));
        // a stall is reported as a stall and retried as one, whatever limit text its output happened to carry
        assert!(retry(RunResult { rate_limited: true, idle_timed_out: true, ..Default::default() }));
    }
}
