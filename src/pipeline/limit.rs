//! Mid-run and preflight quota recovery: fallback across healthy quota groups, or bounded
//! cancelable waiting for a quota reset.

use crate::check::{self, Status, quota_group};
use crate::cli::OnLimit;
use crate::prompt::Runner;
use crate::util::{Cancel, fmt_duration};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Poll interval used when a CLI reports a usage limit without a reset timestamp.
pub const UNKNOWN_RESET_POLL: Duration = Duration::from_secs(60);
/// Stderr heartbeat interval during long quota waits so unattended logs stay visibly alive.
pub const WAIT_HEARTBEAT: Duration = Duration::from_secs(300);
/// Maximum consecutive wait-and-retry cycles per agent or stage.
const MAX_WAIT_CYCLES: usize = 3;

/// Decision returned when an agent or stage hits a rate or usage limit.
#[derive(Debug, Clone, PartialEq)]
pub enum Recovery {
    /// Switch to a healthy runner in another quota group and retry immediately.
    Fallback(Runner),
    /// Wait `wait` for the quota to reset, then retry on `runner`.
    Wait { runner: Runner, wait: Duration },
    /// Stop trying to recover and let the caller degrade/fail; carries an optional explanation note.
    GiveUp(Option<String>),
}

#[derive(Default)]
struct State {
    /// Quota groups observed as exhausted during this run -> earliest known reset time, if any.
    exhausted: HashMap<String, Option<DateTime<Utc>>>,
    /// Cached live `check::Status` per executor so mid-run fallback checks do not spam subprocesses.
    checked: HashMap<String, Status>,
    /// Accumulated wall-clock time spent waiting across completed wait periods.
    waited: Duration,
    /// Start of the current overlapping wait period while at least one thread is sleeping.
    wait_started: Option<Instant>,
    active_waiters: usize,
}

impl State {
    fn elapsed_waited(&self) -> Duration {
        self.waited + self.wait_started.map(|t| t.elapsed()).unwrap_or_default()
    }
}

/// Shared across every stage of a review to coordinate quota-group exhaustion, fallback selection,
/// and wall-clock wait budgets across parallel worker threads.
pub struct QuotaGuard {
    policy: OnLimit,
    max_wait: Duration,
    threshold: f64,
    cli_fallbacks: Vec<Runner>,
    profile_candidates: Vec<Runner>,
    allowed_executors: Vec<String>,
    no_check: bool,
    workdir: PathBuf,
    preserve_api_key: bool,
    state: Mutex<State>,
}

