//! Orchestrates the three review stages — find, dedupe, verify — over a roster of supervised model
//! processes.
//!
//! It is headless: it emits typed events on a channel and never touches a terminal or a concrete
//! executor. Everything that reaches the outside world arrives through [`Config`].

pub mod anchor;
mod dedupe;
mod find;
pub mod limit;
mod verify;

use crate::archive::Archive;
use crate::exec::{EvKind, Fleet};
use crate::finding::{Finding, Report, Scope, Stage, StageRun};
use crate::prompt::{AgentSpec, Compose, Profile, Set};
use crate::task;
use crate::util::Cancel;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// One launch plus one retry. A second failure degrades the source and the run continues, because one
/// flaky agent must not waste every other agent's work.
const MAX_ATTEMPTS: usize = 2;

/// Everything the pipeline takes from its surroundings. Idle and hard timeouts are absent on purpose:
/// they reach the executors through their own options, built by the composition root.
pub struct Config<'a> {
    pub runners: &'a Fleet,
    pub archive: &'a Archive,
    pub set: &'a Set,
    pub profile: &'a Profile,
    pub reused: Option<Report>,
    pub roster: Vec<AgentSpec>,
    /// Lines the log opens with, after the resolved launch: what `--only` moved.
    pub notes: Vec<String>,
    pub compose: Compose,
    pub task: String,
    pub round: String,
    pub scope_path: String,
    pub workdir: PathBuf,
    pub no_dedupe: bool,
    pub no_verify: bool,
    pub no_check: bool,
    pub preserve_api_key: bool,
    pub on_limit: crate::cli::OnLimit,
    pub max_wait: Duration,
    pub preflight_wait: Duration,
    pub quota_threshold: f64,
    pub fallback_candidates: Vec<crate::prompt::Runner>,
    pub allowed_executors: Vec<String>,
    /// Whether the executors append the narration contract; decides what the archived prompt holds.
    pub narrate: bool,
    pub stagger_delay: Duration,
    /// Waited out before an agent's one retry, jittered up to twice this.
    pub retry_delay: Duration,
    pub max_parallel: usize,
    pub verify_groups: usize,
    /// Findings below this severity skip verification and are reported unverified. Empty verifies all.
    pub verify_floor: String,
    pub cancel: Cancel,
}

/// One thing that happened during a run. `agent` names the process it came from so a renderer routes on
/// the name rather than inferring an owner from the text.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub agent: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stage: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<Finding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<Launch>,
    pub at: DateTime<Utc>,
}

impl Event {
    pub fn new(kind: &'static str, agent: &str, text: impl Into<String>) -> Self {
        Event { kind, agent: agent.into(), stage: String::new(), text: text.into(), findings: vec![], launch: None, at: Utc::now() }
    }
    fn stage(name: &str) -> Self {
        Event { stage: name.into(), ..Event::new(K_STAGE, "", "") }
    }
    fn with(mut self, findings: &[Finding]) -> Self {
        self.findings = findings.to_vec();
        self
    }
}

// Event kinds, as written into events.jsonl. `agent_activity` is what a model
// said — durable; `agent_progress` is what it is doing right now — a tool name, transient.
pub const K_STARTED: &str = "agent_started";
pub const K_ACTIVITY: &str = "agent_activity";
pub const K_PROGRESS: &str = "agent_progress";
pub const K_STATE: &str = "agent_state";
pub const K_DONE: &str = "agent_done";
pub const K_RETRIED: &str = "agent_retried";
pub const K_DEGRADED: &str = "agent_degraded";
pub const K_FINDINGS: &str = "findings";
pub const K_DROPPED: &str = "dropped";
pub const K_STAGE: &str = "stage";
pub const K_RATE_LIMIT: &str = "rate_limit";
pub const K_CANCELED: &str = "run_canceled";
pub const K_RESOLVED: &str = "resolved";
/// Something the run decided on its own that changes how the report should be read.
pub const K_NOTE: &str = "note";

