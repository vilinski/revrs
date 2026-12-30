//! Mid-run and preflight quota recovery: fallback across healthy quota groups, or bounded
//! cancelable waiting for a quota reset.

use super::find::Fault;
use super::{Ctx, Event, K_NOTE};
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
const UNKNOWN_RESET_POLL: Duration = Duration::from_secs(60);
/// Stderr heartbeat interval during long quota waits so unattended logs stay visibly alive.
const WAIT_HEARTBEAT: Duration = Duration::from_secs(300);
/// Maximum consecutive wait-and-retry cycles per agent or stage.
const MAX_WAIT_CYCLES: usize = 3;
/// How often one agent or stage may start on the same quota group without a wait. The second start is
/// for a group whose limit has reset since the first.
const MAX_STARTS_PER_GROUP: usize = 2;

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

/// One reading of both clocks: `utc` compares with reset times, `mono` measures how long a wait took.
#[derive(Debug, Clone, Copy)]
struct Now {
    utc: DateTime<Utc>,
    mono: Instant,
}

impl Now {
    fn read() -> Self {
        Now { utc: Utc::now(), mono: Instant::now() }
    }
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
    fn elapsed_waited(&self, now: Instant) -> Duration {
        self.waited + self.wait_started.map(|t| now.saturating_duration_since(t)).unwrap_or_default()
    }
}

/// What a [`QuotaGuard`] takes from the run's configuration.
#[derive(Default)]
pub struct Settings {
    pub policy: OnLimit,
    pub max_wait: Duration,
    /// Already spent waiting before the review started; it counts against `max_wait`.
    pub preflight_wait: Duration,
    pub threshold: f64,
    pub profile_candidates: Vec<Runner>,
    /// Empty allows every executor.
    pub allowed_executors: Vec<String>,
    pub no_check: bool,
    pub workdir: PathBuf,
    pub preserve_api_key: bool,
}

/// Shared across every stage of a review to coordinate quota-group exhaustion, fallback selection,
/// and wall-clock wait budgets across parallel worker threads.
pub struct QuotaGuard {
    set: Settings,
    state: Mutex<State>,
    /// [`Now::read`], except in the model, which moves time itself.
    clock: Box<dyn Fn() -> Now + Send + Sync>,
}

impl QuotaGuard {
    pub fn new(set: Settings) -> Self {
        let state = Mutex::new(State { waited: set.preflight_wait, ..Default::default() });
        Self { set, state, clock: Box::new(Now::read) }
    }

