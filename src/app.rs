//! The composition root: parses the command line, runs a subcommand or a review, and maps the outcome
//! to an exit code.
//!
//! Findings go to stdout, everything else to stderr. The subcommands print JSON on stdout and exit
//! before any pipeline or archive exists, so there is no report for them to collide with.

use crate::archive::{self, Archive};
use crate::check;
use crate::cli::{self, Cli, Cmd, Knobs};
use crate::exec::{Fleet, Opts};
use crate::finding::{Report, StageRun};
use crate::pipeline;
use crate::progress::Progress;
use crate::prompt::{self, AgentSpec, Compose, Profile, Runner, Set};
use crate::task;
use crate::util::{Cancel, fmt_duration};
use clap::Parser;
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::{Duration, Instant};

/// How long the rest of the roster waits for the first agent to show life before starting anyway.
const STAGGER_DELAY: Duration = Duration::from_secs(30);

/// Exit codes: 0 no findings at or above the gate, 1 findings, 2 tool error, 3 no findings at the gate but
/// a source degraded, so the review is partial.
pub fn main() -> i32 {
    let cli = Cli::parse();
    match dispatch(&cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            2
        }
    }
}

fn print_json(v: &impl serde::Serialize) -> Result<i32, String> {
    let text = serde_json::to_string_pretty(v).map_err(|e| format!("encode payload: {e}"))?;
    writeln!(std::io::stdout(), "{text}").map_err(|e| format!("write stdout: {e}"))?;
    Ok(0)
}

/// Runs one invocation: a subcommand, or a review.
fn dispatch(cli: &Cli) -> Result<i32, String> {
    if let Some(Cmd::Offline { image }) = &cli.cmd {
        let findings = crate::offline::run(image)?;
        print_json(&json!({"findings": findings}))?;
        return Ok(i32::from(!findings.is_empty()));
    }
    let knobs = Knobs::resolve(cli)?;
    let tasks_dir = Path::new(knobs.get("tasks-dir"));
    let load = || Set::load(knobs.project_dir.as_deref(), Some(&knobs.user_dir)).map_err(|e| format!("load prompts: {e}"));

    match cli.cmd {
        Some(Cmd::Init) => return print_json(&init(&load()?)?),
        Some(Cmd::Config) => return print_json(&catalog(cli, &knobs, &load()?)),
        Some(Cmd::Check) => return check_only(cli, &knobs, &load()?),
        Some(Cmd::New) => {
            let (t, r) = (cli.task.as_deref().ok_or("--task is required")?, cli.round.as_deref().ok_or("--round is required")?);
            return print_json(&task::scaffold(tasks_dir, t, r)?);
        }
        Some(Cmd::Stats) => return print_json(&archive::stats(tasks_dir, cli.task.as_deref())?),
        Some(Cmd::Cleanup) => return print_json(&archive::cleanup(tasks_dir, cli.task.as_deref().ok_or("--task is required")?)?),
        Some(Cmd::Offline { .. }) => unreachable!(),
        None => {}
    }
    review(cli, &knobs, &load()?)
}

/// Every runner this review would start: those of `roster` without the `reused` agents, and those of the stages
/// that can run. The findings of one agent have nothing to be grouped with, so its dedupe starts no CLI.
fn runners(cli: &Cli, set: &Set, profile: &Profile, roster: &[AgentSpec], reused: impl Fn(&str) -> bool) -> Result<Vec<Runner>, String> {
    let mut out: Vec<Runner> = roster.iter().filter(|a| !reused(&a.name)).map(|a| a.runner.clone()).collect();
    out.extend(stage_runners(cli, set, profile, roster)?);
    Ok(out)
}

/// The runners of the stages that can run.
fn stage_runners(cli: &Cli, set: &Set, profile: &Profile, roster: &[AgentSpec]) -> Result<Vec<Runner>, String> {
    [("dedupe", cli.no_dedupe || roster.len() < 2), ("verify", cli.no_verify)]
        .into_iter()
        .filter(|(_, skipped)| !skipped)
        .map(|(stage, _)| Ok(set.resolve_stage(profile, stage)?.1))
        .collect()
}

/// The runners this review would start with `--only` set to `only`, or `None` when that is no valid run.
fn runners_with_only(cli: &Cli, set: &Set, authored: &Profile, only: &[String], reused: impl Fn(&str) -> bool) -> Option<Vec<Runner>> {
    let (moved, _) = authored.only(only).ok()?;
    let roster = set.roster(&moved, &list(&cli.lenses)).ok()?;
    runners(cli, set, &moved, &roster, reused).ok()
}