impl QuotaGuard {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        policy: OnLimit,
        max_wait: Duration,
        preflight_wait: Duration,
        threshold: f64,
        cli_fallbacks: Vec<Runner>,
        profile_candidates: Vec<Runner>,
        allowed_executors: Vec<String>,
        no_check: bool,
        workdir: PathBuf,
        preserve_api_key: bool,
    ) -> Self {
        Self {
            policy,
            max_wait,
            threshold,
            cli_fallbacks,
            profile_candidates,
            allowed_executors,
            no_check,
            workdir,
            preserve_api_key,
            state: Mutex::new(State { waited: preflight_wait, ..Default::default() }),
        }
    }

    /// Before starting an agent or stage, if its quota group is already known to be exhausted from
    /// an earlier thread in this run (and not yet expired), switch immediately to a healthy fallback runner.
    pub fn resolve_initial(&self, current: &Runner, extra_candidates: &[Runner], cancel: &Cancel) -> Option<Runner> {
        if !self.policy.allow_fallback() {
            return None;
        }
        self.prune_expired();
        let group = quota_group(current);
        let already_exhausted = self.state.lock().unwrap().exhausted.contains_key(&group);
        if !already_exhausted {
            return None;
        }
        self.pick_healthy(extra_candidates, &[group], cancel)
    }

    /// Handles a rate-limited attempt on `current` and decides whether to fall back, wait, or give up.
    pub fn on_rate_limit(
        &self,
        current: &Runner,
        extra_candidates: &[Runner],
        reset_at: Option<DateTime<Utc>>,
        tried_groups: &[String],
        waits_done: usize,
        cancel: &Cancel,
    ) -> Recovery {
        self.prune_expired();
        let group = quota_group(current);
        self.mark_exhausted(&group, reset_at);

        if self.policy.allow_fallback() {
            let mut excluded = tried_groups.to_vec();
            if !excluded.contains(&group) {
                excluded.push(group.clone());
            }
            if let Some(next) = self.pick_healthy(extra_candidates, &excluded, cancel) {
                return Recovery::Fallback(next);
            }
        }

        if !self.policy.allow_wait() {
            return Recovery::GiveUp(None);
        }
        if waits_done >= MAX_WAIT_CYCLES {
            return Recovery::GiveUp(Some("quota limit persisted after waiting; giving up".into()));
        }

        let remaining = self.remaining_wait_budget();
        let (target, chosen_reset) = self.pick_wait_target(current, extra_candidates, reset_at, remaining);
        let wait = duration_until(chosen_reset);
        if self.max_wait.is_zero() || wait > remaining {
            return Recovery::GiveUp(Some(format!(
                "quota reset in {} exceeds --max-wait {}",
                fmt_duration(wait),
                fmt_duration(self.max_wait)
            )));
        }
        Recovery::Wait { runner: target, wait }
    }

    /// Sleeps for `wait` while accounting overlapping parallel sleeps once against `max_wait`.
    /// Returns `false` if canceled before the wait finishes.
    pub fn wait(&self, wait: Duration, cancel: &Cancel, on_heartbeat: impl FnMut(Duration)) -> bool {
        let _guard = WaitSlot::enter(&self.state);
        sleep_with_heartbeats(wait, cancel, on_heartbeat)
    }

    /// Clears a quota group's exhausted status after waiting out its reset, unless another thread
    /// recorded a newer exhaustion with a later reset time while we were sleeping.
    pub fn clear_group(&self, runner: &Runner, waited_until: DateTime<Utc>) {
        let group = quota_group(runner);
        let mut st = self.state.lock().unwrap();
        let should_clear = match st.exhausted.get(&group) {
            Some(Some(t)) => *t <= waited_until,
            Some(None) => true,
            None => false,
        };
        if should_clear {
            st.exhausted.remove(&group);
            st.checked.remove(&runner.executor);
        }
    }

    fn prune_expired(&self) {
        let now = Utc::now();
        let mut st = self.state.lock().unwrap();
        let expired: Vec<String> = st.exhausted.iter().filter_map(|(g, t)| t.filter(|ts| *ts <= now).map(|_| g.clone())).collect();
        for g in expired {
            st.exhausted.remove(&g);
            let executor = g.split('/').next().unwrap_or(&g);
            st.checked.remove(executor);
        }
    }

    fn mark_exhausted(&self, group: &str, reset_at: Option<DateTime<Utc>>) {
        let now = Utc::now();
        let mut st = self.state.lock().unwrap();
        let entry = st.exhausted.entry(group.to_string()).or_insert(None);
        match (*entry, reset_at) {
            (None, Some(t)) => *entry = Some(t),
            (Some(old), Some(new)) if old <= now || new > old => *entry = Some(new),
            _ => {}
        }
    }

    fn remaining_wait_budget(&self) -> Duration {
        self.max_wait.saturating_sub(self.state.lock().unwrap().elapsed_waited())
    }

    fn is_allowed(&self, cand: &Runner) -> bool {
        self.allowed_executors.is_empty() || self.allowed_executors.contains(&cand.executor)
    }

    /// Candidate order: CLI/config `--fallback` > per-agent `models:` (`extra_candidates`) > profile candidates.
    fn ordered_candidates<'a>(&'a self, extra_candidates: &'a [Runner]) -> impl Iterator<Item = &'a Runner> {
        self.cli_fallbacks.iter().chain(extra_candidates.iter()).chain(self.profile_candidates.iter())
    }

    fn pick_healthy(&self, extra_candidates: &[Runner], excluded_groups: &[String], cancel: &Cancel) -> Option<Runner> {
        for cand in self.ordered_candidates(extra_candidates) {
            if cancel.is_set() {
                return None;
            }
            if !self.is_allowed(cand) {
                continue;
            }
            let cg = quota_group(cand);
            if excluded_groups.iter().any(|g| g == &cg) {
                continue;
            }
            if self.state.lock().unwrap().exhausted.contains_key(&cg) {
                continue;
            }
            if !self.no_check {
                let status = self.check_executor(cand, cancel);
                if cancel.is_set() {
                    return None;
                }
                if status.problem_for(&cand.model, self.threshold).is_some() {
                    if status.is_quota_problem(&cand.model, self.threshold) {
                        self.mark_exhausted(&cg, status.reset_at_for(&cand.model, self.threshold));
                    }
                    continue;
                }
            }
            return Some(cand.clone());
        }
        None
    }

    fn check_executor(&self, runner: &Runner, cancel: &Cancel) -> Status {
        if let Some(cached) = self.state.lock().unwrap().checked.get(&runner.executor).cloned() {
            return cached;
        }
        let queried = check::executors(std::slice::from_ref(runner), &self.workdir, self.preserve_api_key, self.threshold, cancel)
            .into_iter()
            .next()
            .unwrap_or_default();
        if !cancel.is_set() {
            self.state.lock().unwrap().checked.insert(runner.executor.clone(), queried.clone());
        }
        queried
    }

    fn pick_wait_target(
        &self,
        current: &Runner,
        extra_candidates: &[Runner],
        current_reset: Option<DateTime<Utc>>,
        remaining_budget: Duration,
    ) -> (Runner, Option<DateTime<Utc>>) {
        let st = self.state.lock().unwrap();
        let cur_group = quota_group(current);
        let cur_time = st.exhausted.get(&cur_group).copied().flatten().or(current_reset);
        if self.policy == OnLimit::Wait {
            return (current.clone(), cur_time);
        }
        // In Auto mode, prefer whichever allowed candidate quota group resets soonest; when `current`
        // has no known reset timestamp, only switch to a timestamped fallback if it fits in the wait budget.
        let mut best: (Runner, Option<DateTime<Utc>>) = (current.clone(), cur_time);
        for cand in self.ordered_candidates(extra_candidates) {
            if !self.is_allowed(cand) {
                continue;
            }
            let cg = quota_group(cand);
            if let Some(Some(t)) = st.exhausted.get(&cg) {
                let better = match best.1 {
                    Some(b) => *t < b,
                    None => duration_until(Some(*t)) <= remaining_budget,
                };
                if better {
                    best = (cand.clone(), Some(*t));
                }
            }
        }
        best
    }
}