    /// Before starting an agent or stage, if its quota group is already known to be exhausted from
    /// an earlier thread in this run (and not yet expired), switch immediately to a healthy fallback runner.
    pub fn resolve_initial(&self, current: &Runner, extra_candidates: &[Runner], cancel: &Cancel) -> Option<Runner> {
        if !self.set.policy.allow_fallback() {
            return None;
        }
        self.prune_expired();
        let group = quota_group(current);
        if !self.is_exhausted(&group) {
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
        spent_groups: &[String],
        waits_done: usize,
        cancel: &Cancel,
    ) -> Recovery {
        self.prune_expired();
        let group = quota_group(current);
        // Ignore stale or clock-skewed reset timestamps in the past; otherwise prune_expired()
        // would immediately clear the group we just observed failing with a rate limit.
        let reset_at = reset_at.filter(|t| *t > (self.clock)().utc);
        self.mark_exhausted(&group, reset_at);

        if self.set.policy.allow_fallback() {
            let mut excluded = spent_groups.to_vec();
            if !excluded.contains(&group) {
                excluded.push(group.clone());
            }
            if let Some(next) = self.pick_healthy(extra_candidates, &excluded, cancel) {
                return Recovery::Fallback(next);
            }
        }

        if !self.set.policy.allow_wait() {
            return Recovery::GiveUp(None);
        }
        if waits_done >= MAX_WAIT_CYCLES {
            return Recovery::GiveUp(Some("quota limit persisted after waiting; giving up".into()));
        }

        let remaining = self.remaining_wait_budget();
        let (target, chosen_reset) = self.pick_wait_target(current, extra_candidates, reset_at, remaining);
        let wait = wait_from((self.clock)().utc, chosen_reset);
        if self.set.max_wait.is_zero() || wait > remaining {
            return Recovery::GiveUp(Some(format!(
                "quota reset in {} exceeds --max-wait {}",
                fmt_duration(wait),
                fmt_duration(self.set.max_wait)
            )));
        }
        Recovery::Wait { runner: target, wait }
    }

    /// Sleeps for `wait` while accounting overlapping parallel sleeps once against `max_wait`.
    /// Returns `false` if canceled before the wait finishes.
    pub fn wait(&self, wait: Duration, cancel: &Cancel, on_heartbeat: impl FnMut(Duration)) -> bool {
        let _guard = WaitSlot::enter(self);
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
        let now = (self.clock)().utc;
        let mut st = self.state.lock().unwrap();
        let State { exhausted, checked, .. } = &mut *st;
        exhausted.retain(|group, reset_at| {
            let expired = reset_at.is_some_and(|t| t <= now);
            if expired {
                checked.remove(group.split('/').next().unwrap_or(group));
            }
            !expired
        });
    }

    fn is_exhausted(&self, group: &str) -> bool {
        self.state.lock().unwrap().exhausted.contains_key(group)
    }

    fn mark_exhausted(&self, group: &str, reset_at: Option<DateTime<Utc>>) {
        let now = (self.clock)().utc;
        let mut st = self.state.lock().unwrap();
        let entry = st.exhausted.entry(group.to_string()).or_insert(None);
        match (*entry, reset_at) {
            (None, Some(t)) => *entry = Some(t),
            (Some(old), Some(new)) if old <= now || new > old => *entry = Some(new),
            _ => {}
        }
    }

    fn remaining_wait_budget(&self) -> Duration {
        let st = self.state.lock().unwrap();
        self.set.max_wait.saturating_sub(st.elapsed_waited((self.clock)().mono))
    }

    /// The allowed candidates in order: per-agent `models:` (`extra_candidates`) > profile candidates.
    fn candidates<'a>(&'a self, extra_candidates: &'a [Runner]) -> impl Iterator<Item = &'a Runner> {
        let allowed = &self.set.allowed_executors;
        extra_candidates.iter().chain(&self.set.profile_candidates).filter(move |c| allowed.is_empty() || allowed.contains(&c.executor))
    }

    fn pick_healthy(&self, extra_candidates: &[Runner], excluded_groups: &[String], cancel: &Cancel) -> Option<Runner> {
        for cand in self.candidates(extra_candidates) {
            if cancel.is_set() {
                return None;
            }
            let group = quota_group(cand);
            if excluded_groups.contains(&group) || self.is_exhausted(&group) {
                continue;
            }
            if self.set.no_check {
                return Some(cand.clone());
            }
            let status = self.check_executor(cand, cancel);
            if cancel.is_set() {
                return None;
            }
            if status.problem_for(&cand.model, self.set.threshold).is_none() {
                return Some(cand.clone());
            }
            if status.is_quota_problem(&cand.model, self.set.threshold) {
                let reset_at = status.reset_at_for(&cand.model, self.set.threshold).filter(|t| *t > (self.clock)().utc);
                self.mark_exhausted(&group, reset_at);
            }
        }
        None
    }

    fn check_executor(&self, runner: &Runner, cancel: &Cancel) -> Status {
        if let Some(cached) = self.state.lock().unwrap().checked.get(&runner.executor).cloned() {
            return cached;
        }
        let queried =
            check::executors(std::slice::from_ref(runner), &self.set.workdir, self.set.preserve_api_key, self.set.threshold, cancel)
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
        let now = (self.clock)().utc;
        let cur_group = quota_group(current);
        let cur_time = st.exhausted.get(&cur_group).copied().flatten().or(current_reset);
        if self.set.policy == OnLimit::Wait {
            return (current.clone(), cur_time);
        }
        // In Auto mode, prefer whichever allowed candidate quota group resets soonest; when `current`
        // has no known reset timestamp, only switch to a timestamped fallback if it fits in the wait budget.
        let mut best: (Runner, Option<DateTime<Utc>>) = (current.clone(), cur_time);
        for cand in self.candidates(extra_candidates) {
            if let Some(Some(t)) = st.exhausted.get(&quota_group(cand)) {
                let better = match best.1 {
                    Some(b) => *t < b,
                    None => wait_from(now, Some(*t)) <= remaining_budget,
                };
                if better {
                    best = (cand.clone(), Some(*t));
                }
            }
        }
        best
    }
}

impl Ctx<'_> {
    /// The runner `who` starts on instead of `current`, when an earlier thread of this run already
    /// exhausted the quota group of `current`.
    pub(super) fn initial_fallback(&self, who: &str, current: &Runner, fallbacks: &[Runner]) -> Option<Runner> {
        let next = self.quota.resolve_initial(current, fallbacks, &self.cfg.cancel)?;
        self.emit(Event::new(K_NOTE, who, format!("{current} quota limited, falling back to {next}")));
        Some(next)
    }
}