/// What a run resolved before its first stage. It reaches the event archive at the top of the run, so a
/// round whose manifest stays empty still records it.
#[derive(Debug, Clone, Serialize)]
pub struct Launch {
    pub task: String,
    pub round: String,
    pub profile: LaunchPrompt,
    pub stages: Vec<LaunchPrompt>,
    pub agents: Vec<LaunchAgent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lenses: Vec<LaunchPrompt>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct LaunchPrompt {
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub runner: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub layer: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LaunchAgent {
    pub name: String,
    pub runner: String,
    pub lenses: Vec<String>,
}

/// Shared by every stage: the configuration, the event log and the sticky archive failure.
struct Ctx<'a> {
    cfg: &'a Config<'a>,
    tx: Mutex<Sender<Event>>,
    log: Mutex<Option<File>>,
    /// The first archive failure. A half-written archive fails the run: a report next to one reads as complete.
    err: Mutex<Option<String>>,
    stagger: Stagger,
    quota: limit::QuotaGuard,
}

impl Ctx<'_> {
    /// Records the event in the archive first and synchronously, then offers it to the renderer. That
    /// ordering is what makes events.jsonl complete whatever the display does.
    fn emit(&self, ev: Event) {
        if let Some(f) = self.log.lock().unwrap().as_mut() {
            let line = serde_json::to_string(&ev).expect("an event is plain data");
            if let Err(e) = writeln!(f, "{line}") {
                self.fail(format!("archive event: {e}"));
            }
        }
        let _ = self.tx.lock().unwrap().send(ev);
    }

    fn save(&self, name: &str, data: &[u8]) {
        if let Err(e) = self.cfg.archive.write(name, data) {
            self.fail(e);
        }
    }

    fn fail(&self, err: String) {
        self.err.lock().unwrap().get_or_insert(err);
    }

    /// An executor event, tagged with the agent that produced it. `first` fires on model output alone:
    /// anything a process emits before reaching a model would open the stagger gate with nothing
    /// proved about auth or quota.
    fn forward(&self, agent: &str, leader: bool, kind: EvKind, text: String) {
        if leader && matches!(kind, EvKind::Activity | EvKind::Progress) {
            self.stagger.leader_started();
        }
        let kind = match kind {
            EvKind::Activity => K_ACTIVITY,
            // an exit code is a status detail, never a log line
            EvKind::Progress | EvKind::Finished => K_PROGRESS,
            EvKind::RateLimit => K_RATE_LIMIT,
            EvKind::Info => K_STATE,
        };
        self.emit(Event::new(kind, agent, text));
    }

    /// Archives a prompt post-substitution, exactly the bytes the process receives, the executor's own
    /// appended contract included: a reflection agent cannot judge a lens it cannot read.
    fn save_prompt(&self, path: &str, text: &str, executor: &str, stage: Stage) {
        let contract = crate::exec::appended(executor, Some(crate::finding::schema(stage)), self.cfg.narrate);
        self.save(path, format!("{text}{contract}").as_bytes());
    }
}

/// Releases agents onto the runners and caps how many run at once. The agent at index 0 goes
/// immediately; every other waits until that leader produces real activity or the delay elapses. The
/// gate latches open on either path and never re-arms, which lets one instance serve every stage.
struct Stagger {
    open: Mutex<bool>,
    slots: Mutex<usize>,
    gate: Condvar,
    freed: Condvar,
    deadline: Instant,
    cap: usize,
}

impl Stagger {
    fn new(delay: Duration, cap: usize) -> Self {
        Stagger {
            open: Mutex::new(delay.is_zero()),
            slots: Mutex::new(0),
            gate: Condvar::new(),
            freed: Condvar::new(),
            deadline: Instant::now() + delay,
            cap,
        }
    }

    fn leader_started(&self) {
        *self.open.lock().unwrap() = true;
        self.gate.notify_all();
    }

    /// Takes a slot, blocking until the gate is open and the parallel cap allows one more. Only a
    /// successful acquire may be paired with `release`.
    fn acquire(&self, index: usize, cancel: &Cancel) -> Result<(), String> {
        const TICK: Duration = Duration::from_millis(50);
        if index != 0 {
            let mut open = self.open.lock().unwrap();
            while !*open {
                if Instant::now() >= self.deadline {
                    *open = true;
                    self.gate.notify_all();
                    break;
                }
                if cancel.is_set() {
                    return Err(format!("wait for stagger release: {}", cancel.cause()));
                }
                open = self.gate.wait_timeout(open, TICK).unwrap().0;
            }
        }
        let mut used = self.slots.lock().unwrap();
        while self.cap > 0 && *used >= self.cap {
            if cancel.is_set() {
                return Err(format!("wait for a parallel slot: {}", cancel.cause()));
            }
            used = self.freed.wait_timeout(used, TICK).unwrap().0;
        }
        *used += 1;
        Ok(())
    }