/// The executors that can work, when some of `checked` (the answers for the runners `asked`) cannot and
/// `--only` with the rest is a valid run. When no `--only` of `checked` gives a review that can work, `ask`
/// checks the other executors of the authored profile: a review cut to some lenses checks only their CLIs,
/// but `--only` can move it to any CLI of the profile.
fn able(
    authored: &Profile,
    asked: &[Runner],
    checked: &[check::Status],
    threshold: f64,
    would_run: impl Fn(&[String]) -> Option<Vec<Runner>>,
    mut ask: impl FnMut(&[Runner]) -> Vec<check::Status>,
) -> Vec<String> {
    if checked.iter().all(|s| s.problem.is_none()) {
        return vec![];
    }
    let mut known: Vec<(Runner, bool)> = asked.iter().map(|r| (r.clone(), works(r, checked, threshold))).collect();
    let first = offer(&checked.iter().collect::<Vec<_>>(), threshold, &mut known, &would_run, &mut ask);
    let others: Vec<Runner> = authored.runners().filter(|r| !checked.iter().any(|s| s.executor == r.executor)).cloned().collect();
    if !first.is_empty() || others.is_empty() {
        return first;
    }
    let more = ask(&others);
    known.extend(others.into_iter().map(|r| {
        let ok = works(&r, &more, threshold);
        (r, ok)
    }));
    let all: Vec<&check::Status> = checked.iter().chain(&more).collect();
    offer(&all, threshold, &mut known, &would_run, &mut ask)
}

/// The executors of `all` that can work, when the review that `--only` with them starts can work too. That
/// review moves runners to models of the authored profile, and a limit can hold one model only, so a model
/// that is not in `known` (each runner asked so far and whether it can work) is asked first.
fn offer(
    all: &[&check::Status],
    threshold: f64,
    known: &mut Vec<(Runner, bool)>,
    would_run: &impl Fn(&[String]) -> Option<Vec<Runner>>,
    ask: &mut impl FnMut(&[Runner]) -> Vec<check::Status>,
) -> Vec<String> {
    let same = |a: &Runner, b: &Runner| a.executor == b.executor && a.model == b.model;
    let able: Vec<String> = all.iter().filter(|s| s.problem.is_none()).map(|s| s.executor.clone()).collect();
    let Some(runs) = (!able.is_empty()).then(|| would_run(&able)).flatten() else {
        return vec![];
    };
    let new: Vec<Runner> = runs.iter().filter(|r| !known.iter().any(|(k, _)| same(k, r))).cloned().collect();
    if !new.is_empty() {
        let said = ask(&new);
        known.extend(new.into_iter().map(|r| {
            let ok = works(&r, &said, threshold);
            (r, ok)
        }));
    }
    if runs.iter().all(|r| known.iter().any(|(k, ok)| *ok && same(k, r))) { able } else { vec![] }
}

/// What the executor of `runner` said about itself.
fn status_of<'a>(statuses: &'a [check::Status], runner: &Runner) -> Option<&'a check::Status> {
    statuses.iter().find(|s| s.executor == runner.executor)
}

/// Whether `runner` reported no problem in `said` at `threshold`.
fn works<'a>(runner: &Runner, said: impl IntoIterator<Item = &'a check::Status>, threshold: f64) -> bool {
    said.into_iter().any(|s| s.executor == runner.executor && s.problem_for(&runner.model, threshold).is_none())
}

/// `revrs check`: what the check before a review finds, without the review.
fn check_only(cli: &Cli, knobs: &Knobs, set: &Set) -> Result<i32, String> {
    let authored = set.profile(knobs.get("profile")).map_err(|e| format!("resolve profile: {e}"))?;
    let (profile, _) = authored.only(&list(&cli.only))?;
    let roster = set.roster(&profile, &list(&cli.lenses)).map_err(|e| format!("resolve roster: {e}"))?;
    let starts = runners(cli, set, &profile, &roster, |_| false)?;
    let cancel = interruptible()?;
    let workdir = cli::resolve_workdir(cli.workdir.as_deref())?;
    let threshold = knobs.quota_threshold;
    let ask = |runners: &[Runner]| check::executors(runners, &workdir, cli.preserve_api_key, threshold, &cancel);
    let checked = ask(&starts);
    let would_run = |only: &[String]| runners_with_only(cli, set, authored, only, |_| false);
    let only = able(authored, &starts, &checked, threshold, would_run, ask);
    if cancel.is_set() {
        return Err(cancel.cause().into());
    }
    let ready = checked.iter().all(|s| s.problem.is_none());
    print_json(&json!({"profile": profile.name, "ready": ready, "executors": checked, "only": only}))?;
    Ok(if ready { 0 } else { 2 })
}