struct WaitSlot<'a> {
    state: &'a Mutex<State>,
}

impl<'a> WaitSlot<'a> {
    fn enter(state: &'a Mutex<State>) -> Self {
        let mut st = state.lock().unwrap();
        if st.active_waiters == 0 {
            st.wait_started = Some(Instant::now());
        }
        st.active_waiters += 1;
        Self { state }
    }
}

impl Drop for WaitSlot<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock().unwrap();
        st.active_waiters = st.active_waiters.saturating_sub(1);
        if st.active_waiters == 0 {
            if let Some(started) = st.wait_started.take() {
                st.waited += started.elapsed();
            }
        }
    }
}

/// Converts an optional reset timestamp into a concrete sleep duration, adding a small safety margin
/// so we do not wake up slightly before the provider resets its window.
pub fn duration_until(reset_at: Option<DateTime<Utc>>) -> Duration {
    let Some(at) = reset_at else {
        return UNKNOWN_RESET_POLL;
    };
    let delta = at - Utc::now();
    let base = delta.to_std().unwrap_or(Duration::ZERO);
    let margin = if base <= Duration::from_secs(5) { Duration::from_millis(100) } else { Duration::from_secs(2) };
    base + margin
}

/// Sleeps for `total`, invoking `on_heartbeat(remaining)` every [`WAIT_HEARTBEAT`] and returning
/// `false` immediately if `cancel` is triggered.
pub fn sleep_with_heartbeats(total: Duration, cancel: &Cancel, mut on_heartbeat: impl FnMut(Duration)) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if cancel.is_set() {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        let rem = deadline - now;
        let slice = rem.min(WAIT_HEARTBEAT);
        if !cancel.sleep(slice) {
            return false;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left >= Duration::from_secs(1) {
            on_heartbeat(left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> Runner {
        Runner::parse(s).unwrap()
    }

    #[test]
    fn fail_policy_never_recovers() {
        let g = QuotaGuard::new(
            OnLimit::Fail,
            Duration::from_secs(60),
            Duration::ZERO,
            100.0,
            vec![],
            vec![r("agy/gemini-4-neon:high")],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        assert_eq!(g.on_rate_limit(&r("agy/claude-opus-5-5:high"), &[], None, &[], 0, &Cancel::new()), Recovery::GiveUp(None));
    }

    #[test]
    fn fallback_switches_across_quota_groups_and_remembers_exhausted_group() {
        let g = QuotaGuard::new(
            OnLimit::Fallback,
            Duration::from_secs(60),
            Duration::ZERO,
            100.0,
            vec![r("claude/opus:high")],
            vec![r("agy/gemini-4-neon:high"), r("codex/gpt-6.2-sol:high")],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        let cancel = Cancel::new();
        let claude_agy = r("agy/claude-opus-5-5:high");
        assert_eq!(g.resolve_initial(&claude_agy, &[], &cancel), None);
        // CLI fallback beats per-agent extra_candidates
        assert_eq!(
            g.on_rate_limit(&claude_agy, &[r("codex/gpt-6.2-sol:high")], None, &[], 0, &cancel),
            Recovery::Fallback(r("claude/opus:high"))
        );
        // Subsequent agents on agy/claude-gpt skip straight to CLI fallback
        assert_eq!(g.resolve_initial(&claude_agy, &[], &cancel), Some(r("claude/opus:high")));
        // Once claude is also tried, per-agent extra_candidates beat profile candidates
        assert_eq!(
            g.on_rate_limit(&r("claude/opus:high"), &[r("codex/gpt-6.2-sol:high")], None, &["agy/claude-gpt".into()], 0, &cancel),
            Recovery::Fallback(r("codex/gpt-6.2-sol:high"))
        );
    }

    #[test]
    fn expired_exhaustion_prunes_and_clear_group_keeps_newer_limit() {
        let g = QuotaGuard::new(
            OnLimit::Fallback,
            Duration::from_secs(60),
            Duration::ZERO,
            100.0,
            vec![],
            vec![r("agy/gemini-4-neon:high")],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        let cancel = Cancel::new();
        let past = Utc::now() - chrono::Duration::seconds(5);
        g.mark_exhausted("agy/claude-gpt", Some(past));
        // Expired timestamp is pruned automatically so the group is usable again
        assert_eq!(g.resolve_initial(&r("agy/claude-opus-5-5:high"), &[], &cancel), None);

        // clear_group does not erase a fresher exhaustion recorded with a later reset time
        let future = Utc::now() + chrono::Duration::seconds(300);
        g.mark_exhausted("agy/claude-gpt", Some(future));
        g.clear_group(&r("agy/claude-opus-5-5:high"), Utc::now());
        assert_eq!(g.resolve_initial(&r("agy/claude-opus-5-5:high"), &[], &cancel), Some(r("agy/gemini-4-neon:high")));
    }

    #[test]
    fn auto_waits_for_earliest_reset_when_all_fallbacks_exhausted_and_respects_max_wait() {
        let g = QuotaGuard::new(
            OnLimit::Auto,
            Duration::from_secs(120),
            Duration::ZERO,
            100.0,
            vec![],
            vec![r("agy/gemini-4-neon:high")],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        let cancel = Cancel::new();
        let soon = Utc::now() + chrono::Duration::seconds(10);
        let later = Utc::now() + chrono::Duration::seconds(500);
        // Mark claude-gpt exhausted with later reset -> falls back to gemini
        assert_eq!(
            g.on_rate_limit(&r("agy/claude-opus-5-5:high"), &[], Some(later), &[], 0, &cancel),
            Recovery::Fallback(r("agy/gemini-4-neon:high"))
        );
        // Now gemini hits limit with earlier reset -> picks Wait on gemini (10s <= 120s)
        match g.on_rate_limit(&r("agy/gemini-4-neon:high"), &[], Some(soon), &["agy/claude-gpt".into()], 0, &cancel) {
            Recovery::Wait { runner, wait } => {
                assert_eq!(runner, r("agy/gemini-4-neon:high"));
                assert!(wait <= Duration::from_secs(15), "{wait:?}");
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        // Exceeding max-wait gives up with an explanation
        let tight = QuotaGuard::new(
            OnLimit::Wait,
            Duration::from_secs(5),
            Duration::ZERO,
            100.0,
            vec![],
            vec![],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        match tight.on_rate_limit(&r("agy/claude-opus-5-5:high"), &[], Some(later), &[], 0, &cancel) {
            Recovery::GiveUp(Some(msg)) => assert!(msg.contains("exceeds --max-wait"), "{msg}"),
            other => panic!("expected GiveUp with reason, got {other:?}"),
        }
        // Unknown-reset current runner is NOT replaced by an un-waitable multi-day fallback
        let keep_poll = QuotaGuard::new(
            OnLimit::Auto,
            Duration::from_secs(120),
            Duration::ZERO,
            100.0,
            vec![],
            vec![r("agy/gemini-4-neon:high")],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        keep_poll.mark_exhausted("agy/gemini", Some(Utc::now() + chrono::Duration::days(3)));
        match keep_poll.on_rate_limit(&r("codex/gpt-6.2-sol:high"), &[], None, &[], 0, &cancel) {
            Recovery::Wait { runner, wait } => {
                assert_eq!(runner, r("codex/gpt-6.2-sol:high"));
                assert_eq!(wait, UNKNOWN_RESET_POLL);
            }
            other => panic!("expected Wait on codex, got {other:?}"),
        }
    }

    #[test]
    fn wait_cancels_immediately_on_signal() {
        let cancel = Cancel::new();
        cancel.cancel();
        let g = QuotaGuard::new(
            OnLimit::Wait,
            Duration::from_secs(60),
            Duration::ZERO,
            100.0,
            vec![],
            vec![],
            vec![],
            true,
            PathBuf::new(),
            false,
        );
        let start = Instant::now();
        assert!(!g.wait(Duration::from_secs(30), &cancel, |_| {}));
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