    fn release(&self) {
        *self.slots.lock().unwrap() -= 1;
        self.freed.notify_all();
    }
}

/// Runs the stages and returns the report. A failed archive write comes back as an error rather than a
/// logged warning.
pub fn run(cfg: &Config<'_>, tx: Sender<Event>) -> Result<Report, String> {
    let log = cfg.archive.writer(task::EVENTS_FILE);
    let ctx = Ctx {
        cfg,
        tx: Mutex::new(tx),
        err: Mutex::new(log.as_ref().err().cloned()),
        log: Mutex::new(log.ok()),
        stagger: Stagger::new(cfg.stagger_delay, cfg.max_parallel),
        quota: limit::QuotaGuard::new(limit::Settings {
            policy: cfg.on_limit,
            max_wait: cfg.max_wait,
            preflight_wait: cfg.preflight_wait,
            threshold: cfg.quota_threshold,
            profile_candidates: cfg.fallback_candidates.clone(),
            allowed_executors: cfg.allowed_executors.clone(),
            no_check: cfg.no_check,
            workdir: cfg.workdir.clone(),
            preserve_api_key: cfg.preserve_api_key,
        }),
    };
    let out = stages(&ctx);
    if let Some(f) = ctx.log.lock().unwrap().as_mut() {
        if let Err(e) = f.flush() {
            ctx.fail(format!("close {}: {e}", task::EVENTS_FILE));
        }
    }
    let archive_err = ctx.err.lock().unwrap().clone();
    match (out, archive_err) {
        (Err(e), _) => Err(e),
        (Ok(_), Some(e)) => Err(e),
        (Ok(rep), None) => Ok(rep),
    }
}

fn stages(ctx: &Ctx<'_>) -> Result<Report, String> {
    let cfg = ctx.cfg;
    let started = Utc::now();
    ctx.emit(Event { launch: Some(launch(cfg)), ..Event::new(K_RESOLVED, "", "") });
    for note in &cfg.notes {
        ctx.emit(Event::new(K_NOTE, "", note.clone()));
    }
    // checked after a stage returns and before its error: find still succeeds when one source finished
    // before the cancel, and verify absorbs one as degraded groups, so neither says the run was stopped
    let canceled = |stage: &str| -> Result<(), String> {
        if !cfg.cancel.is_set() {
            return Ok(());
        }
        let cause = cfg.cancel.cause();
        ctx.emit(Event { stage: stage.into(), ..Event::new(K_CANCELED, "", cause) });
        Err(format!("review canceled during {stage}: {cause}"))
    };
    let snapshot = |name: &str, rep: &Report| ctx.save(name, rep.json().as_bytes());
    canceled("find")?;

    // find
    ctx.emit(Event::stage("find"));
    let at = Instant::now();
    let found = find::run(ctx);
    canceled("find")?;
    let mut sources = found?;
    // find finishing is a stronger proof than the gate's own signal: at least one process ran to
    // completion, so no later stage may wait on a leader that has already come and gone
    ctx.stagger.leader_started();
    let tally = anchor::check_all(&cfg.workdir, sources.iter_mut().flat_map(|s| s.findings.iter_mut()));
    if let Some(text) = tally.summary() {
        ctx.emit(Event::new(K_NOTE, "", text));
    }
    let mut rep = find::report(&sources);
    // find records no runner: it has one per roster entry, and those are the per-agent rows
    rep.stats.stages.push(StageRun {
        name: "find".into(),
        cost: rep.stats.cost,
        duration_ms: ms(at),
        tokens: rep.stats.tokens,
        ..Default::default()
    });
    snapshot(task::FOUND_FILE, &rep);

    // dedupe; --no-dedupe runs no model and still sorts each finding into the list its finder named,
    // so a question never reaches a verifier as if it were a defect
    if cfg.no_dedupe {
        let out = dedupe::ungrouped(&sources);
        (rep.findings, rep.open_questions, rep.pre_existing) = (out.findings, out.open_questions, out.pre_existing);
    } else {
        ctx.emit(Event::stage("dedupe"));
        let at = Instant::now();
        let out = dedupe::run(ctx, &sources);
        canceled("dedupe")?;
        let out = out?;
        (rep.findings, rep.open_questions, rep.pre_existing) = (out.findings, out.open_questions, out.pre_existing);
        rep.warnings.extend(out.warning);
        rep.stats.add_stage(StageRun { name: "dedupe".into(), duration_ms: ms(at), ..out.stage });
        snapshot(task::DEDUPED_FILE, &rep);
    }

    // verify; --no-verify marks every finding unverified rather than letting an empty verdict read as checked
    if cfg.no_verify {
        rep.findings.iter_mut().for_each(|f| f.verdict = crate::finding::UNVERIFIED.into());
    } else {
        ctx.emit(Event::stage("verify"));
        let at = Instant::now();
        let stage = verify::run(ctx, &mut rep);
        canceled("verify")?;
        let stage = stage?;
        rep.stats.add_stage(StageRun { name: "verify".into(), duration_ms: ms(at), ..stage });
        snapshot(task::VERIFIED_FILE, &rep);
    }

    rep.scope = Scope { task: cfg.task.clone(), round: cfg.round.clone(), scope_path: cfg.scope_path.clone() };
    rep.stats.started_at = started;
    rep.stats.finished_at = Utc::now();
    rep.stats.duration_ms = (rep.stats.finished_at - started).num_milliseconds();
    Ok(rep)
}