/// Children are started in their own sessions, so the terminal never signals them: an interrupt has to
/// cancel the run, or every model CLI and everything it spawned keeps running unsupervised.
fn interruptible() -> Result<Cancel, String> {
    let cancel = Cancel::new();
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(sig, cancel.flag()).map_err(|e| format!("install signal handler: {e}"))?;
    }
    Ok(cancel)
}

fn review(cli: &Cli, knobs: &Knobs, set: &Set) -> Result<i32, String> {
    let tasks_dir = Path::new(knobs.get("tasks-dir"));
    let (task_name, round) = (cli.task.clone().ok_or("--task is required")?, cli.round.clone().unwrap_or_default());
    let rc = cli::resolve_context(cli, tasks_dir)?;
    let authored = set.profile(knobs.get("profile")).map_err(|e| format!("resolve profile: {e}"))?;
    let only_filter = list(&cli.only);
    let (mut profile, mut stage_moves) = authored.only(&only_filter)?;
    let mut roster = set.roster(&profile, &list(&cli.lenses)).map_err(|e| format!("resolve roster: {e}"))?;
    let watched = std::io::stderr().is_terminal();
    // Full progress also asks the model to narrate its work.
    let narrate = match knobs.get("progress") {
        "full" => true,
        "brief" => false,
        _ => watched,
    };
    let key = crate::reuse::identity(cli, &rc, knobs, set, narrate)?;
    let reused = crate::reuse::load(cli, &rc, &key)?;
    let cached = |name: &str| reused.as_ref().and_then(|r| crate::reuse::successful(r, name));
    // resolved before this round is claimed, so the round being written is never in its own inventory
    let prior = archive::prior_rounds(&rc.task_dir).map_err(|e| format!("read prior rounds: {e}"))?;
    let cancel = interruptible()?;
    let threshold = knobs.quota_threshold;
    let allowed_exec = |r: &Runner| only_filter.is_empty() || only_filter.contains(&r.executor);
    let profile_candidates = authored.fallback_candidates(allowed_exec);
    // checked before the round is claimed, so the same round can start once the cause is gone
    let mut preflight_statuses: Vec<check::Status> = Vec::new();
    let mut preflight_wait = Duration::ZERO;
    if !cli.no_check {
        // a round that cannot be claimed says so itself: the message below calls the round unused
        archive::free(&rc.task_dir.join(&round))?;
        let out = preflight(cli, knobs, set, authored, profile, roster, &profile_candidates, &rc.workdir, &round, &cancel, |name| {
            cached(name).is_some()
        })?;
        profile = out.profile;
        roster = out.roster;
        stage_moves.extend(out.stage_moves);
        preflight_statuses = out.statuses;
        preflight_wait = out.wait_spent;
    }
    let active_agent_runners: Vec<Runner> = roster.iter().filter(|a| cached(&a.name).is_none()).map(|a| a.runner.clone()).collect();
    let active_stage_runners = stage_runners(cli, set, &profile, &roster)?;
    let mut moves: Vec<String> =
        check::quota_summary(&active_agent_runners, &active_stage_runners, &preflight_statuses).into_iter().collect();
    moves.extend(
        roster
            .iter()
            .filter(|a| cached(&a.name).is_none() && !a.moved_from.is_empty())
            .map(|a| format!("agent {}: {} {}, runs on {}", a.name, a.moved_from, a.moved_reason, a.runner))
            .chain(roster.iter().filter_map(|a| cached(&a.name).map(|s| format!("agent {} reused from {}", a.name, s.reused_from))))
            .chain(stage_moves),
    );
    let profile = &profile;
    let arc = Archive::new(tasks_dir, &task_name, &round).map_err(|e| format!("open run archive: {e}"))?;

    // the snapshot is the first post-claim artifact; the bytes are copied so the archive holds what
    // calibrated this round even after the project file changes
    if let Some(src) = &rc.profile_source {
        let body = std::fs::read(src).map_err(|e| format!("read project profile {}: {e}", src.display()))?;
        arc.write(task::PROFILE_SNAPSHOT_FILE, &body)?;
    }

    let fleet = Fleet::new(
        Opts {
            idle_timeout: knobs.idle_timeout,
            hard_timeout: knobs.hard_timeout,
            codex_sandbox: knobs.get("codex-sandbox").to_string(),
            workdir: rc.workdir.clone(),
            preserve_api_key: cli.preserve_api_key,
            narrate,
        },
        knobs.quiet_idle(),
    );
    let floor = knobs.get("verify-floor");
    let cfg = pipeline::Config {
        runners: &fleet,
        archive: &arc,
        set,
        profile,
        reused,
        roster: roster.clone(),
        notes: moves,
        compose: Compose { vars: rc.vars(), history: if key.is_some() { String::new() } else { archive::history(&rc.task_dir, &prior) } },
        task: task_name,
        round,
        scope_path: rc.scope.display().to_string(),
        workdir: rc.workdir.clone(),
        no_dedupe: cli.no_dedupe,
        no_verify: cli.no_verify,
        no_check: cli.no_check,
        preserve_api_key: cli.preserve_api_key,
        on_limit: knobs.on_limit,
        max_wait: knobs.max_wait,
        preflight_wait,
        quota_threshold: threshold,
        fallback_candidates: profile_candidates,
        allowed_executors: only_filter,
        narrate,
        stagger_delay: STAGGER_DELAY,
        // the floor an agent waits before its one retry, jittered up to twice that: a relaunch in the same
        // instant as the failure meets whatever transient condition killed it
        retry_delay: crate::util::parse_duration(&cli.retry_delay).map_err(|e| format!("--retry-delay: {e}"))?,
        max_parallel: knobs.max_parallel,
        verify_groups: knobs.verify_groups,
        verify_floor: if floor == "none" { String::new() } else { floor.to_string() },
        cancel,
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let mut progress = Progress::new(std::io::stderr(), narrate, watched, roster);
    let result = std::thread::scope(|s| {
        let renderer = s.spawn(|| progress.run(rx));
        let result = pipeline::run(&cfg, tx);
        let _ = renderer.join();
        result
    });
    let mut rep = result.map_err(|e| format!("review failed: {e}"))?;

    // after every model has finished, so nothing here can anchor a reviewer; before the confidence
    // filter, so a finding the filter drops is not mistaken for one that went away
    rep.compare_with(prior.iter().rev().find_map(|r| r.report.as_ref()));
    let rep = rep.above(cli.min_confidence);

    save_results(
        &rep,
        |name, data| arc.write(name, data),
        || {
            let mut record = manifest(&cfg, &rep);
            if let Some(identity) = key {
                if crate::reuse::identity(cli, &rc, knobs, set, narrate)?.as_ref() != Some(&identity) {
                    return Err("review inputs changed during review".into());
                }
                let bytes = std::fs::read(arc.dir().join(task::FOUND_FILE)).map_err(|e| format!("read find snapshot: {e}"))?;
                record["review_key"] = identity;
                record["find_sha256"] = json!(crate::reuse::digest(&bytes));
            }
            Ok(record)
        },
    )?;
    progress.finish(&rep);

    let gate = knobs.get("fail-on");
    let text = match knobs.get("format") {
        "markdown" => rep.markdown(),
        "compact" => rep.compact(gate, &arc.dir().display().to_string()),
        _ => rep.json(),
    };
    std::io::stdout().write_all(text.as_bytes()).map_err(|e| format!("report to stdout: {e}"))?;
    Ok(rep.exit_code(gate))
}

/// Build the manifest only after both reports are on disk.
fn save_results(
    rep: &Report,
    mut write: impl FnMut(&str, &[u8]) -> Result<(), String>,
    make_manifest: impl FnOnce() -> Result<Value, String>,
) -> Result<(), String> {
    write(task::REPORT_FILE, rep.markdown().as_bytes())?;
    write(task::FINDINGS_FILE, rep.json().as_bytes())?;
    let record = make_manifest()?;
    write(task::MANIFEST_FILE, (serde_json::to_string_pretty(&record).unwrap() + "\n").as_bytes())
}

/// A comma-separated flag's values, trimmed, with the empty ones dropped.
fn list(values: &[String]) -> Vec<String> {
    values.iter().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect()
}

struct PreflightOutcome {
    profile: Profile,
    roster: Vec<AgentSpec>,
    stage_moves: Vec<String>,
    statuses: Vec<check::Status>,
    wait_spent: Duration,
}

/// Runs preflight executor checks before the round is claimed. Under `on-limit = fallback | wait | auto`,
/// quota-blocked runners are transparently rerouted to healthy candidates or waited out until reset;
/// non-quota problems (not installed, not signed in) always fail immediately.
#[allow(clippy::too_many_arguments)]
fn preflight(
    cli: &Cli,
    knobs: &Knobs,
    set: &Set,
    authored: &Profile,
    profile: Profile,
    roster: Vec<AgentSpec>,
    all_candidates: &[Runner],
    workdir: &Path,
    round: &str,
    cancel: &Cancel,
    reused: impl Fn(&str) -> bool,
) -> Result<PreflightOutcome, String> {
    const MAX_WAIT_PASSES: usize = 5;
    let threshold = knobs.quota_threshold;
    let mut wait_spent = Duration::ZERO;
    let mut wait_passes = 0usize;

    loop {
        let starts = runners(cli, set, &profile, &roster, &reused)?;
        let ask = |list: &[Runner]| check::executors(list, workdir, cli.preserve_api_key, threshold, cancel);
        let checked = ask(&starts);
        if cancel.is_set() {
            return Err(cancel.cause().into());
        }
        let problems: Vec<String> = checked.iter().filter_map(|s| s.problem.as_ref().map(|p| format!("{}: {p}", s.executor))).collect();
        if problems.is_empty() {
            return Ok(PreflightOutcome { profile, roster, stage_moves: vec![], statuses: checked, wait_spent });
        }

        // Check whether every failing runner is blocked strictly by a quota limit (never wait or
        // silently reroute past missing binaries or logged-out accounts).
        let blocked_runners: Vec<&Runner> =
            starts.iter().filter(|r| status_of(&checked, r).is_some_and(|s| s.problem_for(&r.model, threshold).is_some())).collect();
        let all_quota = !blocked_runners.is_empty()
            && blocked_runners.iter().all(|r| status_of(&checked, r).is_some_and(|s| s.is_quota_problem(&r.model, threshold)));

        if knobs.on_limit == cli::OnLimit::Fail || !all_quota {
            let would_run = |only: &[String]| runners_with_only(cli, set, authored, only, &reused);
            let only = able(authored, &starts, &checked, threshold, would_run, ask);
            if cancel.is_set() {
                return Err(cancel.cause().into());
            }
            let only = if only.is_empty() { String::new() } else { format!("with --only {}, or ", only.join(",")) };
            return Err(format!(
                "review not started: {}. Round {round} is still unused: run it again when this is solved, {only}with --no-check to start anyway",
                problems.join("; ")
            ));
        }

        // Gather live status for any fallback candidate executors not yet queried.
        let mut statuses = checked;
        if knobs.on_limit.allow_fallback() {
            let extra_runners: Vec<Runner> =
                all_candidates.iter().filter(|c| !statuses.iter().any(|s| s.executor == c.executor)).cloned().collect();
            if !extra_runners.is_empty() {
                statuses.extend(ask(&extra_runners));
                if cancel.is_set() {
                    return Err(cancel.cause().into());
                }
            }
            let is_healthy = |r: &Runner| works(r, &statuses, threshold);
            if let Ok((moved_profile, extra_stage_moves)) = profile.reroute("quota limited", is_healthy) {
                let moved_roster = set.roster(&moved_profile, &list(&cli.lenses)).map_err(|e| format!("resolve roster: {e}"))?;
                return Ok(PreflightOutcome {
                    profile: moved_profile,
                    roster: moved_roster,
                    stage_moves: extra_stage_moves,
                    statuses,
                    wait_spent,
                });
            }
        }

        if !knobs.on_limit.allow_wait() {
            return Err(format!(
                "review not started: {} (no healthy fallback available). Round {round} is still unused: run it again when this is solved, or with --no-check to start anyway",
                problems.join("; ")
            ));
        }

        wait_passes += 1;
        if wait_passes > MAX_WAIT_PASSES {
            return Err(format!(
                "review not started: {} (quota limit persisted after waiting). Round {round} is still unused",
                problems.join("; ")
            ));
        }

        // Under Wait, fallback is off so EVERY blocked runner must reset before the review can start (.max);
        // under Auto, any single runner resetting unblocks the review via fallback (.min).
        let reset_for = |r: &Runner| status_of(&statuses, r).and_then(|s| s.reset_at_for(&r.model, threshold));
        let target_reset = if knobs.on_limit == cli::OnLimit::Wait {
            blocked_runners.iter().copied().filter_map(reset_for).max()
        } else {
            blocked_runners.iter().copied().chain(all_candidates.iter()).filter_map(reset_for).min()
        };
        let mut wait = pipeline::limit::duration_until(target_reset);
        if wait_passes > 1 {
            wait = wait.max(Duration::from_secs(1));
        }
        let remaining_budget = knobs.max_wait.saturating_sub(wait_spent);
        if knobs.max_wait.is_zero() || wait > remaining_budget {
            return Err(format!(
                "review not started: {}; quota reset in {} exceeds --max-wait {}. Round {round} is still unused",
                problems.join("; "),
                fmt_duration(wait),
                fmt_duration(knobs.max_wait),
            ));
        }
        eprintln!("quota limited ({}); waiting {} for reset (Ctrl-C to cancel)", problems.join("; "), fmt_duration(wait));
        let started_wait = Instant::now();
        let completed = pipeline::limit::sleep_with_heartbeats(wait, cancel, |rem| {
            eprintln!("still waiting for quota reset ({} left)", fmt_duration(rem));
        });
        if !completed {
            return Err(cancel.cause().into());
        }
        wait_spent += started_wait.elapsed();
    }
}

/// The round's record of itself: the resolved roster, what each agent and stage spent, and which file
/// won each prompt path with its content hash — two rounds of one task can use different lens text,
/// and a reflection agent comparing rounds needs to see that.
fn manifest(cfg: &pipeline::Config<'_>, rep: &Report) -> Value {
    let stages: &Vec<StageRun> = &rep.stats.stages;
    json!({
        "task": cfg.task,
        "round": cfg.round,
        "profile": cfg.profile.name,
        "scope_path": cfg.scope_path,
        "started_at": rep.stats.started_at,
        "finished_at": rep.stats.finished_at,
        "duration_ms": rep.stats.duration_ms,
        "tokens": rep.stats.tokens,
        "cost":rep.stats.cost,
        "agents": rep.sources.agents,
        "degraded": rep.sources.degraded,
        "warnings": rep.warnings,
        "prompts": cfg.set.provenance(),
        "stages": stages,
        "options": {
            "narrate": cfg.narrate,
            "verify_floor": cfg.verify_floor,
            "no_dedupe": cfg.no_dedupe,
            "no_verify": cfg.no_verify,
        },
    })
}

/// `revrs config`: what actually resolved — knobs with the layer that supplied each, every profile
/// with its roster and stage runners, every lens and stage with its one-line description, the
/// vocabularies that validate them, and the task store a caller matches an in-flight review against.
fn catalog(cli: &Cli, knobs: &Knobs, set: &Set) -> Value {
    let profiles: Vec<Value> = set
        .profiles()
        .map(|p| {
            let stages: Vec<Value> = prompt::STAGES
                .iter()
                .filter_map(|name| {
                    let (_, run) = set.resolve_stage(p, name).ok()?;
                    let mut v = serde_json::to_value(&run).ok()?;
                    v["name"] = json!(name);
                    Some(v)
                })
                .collect();
            let mut v = json!({
                "name": p.name,
                "description": p.description,
                "runner": p.runner,
                "roster": set.roster(p, &[]).unwrap_or_default(),
                "stages": stages,
            });
            if !p.fallbacks.is_empty() {
                let mut models = vec![&p.runner];
                models.extend(&p.fallbacks);
                v["models"] = json!(models);
            }
            v
        })
        .collect();
    let lenses: Vec<Value> = set.lenses().map(|(name, d)| json!({"name": name, "description": d.description})).collect();
    let stages: Vec<Value> =
        prompt::STAGES.iter().filter_map(|n| set.stage(n).ok()).map(|s| json!({"name": s.name, "description": s.description})).collect();

    let tasks_dir = std::path::absolute(knobs.get("tasks-dir")).unwrap_or_else(|_| knobs.get("tasks-dir").into());
    let mut paths = json!({
        "tasks_dir": tasks_dir,
        "config_dir": knobs.user_dir,
        "tasks": [],
    });
    if let Some(p) = &knobs.project_dir {
        paths["project_dir"] = json!(p);
    }
    match cli::project_profile() {
        Ok(Some(p)) => paths["profile_fallback"] = json!(p),
        Ok(None) => {}
        Err(e) => paths["profile_fallback_error"] = json!(e),
    }
    match cli::resolve_workdir(cli.workdir.as_deref()) {
        Ok(w) => paths["workdir"] = json!(w),
        Err(e) => paths["workdir_error"] = json!(e),
    }
    match task::list(&tasks_dir) {
        Err(e) => paths["tasks_error"] = json!(e),
        Ok(ids) => {
            let tasks: Vec<Value> = ids
                .iter()
                .map(|id| {
                    let dir = tasks_dir.join(id);
                    let mut t = json!({"id": id});
                    match task::load_meta(&dir) {
                        Ok(m) => {
                            for (k, v) in serde_json::to_value(m).unwrap().as_object().unwrap() {
                                t[k] = v.clone();
                            }
                        }
                        Err(e) => t["meta_error"] = json!(e),
                    }
                    match task::rounds(&dir) {
                        Ok(r) => t["rounds"] = json!(r),
                        Err(e) => (t["rounds"], t["rounds_error"]) = (json!([]), json!(e)),
                    }
                    t
                })
                .collect();
            paths["tasks"] = json!(tasks);
        }
    }
    json!({
        "knobs": knobs.report(),
        "profiles": profiles,
        "lenses": lenses,
        "stages": stages,
        "vocabulary": {
            "executors": prompt::EXECUTORS,
            "efforts": prompt::EFFORTS,
            "formats": ["json", "compact", "markdown"],
            "severities": ["critical", "major", "minor"],
            "verdicts": ["confirmed", "refined", "rejected", "immaterial", "pre_existing", "unverified"],
        },
        "paths": paths,
    })
}

/// `revrs init`: copies each prompt file down into ./.revrs/ from the layer that won it, front matter
/// included, never overwriting one. The config is the deliberate exception: a file holding no
/// uncommented key is rewritten with the current template, which is what lets an upgrade move a default
/// the user never set.
fn init(set: &Set) -> Result<Value, String> {
    let dir = cli::project_dir()?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    let mut files = Vec::new();
    for rel in set.file_paths() {
        let origin = set.origin(rel).expect("a listed file has an origin");
        let created = prompt::write_new(&dir.join(rel), set.content(rel).unwrap_or_default())?;
        files.push(json!({"path": dir.join(rel), "layer": origin.layer, "created": created}));
    }
    let config = dir.join("config");
    let pristine = match std::fs::symlink_metadata(&config) {
        Err(_) => true,
        Ok(m) if !m.file_type().is_file() => return Err(format!("{} is not a regular file", config.display())),
        Ok(_) => cli::ini_pairs(&std::fs::read_to_string(&config).map_err(|e| format!("read {}: {e}", config.display()))?).is_empty(),
    };
    if pristine {
        std::fs::write(&config, cli::CONFIG_TEMPLATE).map_err(|e| format!("write {}: {e}", config.display()))?;
        eprintln!("wrote {}", config.display());
    } else {
        eprintln!("{} is customized, left unchanged", config.display());
    }
    Ok(json!({"dir": dir, "config": config, "files": files}))
}

#[test]
fn archive_failure_stops_at_the_first_failed_write() {
    let files = [task::REPORT_FILE, task::FINDINGS_FILE, task::MANIFEST_FILE];
    for (index, failed) in files.iter().enumerate() {
        let mut attempts = Vec::new();
        let result = save_results(
            &Report::default(),
            |name, _| {
                attempts.push(name.to_owned());
                if name == *failed { Err(name.to_owned()) } else { Ok(()) }
            },
            || {
                assert_eq!(*failed, task::MANIFEST_FILE);
                Ok(json!({}))
            },
        );
        assert_eq!(result.unwrap_err(), *failed);
        assert_eq!(attempts, files[..=index]);
    }
}

#[test]
fn manifest_construction_failure_leaves_only_the_reports() {
    let mut attempts = Vec::new();
    let result = save_results(
        &Report::default(),
        |name, _| {
            attempts.push(name.to_owned());
            Ok(())
        },
        || Err("inputs changed".into()),
    );
    assert_eq!(result.unwrap_err(), "inputs changed");
    assert_eq!(attempts, [task::REPORT_FILE, task::FINDINGS_FILE]);
}
