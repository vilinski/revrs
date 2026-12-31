//! A model of several agents that meet usage limits at once, checked over every order of events.
//!
//! The decisions come from the real [`QuotaGuard`], [`Attempts`] and [`Stagger`]; the model only moves
//! time and plays the providers. One decision is one step here, so a race inside a decision is out of
//! reach, and so are cancellation, live checks of a CLI and retries for other faults.

use super::*;
use crate::pipeline::Stagger;
use stateright::{Checker, HasDiscoveries, Model, Property};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Condvar;

/// One runner per quota group, so an index names both.
pub const RUNNERS: [&str; 4] = ["agy/claude-opus-5-6:high", "agy/gemini-4-neon:high", "codex/gpt-6.2-sol:high", "claude/opus:high"];

/// What is fixed during one run. Every time in the model is in milliseconds and counts from the present
/// moment, so that two histories with the same future are one state.
#[derive(Debug, Clone)]
pub struct Review {
    pub policy: OnLimit,
    pub max_wait: u64,
    /// The parallel cap; 0 is no cap.
    pub cap: usize,
    /// The runner each agent starts on. Agent 0 is the leader.
    pub starts: Vec<usize>,
    pub candidates: Vec<usize>,
    /// How far ahead a provider may say that its limit resets.
    pub resets: Vec<Option<u64>>,
    now: Now,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Phase {
    Queued,
    Running,
    Waiting {
        left: u64,
        next: usize,
    },
    /// The wait is over and the agent needs a slot again.
    Rejoining,
    Done,
    GaveUp,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Agent {
    phase: Phase,
    active: usize,
    attempts: Attempts,
    runs: usize,
}

/// The part of [`State`] that changes without live checks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
struct Quota {
    /// Time to the reset; 0 when it has passed.
    exhausted: BTreeMap<String, Option<u64>>,
    waited: u64,
    /// How long the current wait has lasted.
    waiting_for: Option<u64>,
    active_waiters: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct World {
    quota: Quota,
    gate_open: bool,
    slots: usize,
    agents: Vec<Agent>,
    /// What the providers said, kept apart from the guard's own record: the time to the reset per group,
    known: BTreeMap<usize, u64>,
    /// and the groups limited without one.
    unknown: BTreeSet<usize>,
    /// Time in which at least one agent waited.
    slept: u64,
    /// The first rule a step broke.
    broke: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Start(usize),
    /// The leader shows model output, which opens the gate.
    LeaderActive,
    Deliver(usize),
    Limit(usize, Option<u64>),
    Wake(usize),
    /// Time moves to the next reset or the end of the next wait.
    Advance,
}

impl Review {
    pub fn new(policy: OnLimit, max_wait: u64, cap: usize, starts: &[usize], candidates: &[usize], resets: &[Option<u64>]) -> Self {
        Review { policy, max_wait, cap, starts: starts.into(), candidates: candidates.into(), resets: resets.into(), now: Now::read() }
    }

    fn state(&self, q: &Quota) -> State {
        State {
            exhausted: q.exhausted.iter().map(|(g, left)| (g.clone(), left.map(|ms| self.now.utc + Duration::from_millis(ms)))).collect(),
            checked: HashMap::new(),
            waited: Duration::from_millis(q.waited),
            wait_started: q.waiting_for.map(|ms| self.now.mono - Duration::from_millis(ms)),
            active_waiters: q.active_waiters,
        }
    }

    /// Runs `f` on a guard in the state of `w` and stores the state that it leaves.
    fn with_quota<T>(&self, w: &mut World, f: impl FnOnce(&QuotaGuard) -> T) -> T {
        let now = self.now;
        let mut guard = QuotaGuard::new(Settings {
            policy: self.policy,
            max_wait: Duration::from_millis(self.max_wait),
            threshold: 100.0,
            profile_candidates: self.candidates.iter().map(|c| runner(*c)).collect(),
            no_check: true,
            ..Default::default()
        });
        guard.clock = Box::new(SimClock(Mutex::new(now)));
        *guard.state.lock().unwrap() = self.state(&w.quota);
        let out = f(&guard);
        let st = guard.state.into_inner().unwrap();
        w.quota = Quota {
            exhausted: st.exhausted.into_iter().map(|(g, at)| (g, at.map(|t| (t - now.utc).num_milliseconds().max(0) as u64))).collect(),
            waited: st.waited.as_millis() as u64,
            waiting_for: st.wait_started.map(|t| (now.mono - t).as_millis() as u64),
            active_waiters: st.active_waiters,
        };
        out
    }

    /// Runs `f` on a stagger in the state of `w`. Its deadline never comes: a gate that only the
    /// deadline opens shows as agents that never settle.
    fn with_stagger<T>(&self, w: &mut World, f: impl FnOnce(&Stagger) -> T) -> T {
        let stagger = Stagger {
            open: Mutex::new(w.gate_open),
            slots: Mutex::new(w.slots),
            gate: Condvar::new(),
            freed: Condvar::new(),
            deadline: Instant::now() + Duration::from_secs(3600),
            cap: self.cap,
        };
        let out = f(&stagger);
        w.gate_open = stagger.open.into_inner().unwrap();
        w.slots = stagger.slots.into_inner().unwrap();
        out
    }

    /// Starts agent `i` if the gate and the cap let it, as a canceled `acquire` returns instead of blocking.
    fn start(&self, w: &mut World, i: usize) -> bool {
        let canceled = Cancel::new();
        canceled.cancel();
        let queued = w.agents[i].phase == Phase::Queued;
        let index = if queued { i } else { 1 };
        if self.with_stagger(w, |s| s.acquire(index, &canceled)).is_err() {
            return false;
        }
        if queued {
            let from = w.agents[i].active;
            if let Some(next) = self.with_quota(w, |q| q.resolve_initial(&runner(from), &[], &Cancel::new())) {
                if !w.known.contains_key(&from) && !w.unknown.contains(&from) {
                    w.broke.get_or_insert(LEAVES_ONLY_A_LIMIT);
                }
                self.moved(w, i, index_of(&next));
            }
            w.agents[i].attempts = Attempts::new(&runner(w.agents[i].active));
        } else {
            let active = w.agents[i].active;
            if self.with_quota(w, |q| q.reset_is_ahead(&runner(active))) {
                self.recover(w, i, None);
                return true;
            }
            if w.known.contains_key(&active) {
                w.broke.get_or_insert(WAITS_IT_OUT);
            }
        }
        w.agents[i].phase = Phase::Running;
        w.agents[i].runs += 1;
        true
    }

    /// Said here again, so that the model does not take the rule from the code it checks.
    fn may_switch(&self) -> bool {
        matches!(self.policy, OnLimit::Fallback | OnLimit::Auto)
    }

    fn moved(&self, w: &mut World, i: usize, next: usize) {
        if w.known.contains_key(&next) {
            w.broke.get_or_insert(FALLBACK_IS_FREE);
        }
        if !self.may_switch() {
            w.broke.get_or_insert(POLICY_HOLDS);
        }
        w.agents[i].active = next;
    }

    fn limited(&self, w: &mut World, i: usize, reset: Option<u64>) {
        let active = w.agents[i].active;
        match reset {
            Some(d) => {
                let left = w.known.entry(active).or_default();
                *left = d.max(*left);
            }
            None => {
                w.unknown.insert(active);
            }
        }
        self.recover(w, i, reset);
    }

    /// One pass of the loop in [`Recoverer::recover`]. The agent holds a slot.
    fn recover(&self, w: &mut World, i: usize, reset: Option<u64>) {
        let active = w.agents[i].active;
        let reset_at = reset.map(|d| self.now.utc + Duration::from_millis(d));
        let mut attempts = w.agents[i].attempts.clone();
        let recovery = self.with_quota(w, |q| attempts.next(q, &runner(active), &[], reset_at, &Cancel::new()));
        w.agents[i].attempts = attempts;
        self.with_stagger(w, |s| s.leader_started());
        match recovery {
            Recovery::Fallback(next) => {
                self.moved(w, i, index_of(&next));
                w.agents[i].phase = Phase::Running;
                w.agents[i].runs += 1;
            }
            Recovery::Wait { runner, wait } => {
                let next = index_of(&runner);
                if !matches!(self.policy, OnLimit::Wait | OnLimit::Auto) || (next != active && !self.may_switch()) {
                    w.broke.get_or_insert(POLICY_HOLDS);
                }
                self.with_stagger(w, |s| s.release());
                self.with_quota(w, |q| std::mem::forget(WaitSlot::enter(q)));
                w.agents[i].phase = Phase::Waiting { left: wait.as_millis() as u64, next };
            }
            Recovery::GiveUp(_) => {
                self.with_stagger(w, |s| s.release());
                let a = &w.agents[i];
                let free = |c: &usize| {
                    let spent = a.attempts.starts_on(&quota_group(&runner(*c))) >= MAX_STARTS_PER_GROUP;
                    *c != active && !spent && !w.unknown.contains(c) && !w.known.contains_key(c)
                };
                if self.policy.allow_fallback() && self.candidates.iter().any(free) {
                    w.broke.get_or_insert(GIVES_UP_LAST);
                }
                w.agents[i].settle(Phase::GaveUp);
            }
        }
    }

    fn wake(&self, w: &mut World, i: usize, next: usize) {
        let now = self.now.utc;
        self.with_quota(w, |q| {
            drop(WaitSlot { quota: q });
            q.clear_group(&runner(next), now);
        });
        w.unknown.remove(&next);
        w.agents[i].active = next;
        w.agents[i].phase = Phase::Rejoining;
    }

    /// No agent runs more often, whatever the providers say.
    fn most_runs(&self) -> usize {
        1 + self.candidates.len() * MAX_STARTS_PER_GROUP + MAX_WAIT_CYCLES
    }
}

const FALLBACK_IS_FREE: &str = "a fallback never goes to a group with a known limit";
const POLICY_HOLDS: &str = "an agent only switches or waits when --on-limit lets it";
const LEAVES_ONLY_A_LIMIT: &str = "an agent starts elsewhere only while its own group is limited";
const WAITS_IT_OUT: &str = "after a wait an agent starts only when no limit of its group is known";
const GIVES_UP_LAST: &str = "an agent gives up only when no candidate is free";

fn runner(i: usize) -> Runner {
    Runner::parse(RUNNERS[i]).unwrap()
}

fn index_of(r: &Runner) -> usize {
    RUNNERS.iter().position(|s| *s == r.to_string()).expect("the guard returns a runner that it was given")
}

impl Agent {
    /// Forgets what no later step reads.
    fn settle(&mut self, phase: Phase) {
        *self = Agent { phase, active: 0, attempts: Attempts { tried_groups: vec![], waits_done: 0 }, runs: 0 };
    }
}

impl World {
    fn settled(&self) -> bool {
        self.agents.iter().all(|a| matches!(a.phase, Phase::Done | Phase::GaveUp))
    }

    fn waits(&self) -> impl Iterator<Item = u64> {
        self.agents.iter().filter_map(|a| match a.phase {
            Phase::Waiting { left, .. } => Some(left),
            _ => None,
        })
    }

    /// The time until something changes. A wait that is over ends before time moves on.
    fn next_change(&self) -> Option<u64> {
        if self.settled() || self.waits().any(|left| left == 0) {
            return None;
        }
        self.waits().chain(self.known.values().copied()).min()
    }

    fn pass(&mut self, ms: u64) {
        if self.waits().next().is_some() {
            self.slept += ms;
        }
        for a in &mut self.agents {
            if let Phase::Waiting { left, .. } = &mut a.phase {
                *left -= ms;
            }
        }
        self.known.retain(|_, left| {
            *left -= ms;
            *left > 0
        });
        for left in self.quota.exhausted.values_mut().flatten() {
            *left = left.saturating_sub(ms);
        }
        if let Some(lasted) = &mut self.quota.waiting_for {
            *lasted += ms;
        }
    }
}

impl Model for Review {
    type State = World;
    type Action = Step;

    fn init_states(&self) -> Vec<World> {
        let agent = |start: &usize| Agent { phase: Phase::Queued, active: *start, attempts: Attempts::new(&runner(*start)), runs: 0 };
        vec![World {
            quota: Quota::default(),
            gate_open: false,
            slots: 0,
            agents: self.starts.iter().map(agent).collect(),
            known: BTreeMap::new(),
            unknown: BTreeSet::new(),
            slept: 0,
            broke: None,
        }]
    }

    fn actions(&self, w: &World, out: &mut Vec<Step>) {
        for (i, a) in w.agents.iter().enumerate() {
            match a.phase {
                Phase::Queued | Phase::Rejoining => out.push(Step::Start(i)),
                Phase::Running => {
                    if i == 0 && !w.gate_open {
                        out.push(Step::LeaderActive);
                    }
                    out.push(Step::Deliver(i));
                    out.extend(self.resets.iter().map(|r| Step::Limit(i, *r)));
                }
                Phase::Waiting { left: 0, .. } => out.push(Step::Wake(i)),
                _ => {}
            }
        }
        if w.next_change().is_some() {
            out.push(Step::Advance);
        }
    }

    fn next_state(&self, last: &World, step: Step) -> Option<World> {
        let mut w = last.clone();
        match step {
            Step::Start(i) => {
                if !self.start(&mut w, i) {
                    return None;
                }
            }
            Step::LeaderActive => self.with_stagger(&mut w, |s| s.leader_started()),
            Step::Deliver(i) => {
                self.with_stagger(&mut w, |s| {
                    if i == 0 {
                        s.leader_started();
                    }
                    s.release();
                });
                w.agents[i].settle(Phase::Done);
            }
            Step::Limit(i, reset) => self.limited(&mut w, i, reset),
            Step::Wake(i) => {
                let Phase::Waiting { next, .. } = w.agents[i].phase else { return None };
                self.wake(&mut w, i, next);
            }
            Step::Advance => {
                let ms = w.next_change()?;
                w.pass(ms);
            }
        }
        Some(w)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(FALLBACK_IS_FREE, |_, w: &World| w.broke != Some(FALLBACK_IS_FREE)),
            Property::always(POLICY_HOLDS, |_, w: &World| w.broke != Some(POLICY_HOLDS)),
            Property::always(LEAVES_ONLY_A_LIMIT, |_, w: &World| w.broke != Some(LEAVES_ONLY_A_LIMIT)),
            Property::always(WAITS_IT_OUT, |_, w: &World| w.broke != Some(WAITS_IT_OUT)),
            Property::always(GIVES_UP_LAST, |_, w: &World| w.broke != Some(GIVES_UP_LAST)),
            Property::always("agents together wait no longer than --max-wait", |m: &Review, w: &World| w.slept <= m.max_wait),
            Property::always("waits that overlap count once", |m: &Review, w: &World| {
                m.state(&w.quota).elapsed_waited(m.now.mono) == Duration::from_millis(w.slept)
            }),
            Property::always("each running agent holds one slot and no other does", |m: &Review, w: &World| {
                w.slots == w.agents.iter().filter(|a| a.phase == Phase::Running).count() && (m.cap == 0 || w.slots <= m.cap)
            }),
            Property::always("the number of runs is bounded", |m: &Review, w: &World| w.agents.iter().all(|a| a.runs <= m.most_runs())),
            Property::eventually("every agent settles", |_, w: &World| w.settled()),
        ]
    }
}

const SEC: u64 = 1000;

fn check(review: Review) {
    let what = format!("{review:?}");
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    // a broken bound makes the states endless, so the first failure ends the search
    let checker = review.checker().threads(threads).finish_when(HasDiscoveries::AnyFailures).spawn_bfs().join();
    println!("{} states: {what}", checker.unique_state_count());
    checker.assert_properties();
}

/// Two agents start on one group. A provider names no reset, one that fits in the wait budget, or one that does not.
fn check_policy(policy: OnLimit) {
    for cap in [0, 1] {
        check(Review::new(policy, 100 * SEC, cap, &[0, 0], &[0, 1], &[None, Some(10 * SEC), Some(500 * SEC)]));
    }
}

#[test]
fn fail_holds_in_every_order() {
    check_policy(OnLimit::Fail);
}

#[test]
fn fallback_holds_in_every_order() {
    check_policy(OnLimit::Fallback);
}

#[test]
fn wait_holds_in_every_order() {
    check_policy(OnLimit::Wait);
}

/// `auto` both switches and waits, so its orders multiply: each kind of wait is checked apart.
#[test]
fn auto_holds_in_every_order() {
    for cap in [0, 1] {
        check(Review::new(OnLimit::Auto, 25 * SEC, cap, &[0, 0], &[0, 1], &[Some(10 * SEC), Some(500 * SEC)]));
        check(Review::new(OnLimit::Auto, 70 * SEC, cap, &[0, 0], &[0, 1], &[None, Some(500 * SEC)]));
    }
}

#[test]
#[ignore = "tens of millions of states, minutes and gigabytes; run it after a change to the recovery"]
fn auto_holds_with_all_resets_mixed() {
    check_policy(OnLimit::Auto);
}