fn ms(at: Instant) -> i64 {
    at.elapsed().as_millis() as i64
}

/// Records what this run resolved before any stage starts. A stage that will not run keeps its row,
/// marked skipped, so the record never reads as one that forgot a stage.
fn launch(cfg: &Config<'_>) -> Launch {
    let row = |name: &str, rel: String| {
        let origin = cfg.set.origin(&rel);
        LaunchPrompt {
            name: name.to_string(),
            layer: origin.as_ref().map(|o| o.layer.to_string()).unwrap_or_default(),
            source: origin.map(|o| o.source).unwrap_or_default(),
            ..Default::default()
        }
    };
    let mut out = Launch {
        task: cfg.task.clone(),
        round: cfg.round.clone(),
        profile: row(&cfg.profile.name, format!("profiles/{}.md", cfg.profile.name)),
        stages: vec![],
        agents: vec![],
        lenses: vec![],
    };
    for (name, skip) in [("dedupe", cfg.no_dedupe), ("verify", cfg.no_verify)] {
        let mut r = row(name, format!("stages/{name}.md"));
        r.skipped = skip;
        if !skip {
            r.runner = cfg.set.resolve_stage(cfg.profile, name).map(|(_, run)| run.to_string()).unwrap_or_default();
        }
        out.stages.push(r);
    }
    for spec in &cfg.roster {
        let runner = cfg
            .reused
            .as_ref()
            .and_then(|rep| crate::reuse::successful(rep, &spec.name))
            .map(|stat| format!("reused from {}", stat.reused_from))
            .unwrap_or_else(|| spec.runner.to_string());
        out.agents.push(LaunchAgent { name: spec.name.clone(), runner, lenses: spec.lenses.clone() });
        for lens in &spec.lenses {
            let r = row(lens, format!("lenses/{lens}.md"));
            if r.layer != "embedded" && !out.lenses.iter().any(|l| &l.name == lens) {
                out.lenses.push(r);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stagger_releases_on_leader_or_deadline_and_caps_parallelism() {
        let cancel = Cancel::new();
        let s = Stagger::new(Duration::from_secs(60), 2);
        s.acquire(0, &cancel).unwrap(); // the leader never waits
        std::thread::scope(|sc| {
            let t = sc.spawn(|| s.acquire(1, &cancel));
            std::thread::sleep(Duration::from_millis(120));
            assert!(!t.is_finished(), "a follower waits for the leader");
            s.leader_started();
            t.join().unwrap().unwrap();
            let third = sc.spawn(|| s.acquire(2, &cancel));
            std::thread::sleep(Duration::from_millis(120));
            assert!(!third.is_finished(), "the cap holds a third agent back");
            s.release();
            third.join().unwrap().unwrap();
        });
        let timed = Stagger::new(Duration::from_millis(100), 0);
        let t = Instant::now();
        timed.acquire(3, &cancel).unwrap();
        assert!(t.elapsed() >= Duration::from_millis(90));
        let stuck = Stagger::new(Duration::from_secs(60), 0);
        cancel.cancel();
        assert!(stuck.acquire(1, &cancel).is_err());
        assert!(Stagger::new(Duration::ZERO, 0).acquire(1, &Cancel::new()).is_ok());
    }
}