/// What one agent or stage has tried so far and how often it has waited.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Attempts {
    /// One entry per start, so a group can be in it more than once.
    tried_groups: Vec<String>,
    waits_done: usize,
}

impl Attempts {
    fn new(start: &Runner) -> Self {
        Attempts { tried_groups: vec![quota_group(start)], waits_done: 0 }
    }

    fn starts_on(&self, group: &str) -> usize {
        self.tried_groups.iter().filter(|g| *g == group).count()
    }

    /// Decides what follows a rate-limited attempt on `active` and records it.
    fn next(
        &mut self,
        quota: &QuotaGuard,
        active: &Runner,
        fallbacks: &[Runner],
        reset_at: Option<DateTime<Utc>>,
        cancel: &Cancel,
    ) -> Recovery {
        let spent: Vec<String> = self.tried_groups.iter().filter(|g| self.starts_on(g) >= MAX_STARTS_PER_GROUP).cloned().collect();
        let recovery = quota.on_rate_limit(active, fallbacks, reset_at, &spent, self.waits_done, cancel);
        match &recovery {
            Recovery::Fallback(next) => self.tried_groups.push(quota_group(next)),
            Recovery::Wait { .. } => self.waits_done += 1,
            Recovery::GiveUp(_) => {}
        }
        recovery
    }
}

/// Brings one agent or stage through its usage limits.
pub(super) struct Recoverer<'a> {
    ctx: &'a Ctx<'a>,
    who: &'a str,
    fallbacks: &'a [Runner],
    /// Whether the caller holds a stagger slot, which a wait gives back for its duration.
    holds_slot: bool,
    attempts: Attempts,
}

impl<'a> Recoverer<'a> {
    pub fn new(ctx: &'a Ctx<'a>, who: &'a str, start: &Runner, fallbacks: &'a [Runner], holds_slot: bool) -> Self {
        Recoverer { ctx, who, fallbacks, holds_slot, attempts: Attempts::new(start) }
    }

    /// Handles a rate-limited attempt on `active`. `Ok` means run again on `active`, which may have
    /// changed: `switched` then got the old and the new runner. `Err` says why the work ends here,
    /// and the stagger slot is already released.
    pub fn recover(&mut self, active: &mut Runner, fault: Fault, mut switched: impl FnMut(&Runner, &Runner)) -> Result<(), String> {
        let (ctx, cancel) = (self.ctx, &self.ctx.cfg.cancel);
        let note = |text: String| ctx.emit(Event::new(K_NOTE, self.who, text));
        let recovery = if cancel.is_set() {
            Recovery::GiveUp(None)
        } else {
            self.attempts.next(&ctx.quota, active, self.fallbacks, fault.reset_at, cancel)
        };
        // The limit is on record now, so followers see it in `resolve_initial`. Only the leader of the
        // find stage can still have the gate closed; for every other caller this changes nothing.
        ctx.stagger.leader_started();
        match recovery {
            Recovery::Fallback(next) => {
                note(format!("{active} rate limited, falling back to {next}"));
                switched(active, &next);
                *active = next;
            }
            Recovery::Wait { runner: next, wait } => {
                self.release();
                note(format!("rate limited, waiting {} for quota reset (Ctrl-C to cancel)", fmt_duration(wait)));
                let heartbeat = |left| note(format!("still waiting for quota reset ({} left)", fmt_duration(left)));
                if !ctx.quota.wait(wait, cancel, heartbeat) {
                    return Err(format!("wait for quota reset: {}", cancel.cause()));
                }
                ctx.quota.clear_group(&next, Utc::now());
                if next != *active {
                    switched(active, &next);
                    *active = next;
                }
                if self.holds_slot {
                    // any index but the leader's
                    ctx.stagger.acquire(1, cancel)?;
                }
            }
            Recovery::GiveUp(why) => {
                if let Some(why) = why {
                    note(why);
                }
                self.release();
                return Err(fault.reason);
            }
        }
        Ok(())
    }

    fn release(&self) {
        if self.holds_slot {
            self.ctx.stagger.release();
        }
    }
}

struct WaitSlot<'a> {
    quota: &'a QuotaGuard,
}

impl<'a> WaitSlot<'a> {
    fn enter(quota: &'a QuotaGuard) -> Self {
        let mut st = quota.state.lock().unwrap();
        let now = (quota.clock)().mono;
        if st.active_waiters == 0 {
            st.wait_started = Some(now);
        }
        st.active_waiters += 1;
        Self { quota }
    }
}

impl Drop for WaitSlot<'_> {
    fn drop(&mut self) {
        let mut st = self.quota.state.lock().unwrap();
        let now = (self.quota.clock)().mono;
        st.active_waiters = st.active_waiters.saturating_sub(1);
        if st.active_waiters == 0 {
            if let Some(started) = st.wait_started.take() {
                st.waited += now.saturating_duration_since(started);
            }
        }
    }
}

/// Converts an optional reset timestamp into a concrete sleep duration, adding a small safety margin
/// so we do not wake up slightly before the provider resets its window.
pub fn duration_until(reset_at: Option<DateTime<Utc>>) -> Duration {
    wait_from(Utc::now(), reset_at)
}

fn wait_from(now: DateTime<Utc>, reset_at: Option<DateTime<Utc>>) -> Duration {
    let Some(at) = reset_at else {
        return UNKNOWN_RESET_POLL;
    };
    let delta = at - now;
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
mod model;

#[cfg(test)]
mod props;

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> Runner {
        Runner::parse(s).unwrap()
    }

    fn guard(policy: OnLimit, max_wait_secs: u64, candidates: &[&str]) -> QuotaGuard {
        QuotaGuard::new(Settings {
            policy,
            max_wait: Duration::from_secs(max_wait_secs),
            threshold: 100.0,
            profile_candidates: candidates.iter().map(|c| r(c)).collect(),
            no_check: true,
            ..Default::default()
        })
    }

    #[test]
    fn fail_policy_never_recovers() {
        let g = guard(OnLimit::Fail, 60, &["agy/gemini-4-neon:high"]);
        assert_eq!(g.on_rate_limit(&r("agy/claude-opus-5-6:high"), &[], None, &[], 0, &Cancel::new()), Recovery::GiveUp(None));
    }

    #[test]
    fn fallback_switches_across_quota_groups_and_remembers_exhausted_group() {
        let g = guard(OnLimit::Fallback, 60, &["agy/gemini-4-neon:high", "codex/gpt-6.2-sol:high"]);
        let cancel = Cancel::new();
        let claude_agy = r("agy/claude-opus-5-6:high");
        assert_eq!(g.resolve_initial(&claude_agy, &[], &cancel), None);
        // Per-agent extra_candidates beat profile candidates
        assert_eq!(
            g.on_rate_limit(&claude_agy, &[r("claude/opus:high")], None, &[], 0, &cancel),
            Recovery::Fallback(r("claude/opus:high"))
        );
        // Subsequent agents on agy/claude-gpt without per-agent candidates skip straight to profile fallback
        assert_eq!(g.resolve_initial(&claude_agy, &[], &cancel), Some(r("agy/gemini-4-neon:high")));
        // Once claude is also tried, profile candidates are used in order
        assert_eq!(
            g.on_rate_limit(&r("claude/opus:high"), &[], None, &["agy/claude-gpt".into()], 0, &cancel),
            Recovery::Fallback(r("agy/gemini-4-neon:high"))
        );
    }

    #[test]
    fn expired_exhaustion_prunes_and_clear_group_keeps_newer_limit() {
        let g = guard(OnLimit::Fallback, 60, &["agy/gemini-4-neon:high"]);
        let cancel = Cancel::new();
        let past = Utc::now() - chrono::Duration::seconds(5);
        g.mark_exhausted("agy/claude-gpt", Some(past));
        // Expired timestamp is pruned automatically so the group is usable again
        assert_eq!(g.resolve_initial(&r("agy/claude-opus-5-6:high"), &[], &cancel), None);

        // clear_group does not erase a fresher exhaustion recorded with a later reset time
        let future = Utc::now() + chrono::Duration::seconds(300);
        g.mark_exhausted("agy/claude-gpt", Some(future));
        g.clear_group(&r("agy/claude-opus-5-6:high"), Utc::now());
        assert_eq!(g.resolve_initial(&r("agy/claude-opus-5-6:high"), &[], &cancel), Some(r("agy/gemini-4-neon:high")));
    }

    #[test]
    fn auto_waits_for_earliest_reset_when_all_fallbacks_exhausted_and_respects_max_wait() {
        let g = guard(OnLimit::Auto, 120, &["agy/gemini-4-neon:high"]);
        let cancel = Cancel::new();
        let soon = Utc::now() + chrono::Duration::seconds(10);
        let later = Utc::now() + chrono::Duration::seconds(500);
        // Mark claude-gpt exhausted with later reset -> falls back to gemini
        assert_eq!(
            g.on_rate_limit(&r("agy/claude-opus-5-6:high"), &[], Some(later), &[], 0, &cancel),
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
        let tight = guard(OnLimit::Wait, 5, &[]);
        match tight.on_rate_limit(&r("agy/claude-opus-5-6:high"), &[], Some(later), &[], 0, &cancel) {
            Recovery::GiveUp(Some(msg)) => assert!(msg.contains("exceeds --max-wait"), "{msg}"),
            other => panic!("expected GiveUp with reason, got {other:?}"),
        }
        // Unknown-reset current runner is NOT replaced by an un-waitable multi-day fallback
        let keep_poll = guard(OnLimit::Auto, 120, &["agy/gemini-4-neon:high"]);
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
    fn a_tried_group_is_free_again_after_its_reset_but_only_once() {
        let g = guard(OnLimit::Fallback, 0, &["agy/claude-opus-5-6:high", "agy/gemini-4-neon:high"]);
        let (cancel, claude, gemini) = (Cancel::new(), r("agy/claude-opus-5-6:high"), r("agy/gemini-4-neon:high"));
        let later = Some(Utc::now() + chrono::Duration::hours(1));
        let mut attempts = Attempts::new(&claude);
        assert_eq!(attempts.next(&g, &claude, &[], later, &cancel), Recovery::Fallback(gemini.clone()));
        g.state.lock().unwrap().exhausted.insert("agy/claude-gpt".into(), Some(Utc::now()));
        assert_eq!(attempts.next(&g, &gemini, &[], later, &cancel), Recovery::Fallback(claude.clone()));
        g.state.lock().unwrap().exhausted.insert("agy/gemini".into(), Some(Utc::now()));
        assert_eq!(attempts.next(&g, &claude, &[], later, &cancel), Recovery::Fallback(gemini.clone()));
        g.state.lock().unwrap().exhausted.insert("agy/claude-gpt".into(), Some(Utc::now()));
        assert_eq!(attempts.next(&g, &gemini, &[], later, &cancel), Recovery::GiveUp(None));
    }

    #[test]
    fn wait_cancels_immediately_on_signal() {
        let cancel = Cancel::new();
        cancel.cancel();
        let g = guard(OnLimit::Wait, 60, &[]);
        let start = Instant::now();
        assert!(!g.wait(Duration::from_secs(30), &cancel, |_| {}));
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
