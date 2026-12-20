//! Asks the model CLIs of a review, before it starts, whether they can work: installed, signed in, usage
//! limit not reached. Each is asked through a command of its own that calls no model and costs nothing.
//!
//! Only a definite "no" is a problem. A CLI that answers in a form not known here, or not at all, may
//! well work, so the review finds out.

use crate::exec::Opts;
use crate::exec::proc::{self, Lines, Live, Spec};
use crate::prompt::Runner;
use crate::util::Cancel;
use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Per question. claude answers the slowest one in about three seconds.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// The limits are only on codex's app server: a handshake, then one request whose answer carries its id.
const CODEX_LIMITS: &str = concat!(
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"revrs","title":"revrs","version":"0"}}}"#,
    "\n",
    r#"{"method":"initialized"}"#,
    "\n",
    r#"{"id":2,"method":"account/rateLimits/read"}"#,
    "\n"
);

/// One usage window of an account.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Limit {
    pub window: String,
    pub used_percent: f64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub resets: String,
    #[serde(skip)]
    pub resets_at: Option<DateTime<Utc>>,
}

/// Model family buckets reported by `agy usage --json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgyGroup {
    Gemini,
    ClaudeGpt,
    Unknown,
}

/// Maps an `agy` model name to its quota group. Unknown or empty model names map to [`AgyGroup::Unknown`]
/// so checks can apply a conservative fallback.
pub fn agy_model_group(model: &str) -> AgyGroup {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() {
        return AgyGroup::Unknown;
    }
    if m.contains("gemini") {
        return AgyGroup::Gemini;
    }
    let is_o_series =
        ["o1", "o3", "o4"].iter().any(|p| m.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '.', '_'])));
    if is_o_series
        || m.contains("claude")
        || m.contains("gpt")
        || m.contains("opus")
        || m.contains("sonnet")
        || m.contains("haiku")
        || m.contains("fable")
    {
        return AgyGroup::ClaudeGpt;
    }
    AgyGroup::Unknown
}

/// Maps a group name from `agy usage --json` (such as `"Gemini Models"` or `"Claude and GPT models"`)
/// to its [`AgyGroup`].
pub fn agy_usage_group(name: &str) -> AgyGroup {
    let n = name.trim().to_ascii_lowercase();
    if n.contains("gemini") {
        AgyGroup::Gemini
    } else if n.contains("claude") || n.contains("gpt") || n.contains("third-party") || n.contains("third party") {
        AgyGroup::ClaudeGpt
    } else {
        AgyGroup::Unknown
    }
}

/// Whether `runner` draws from `agy`'s scarce third-party (Claude/GPT) quota pool.
pub fn is_agy_third_party(runner: &Runner) -> bool {
    runner.executor == "agy" && agy_model_group(&runner.model) == AgyGroup::ClaudeGpt
}

/// Stable quota-group label for a runner, used for preflight reporting and mid-run fallback tracking.
pub fn quota_group(runner: &Runner) -> String {
    match runner.executor.as_str() {
        "agy" => match agy_model_group(&runner.model) {
            AgyGroup::Gemini => "agy/gemini".into(),
            AgyGroup::ClaudeGpt => "agy/claude-gpt".into(),
            AgyGroup::Unknown => "agy".into(),
        },
        "claude" => {
            let m = runner.model.trim().to_ascii_lowercase();
            if m.contains("fable") { "claude/fable".into() } else { "claude".into() }
        }
        "opencode" => match runner.model.split_once('/') {
            Some((provider, _)) if !provider.is_empty() => format!("opencode/{provider}"),
            _ => "opencode".into(),
        },
        other => other.into(),
    }
}

/// Formats a concise one-line summary of how many agents and stages will hit each quota group,
/// including peak observed usage from preflight `statuses` when available.
pub fn quota_summary(agent_runners: &[Runner], stage_runners: &[Runner], statuses: &[Status]) -> Option<String> {
    use std::collections::BTreeMap;
    let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    for r in agent_runners {
        counts.entry(quota_group(r)).or_default().0 += 1;
    }
    for r in stage_runners {
        counts.entry(quota_group(r)).or_default().1 += 1;
    }
    if counts.is_empty() {
        return None;
    }
    let parts: Vec<String> = counts
        .into_iter()
        .map(|(group, (agents, stages))| {
            let mut bits = Vec::new();
            if agents > 0 {
                bits.push(format!("{agents} {}", if agents == 1 { "agent" } else { "agents" }));
            }
            if stages > 0 {
                bits.push(format!("{stages} {}", if stages == 1 { "stage" } else { "stages" }));
            }
            let used = max_used_for_group(&group, statuses).map(|pct| format!("; {:.0}% used", pct)).unwrap_or_default();
            format!("{group} ({}{used})", bits.join(", "))
        })
        .collect();
    Some(format!("quota groups: {}", parts.join(", ")))
}

fn max_used_for_group(group: &str, statuses: &[Status]) -> Option<f64> {
    let executor = group.split('/').next().unwrap_or(group);
    let st = statuses.iter().find(|s| s.executor == executor)?;
    let relevant = st.limits.iter().filter(|l| match group {
        "agy/gemini" => agy_usage_group(l.window.split_once(", ").map(|(g, _)| g).unwrap_or(&l.window)) == AgyGroup::Gemini,
        "agy/claude-gpt" => agy_usage_group(l.window.split_once(", ").map(|(g, _)| g).unwrap_or(&l.window)) == AgyGroup::ClaudeGpt,
        "claude" => match l.window.split_once('(') {
            Some((_, scope)) => scope.starts_with("all models"),
            None => true,
        },
        "claude/fable" => match l.window.split_once('(') {
            Some((_, scope)) => scope.starts_with("all models") || scope.to_ascii_lowercase().contains("fable"),
            None => true,
        },
        _ => true,
    });
    relevant.map(|l| l.used_percent).reduce(f64::max)
}

/// What one executor said about itself.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub executor: String,
    pub command: String,
    /// The file that would start, absent when there is none.
    pub path: Option<String>,
    /// Absent when the CLI did not say.
    pub logged_in: Option<bool>,
    pub limits: Vec<Limit>,
    /// Why this executor cannot review now.
    pub problem: Option<String>,
    #[serde(skip)]
    codex_stopped: bool,
    #[serde(skip)]
    paid: bool,
}

impl Status {
    /// Whether this executor cannot run `model` at `threshold`, using the limits already collected.
    pub fn problem_for(&self, model: &str, threshold: f64) -> Option<String> {
        if self.path.is_none() || self.logged_in == Some(false) {
            return self.problem.clone();
        }
        match self.executor.as_str() {
            "claude" => claude_blocked(&self.limits, &[model], threshold),
            "agy" => agy_blocked(&self.limits, &[model], threshold),
            "codex" => codex_blocked(&self.limits, self.codex_stopped, self.paid, threshold),
            _ => self.problem.clone(),
        }
    }

    /// True when `model` is blocked specifically by a usage/quota limit (not missing install or sign-in).
    pub fn is_quota_problem(&self, model: &str, threshold: f64) -> bool {
        self.path.is_some() && self.logged_in != Some(false) && self.problem_for(model, threshold).is_some()
    }

    /// Earliest known reset timestamp for a quota limit blocking `model` at `threshold`.
    pub fn reset_at_for(&self, model: &str, threshold: f64) -> Option<DateTime<Utc>> {
        if !self.is_quota_problem(model, threshold) {
            return None;
        }
        match self.executor.as_str() {
            "claude" => claude_hit(&self.limits, &[model], threshold).and_then(|l| l.resets_at),
            "agy" => agy_hits(&self.limits, &[model], threshold).into_iter().filter_map(|l| l.resets_at).min(),
            "codex" => codex_hit(&self.limits, self.codex_stopped, self.paid, threshold).and_then(|l| l.resets_at),
            _ => None,
        }
    }
}

/// Asks every executor among `runners`, all at once.
pub fn executors(runners: &[Runner], workdir: &Path, preserve_api_key: bool, threshold: f64, cancel: &Cancel) -> Vec<Status> {
    let mut names: Vec<&str> = Vec::new();
    for r in runners {
        if !names.contains(&r.executor.as_str()) {
            names.push(&r.executor);
        }
    }
    std::thread::scope(|s| {
        let asked: Vec<_> = names
            .into_iter()
            .map(|name| {
                let models: Vec<&str> = runners.iter().filter(|r| r.executor == name).map(|r| r.model.as_str()).collect();
                s.spawn(move || status(name, &models, workdir, preserve_api_key, threshold, cancel))
            })
            .collect();
        asked.into_iter().map(|h| h.join().expect("a check does not panic")).collect()
    })
}

fn status(name: &str, models: &[&str], workdir: &Path, preserve_api_key: bool, threshold: f64, cancel: &Cancel) -> Status {
    let command = proc::binary(name);
    let mut st = Status { executor: name.into(), command: command.clone(), ..Default::default() };
    let Some(file) = proc::locate(&command, workdir) else {
        st.problem = Some(format!("not installed: no executable file {command:?}"));
        return st;
    };
    let bin = file.display().to_string();
    st.path = Some(bin.clone());
    // a wrapper can sign in and pay in its own way, which the CLI behind it does not know
    if command != name {
        return st;
    }
    let cli = Asked { bin: &bin, preserve_api_key, cancel };
    match name {
        "claude" => {
            st.logged_in = claude_login(&cli.ask(&["--setting-sources", "", "auth", "status"]).out);
            if st.logged_in != Some(false) {
                // no settings, no MCP servers and no session: the answer needs none of them
                let usage =
                    ["-p", "/usage", "--output-format", "json", "--setting-sources", "", "--strict-mcp-config", "--no-session-persistence"];
                st.limits = claude_limits(&cli.ask(&usage).out);
                st.problem = claude_blocked(&st.limits, models, threshold);
            }
        }
        // a key in this variable replaces the login and its limits, and `login status` does not mention it
        "codex" if std::env::var_os("CODEX_API_KEY").is_some_and(|v| !v.is_empty()) => {
            st.paid = true;
        }
        "codex" => {
            st.logged_in = codex_login(&cli.ask(&["login", "status"]));
            if st.logged_in != Some(false) {
                let (limits, stopped, paid, problem) =
                    codex_limits(&cli.converse(&["app-server"], CODEX_LIMITS, is_codex_answer).out, threshold);
                st.limits = limits;
                st.codex_stopped = stopped;
                st.paid = paid;
                st.problem = problem;
            }
        }
        "agy" => (st.limits, st.problem) = agy_limits(&cli.ask(&["usage", "--json"]).out, models, threshold),
        _ => {}
    }
    if st.logged_in == Some(false) {
        st.problem = Some("not signed in".into());
    }
    st
}

#[derive(Debug, Default)]
struct Answer {
    out: String,
    err: String,
    exit_code: Option<i32>,
}

struct Asked<'a> {
    bin: &'a str,
    preserve_api_key: bool,
    cancel: &'a Cancel,
}

impl Asked<'_> {
    fn ask(&self, argv: &[&str]) -> Answer {
        self.converse(argv, "", |_| true)
    }

    /// Runs one question with the supervision a reviewer gets. stdin stays open until a line of stdout
    /// is `answered`. A failure is an answer that says nothing.
    fn converse(&self, argv: &[&str], stdin: &str, answered: fn(&str) -> bool) -> Answer {
        let opts = Opts {
            idle_timeout: Duration::ZERO,
            hard_timeout: ANSWER_TIMEOUT,
            codex_sandbox: String::new(),
            // outside every checkout, so no file of the change can take part in the answer
            workdir: PathBuf::from("/"),
            preserve_api_key: self.preserve_api_key,
            narrate: false,
        };
        let done = AtomicBool::new(stdin.is_empty());
        let err = Mutex::new(String::new());
        let (mut out, mut lines) = (String::new(), Lines::default());
        let mut line = |l: &str| {
            out.push_str(l);
            out.push('\n');
            if answered(l) {
                done.store(true, Ordering::SeqCst);
            }
        };
        let spec = Spec {
            bin: self.bin,
            argv: argv.iter().map(|a| a.to_string()).collect(),
            env: vec![],
            stdin: stdin.into(),
            hold_stdin: Some(&done),
            cancel: self.cancel,
            tee: None,
            tee_err: None,
        };
        let res = proc::run(&opts, spec, &Live::default(), &mut |chunk| lines.feed(chunk, &mut line), &|l| {
            let mut err = err.lock().unwrap();
            err.push_str(l);
            err.push('\n');
        });
        lines.finish(&mut line);
        Answer { out, err: err.into_inner().unwrap(), exit_code: res.ok().map(|o| o.exit_code) }
    }
}

fn reached(l: &Limit, threshold: f64) -> String {
    let resets = if l.resets.is_empty() { String::new() } else { format!(", resets {}", l.resets) };
    if l.used_percent >= 100.0 || threshold >= 100.0 {
        format!("usage limit reached ({}){resets}", l.window)
    } else {
        format!("usage at {:.0}% >= {:.0}% threshold ({}){resets}", l.used_percent, threshold, l.window)
    }
}

/// The exhausted window that ends last, as every CLI lists the shorter window first; but one that says
/// when it resets wins over one that does not.
fn exhausted(limits: &[Limit], threshold: f64, counts: impl Fn(&Limit) -> bool) -> Option<&Limit> {
    let hit: Vec<&Limit> = limits.iter().filter(|l| l.used_percent >= threshold && counts(l)).collect();
    hit.iter().rev().find(|l| !l.resets.is_empty()).or(hit.last()).copied()
}

/// Extracts a relative reset duration such as `"Resets in 4h53m3s."` or `"try again in 30s"`.
pub fn parse_reset_in(msg: &str) -> Option<Duration> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)\b(?:resets?|try again)\s+in\s+((?:\d+(?:\.\d+)?(?:ms|us|ns|h|m|s))+)").unwrap());
    let cap = re.captures(msg)?;
    crate::util::parse_duration(&cap[1]).ok()
}

/// Best-effort extraction of a reset UTC timestamp from a CLI rate-limit message or `Limit.resets`.
pub fn parse_reset_at(msg: &str) -> Option<DateTime<Utc>> {
    if let Some(d) = parse_reset_in(msg) {
        return chrono::Duration::from_std(d).ok().map(|cd| Utc::now() + cd);
    }
    static IN_RE: OnceLock<Regex> = OnceLock::new();
    let in_re = IN_RE.get_or_init(|| Regex::new(r"(?i)^\s*in\s+((?:\d+(?:\.\d+)?(?:ms|us|ns|h|m|s))+)").unwrap());
    if let Some(cap) = in_re.captures(msg) {
        if let Ok(d) = crate::util::parse_duration(&cap[1]) {
            return chrono::Duration::from_std(d).ok().map(|cd| Utc::now() + cd);
        }
    }
    static LOCAL_RE: OnceLock<Regex> = OnceLock::new();
    let local_re = LOCAL_RE.get_or_init(|| Regex::new(r"(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2}\s+[+-]\d{2}:\d{2})").unwrap());
    if let Some(cap) = local_re.captures(msg) {
        if let Ok(dt) = DateTime::parse_from_str(&cap[1], "%Y-%m-%d %H:%M %:z") {
            return Some(dt.to_utc());
        }
    }
    static RFC_RE: OnceLock<Regex> = OnceLock::new();
    let rfc_re = RFC_RE.get_or_init(|| Regex::new(r"(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2}))").unwrap());
    if let Some(cap) = rfc_re.captures(msg) {
        if let Ok(dt) = DateTime::parse_from_rfc3339(&cap[1]) {
            return Some(dt.to_utc());
        }
    }
    static CODEX_RE: OnceLock<Regex> = OnceLock::new();
    let codex_re = CODEX_RE
        .get_or_init(|| Regex::new(r"(?i)\b([A-Z][a-z]{2})\s+(\d{1,2})(?:st|nd|rd|th)?,\s*(\d{4})\s+(\d{1,2}:\d{2}\s*[AP]M)\b").unwrap());
    if let Some(cap) = codex_re.captures(msg) {
        let normalized = format!("{} {}, {} {}", &cap[1], &cap[2], &cap[3], cap[4].to_uppercase());
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalized, "%b %d, %Y %I:%M %p") {
            if let Some(dt) = Local.from_local_datetime(&naive).earliest() {
                return Some(dt.to_utc());
            }
        }
    }
    // Claude `/usage` format: e.g. `Dec 18 at 12:50am (Europe/Berlin)` or `Dec 22 at 4pm (Europe/Berlin)`.
    // Resolved in local time, rolling forward a year when the calendar date is already in the past.
    static CLAUDE_RE: OnceLock<Regex> = OnceLock::new();
    let claude_re =
        CLAUDE_RE.get_or_init(|| Regex::new(r"(?i)\b([A-Z][a-z]{2})\s+(\d{1,2})\s+at\s+(\d{1,2})(?::(\d{2}))?\s*([ap]m)\b").unwrap());
    if let Some(cap) = claude_re.captures(msg) {
        let month = match cap[1].to_ascii_lowercase().as_str() {
            "jan" => 1,
            "feb" => 2,
            "mar" => 3,
            "apr" => 4,
            "may" => 5,
            "jun" => 6,
            "jul" => 7,
            "aug" => 8,
            "sep" => 9,
            "oct" => 10,
            "nov" => 11,
            "dec" => 12,
            _ => return None,
        };
        let day: u32 = cap[2].parse().ok()?;
        let hour12: u32 = cap[3].parse().ok()?;
        if !(1..=12).contains(&hour12) {
            return None;
        }
        let minute: u32 = cap.get(4).and_then(|m| m.as_str().parse().ok()).unwrap_or(0);
        let pm = cap[5].eq_ignore_ascii_case("pm");
        let hour24 = match (hour12, pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, true) => h + 12,
            (h, false) => h,
        };
        let time = NaiveTime::from_hms_opt(hour24, minute, 0)?;
        let now_local = Local::now();
        let mut year = now_local.year();
        let make = |y: i32| {
            let date = NaiveDate::from_ymd_opt(y, month, day)?;
            Local.from_local_datetime(&date.and_time(time)).earliest()
        };
        let dt = match make(year) {
            Some(dt) if dt + chrono::Duration::hours(1) >= now_local => dt,
            _ => {
                year += 1;
                make(year)?
            }
        };
        return Some(dt.to_utc());
    }
    None
}

/// Only for a plain Anthropic login: another provider brings its own credentials.
fn claude_login(out: &str) -> Option<bool> {
    let v: Value = serde_json::from_str(out).ok()?;
    match v["loggedIn"].as_bool()? {
        false if v["apiProvider"] != "firstParty" => None,
        yes_or_no => Some(yes_or_no),
    }
}

/// Reads lines such as `Current week (all models): 70% used · day 3 of 7 · resets Dec 22 at 4pm`. An
/// account paid by key has none.
fn claude_limits(out: &str) -> Vec<Limit> {
    let re = Regex::new(r"(?m)^Current ([^:\n]+): (\d+(?:\.\d+)?)% used(?:.*?\bresets (.+))?$").unwrap();
    let v: Value = serde_json::from_str(out).unwrap_or_default();
    re.captures_iter(v["result"].as_str().unwrap_or_default())
        .map(|c| {
            let resets = c.get(3).map(|m| m.as_str().trim().to_string()).unwrap_or_default();
            let resets_at = parse_reset_at(&resets);
            Limit { window: c[1].to_string(), used_percent: c[2].parse().unwrap_or(0.0), resets, resets_at }
        })
        .collect()
}

/// A window for one model, such as `week (Fable)`, stops only a review that names that model.
fn claude_hit<'a>(limits: &'a [Limit], models: &[&str], threshold: f64) -> Option<&'a Limit> {
    exhausted(limits, threshold, |l| match l.window.split_once('(') {
        Some((_, scope)) if !scope.starts_with("all models") => {
            let model = scope.trim_end_matches(')').split(' ').next().unwrap_or_default().to_lowercase();
            models.iter().any(|m| m.to_lowercase().contains(&model))
        }
        _ => true,
    })
}

fn claude_blocked(limits: &[Limit], models: &[&str], threshold: f64) -> Option<String> {
    claude_hit(limits, models, threshold).map(|l| reached(l, threshold))
}

fn codex_login(a: &Answer) -> Option<bool> {
    match a.exit_code? {
        0 => Some(true),
        _ if a.out.contains("Not logged in") || a.err.contains("Not logged in") => Some(false),
        _ => None,
    }
}

fn is_codex_answer(line: &str) -> bool {
    serde_json::from_str::<Value>(line).is_ok_and(|v| v["id"] == 2)
}

fn codex_hit(limits: &[Limit], stopped: bool, paid: bool, threshold: f64) -> Option<&Limit> {
    if paid {
        return None;
    }
    if stopped {
        return exhausted(limits, 100.0, |_| true).or_else(|| exhausted(limits, threshold, |_| true));
    }
    if threshold < 100.0 {
        return exhausted(limits, threshold, |_| true);
    }
    None
}

fn codex_blocked(limits: &[Limit], stopped: bool, paid: bool, threshold: f64) -> Option<String> {
    if paid {
        return None;
    }
    if stopped {
        return Some(codex_hit(limits, true, false, threshold).map_or("usage limit reached".into(), |l| reached(l, threshold)));
    }
    codex_hit(limits, false, false, threshold).map(|l| reached(l, threshold))
}

fn codex_limits(out: &str, threshold: f64) -> (Vec<Limit>, bool, bool, Option<String>) {
    let Some(answer) = out.lines().find(|l| is_codex_answer(l)).and_then(|l| serde_json::from_str::<Value>(l).ok()) else {
        return (vec![], false, false, None);
    };
    let (result, rates) = (&answer["result"], &answer["result"]["rateLimits"]);
    let limits: Vec<Limit> = ["primary", "secondary"]
        .iter()
        .filter_map(|w| {
            let w = &rates[*w];
            let resets_at = w["resetsAt"].as_i64().and_then(|t| DateTime::from_timestamp(t, 0));
            Some(Limit {
                window: w["windowDurationMins"].as_i64().map(window).unwrap_or_default(),
                used_percent: w["usedPercent"].as_f64()?,
                resets: resets_at.map(local).unwrap_or_default(),
                resets_at,
            })
        })
        .collect();
    let stopped = result["ordinaryUsageAllowed"] == false || rates["rateLimitReachedType"].is_string();
    let paid = rates["credits"]["hasCredits"] == true || rates["credits"]["unlimited"] == true;
    let problem = codex_blocked(&limits, stopped, paid, threshold);
    (limits, stopped, paid, problem)
}

/// One group per model family (e.g. `"Gemini Models"`, `"Claude and GPT models"`). Maps each model
/// to its family's quota group and blocks when any relevant group hits `threshold`, falling back
/// conservatively to checking all groups when a model or usage group is unknown.
fn agy_limits(out: &str, models: &[&str], threshold: f64) -> (Vec<Limit>, Option<String>) {
    let v: Value = serde_json::from_str(out).unwrap_or_default();
    let limits: Vec<Limit> = v
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|g| {
            let group_name = g["name"].as_str().unwrap_or("all models");
            g["buckets"].as_array().into_iter().flatten().filter_map(move |b| {
                let resets_at = b["reset_time"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.to_utc());
                Some(Limit {
                    window: format!("{group_name}, {}", b["window"].as_str().unwrap_or("window")),
                    used_percent: ((1.0 - b["remaining_fraction"].as_f64()?) * 1000.0).round() / 10.0,
                    resets: resets_at.map(local).unwrap_or_default(),
                    resets_at,
                })
            })
        })
        .collect();
    let problem = agy_blocked(&limits, models, threshold);
    (limits, problem)
}

fn agy_hits<'a>(limits: &'a [Limit], models: &[&str], threshold: f64) -> Vec<&'a Limit> {
    let mut grouped: Vec<(&str, Vec<&Limit>)> = Vec::new();
    for l in limits {
        let group_name = l.window.split_once(", ").map(|(g, _)| g).unwrap_or(l.window.as_str());
        if let Some((_, list)) = grouped.iter_mut().find(|(name, _)| *name == group_name) {
            list.push(l);
        } else {
            grouped.push((group_name, vec![l]));
        }
    }
    if grouped.is_empty() {
        return vec![];
    }
    let mut relevant = vec![false; grouped.len()];
    if models.is_empty() {
        relevant.fill(true);
    } else {
        for m in models {
            let want = agy_model_group(m);
            let mut matched_any = false;
            if want != AgyGroup::Unknown {
                for (idx, (name, _)) in grouped.iter().enumerate() {
                    if agy_usage_group(name) == want {
                        relevant[idx] = true;
                        matched_any = true;
                    }
                }
            }
            if !matched_any {
                relevant.fill(true);
            }
        }
    }
    let mut hits = Vec::new();
    for ((_, list), check) in grouped.into_iter().zip(relevant) {
        if !check {
            continue;
        }
        let hit: Vec<&Limit> = list.into_iter().filter(|l| l.used_percent >= threshold).collect();
        // Pick the exhausted bucket that ends last by timestamp regardless of JSON bucket ordering
        // (`agy usage --json` lists `weekly` before `5h`), so a multi-day weekly limit is never
        // shadowed by a shorter 5h bucket.
        let chosen = hit
            .iter()
            .filter(|l| l.resets_at.is_some())
            .max_by_key(|l| l.resets_at)
            .or_else(|| hit.iter().find(|l| !l.resets.is_empty()))
            .or(hit.first())
            .copied();
        if let Some(chosen) = chosen {
            hits.push(chosen);
        }
    }
    hits
}

fn agy_blocked(limits: &[Limit], models: &[&str], threshold: f64) -> Option<String> {
    let hits = agy_hits(limits, models, threshold);
    (!hits.is_empty()).then(|| hits.into_iter().map(|l| reached(l, threshold)).collect::<Vec<_>>().join("; "))
}

fn window(minutes: i64) -> String {
    match minutes {
        10080 => "week".into(),
        m if m % 1440 == 0 => format!("{} days", m / 1440),
        m if m % 60 == 0 => format!("{} hours", m / 60),
        m => format!("{m} minutes"),
    }
}

fn local(t: chrono::DateTime<chrono::Utc>) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M %:z").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn usage(text: &str) -> Vec<Limit> {
        claude_limits(&json!({"type": "result", "result": text}).to_string())
    }

    #[test]
    fn claude_names_its_windows() {
        let limits = usage(
            "You are currently using your subscription\n\n\
             Current session: 49% used · 27m of 5h · resets Dec 18 at 12:50am (Europe/Berlin)\n\
             Current week (all models): 100% used · day 3 of 7 · resets Dec 22 at 4pm (Europe/Berlin)\n\
             Current week (Fable): 43% used\n\n  64%  Run fewer sessions at once",
        );
        assert_eq!(limits.len(), 3, "{limits:?}");
        assert_eq!(limits[0].window, "session");
        assert_eq!(limits[0].used_percent, 49.0);
        assert_eq!(limits[0].resets, "Dec 18 at 12:50am (Europe/Berlin)");
        assert!(limits[0].resets_at.is_some(), "claude /usage reset text should parse into a UTC timestamp");
        assert!(limits[1].resets_at.is_some(), "hour-only claude /usage reset text (4pm) should parse");
        assert_eq!(limits[2].resets, "");
        assert_eq!(limits[2].resets_at, None);
        assert_eq!(
            claude_blocked(&limits, &["sonnet"], 100.0).unwrap(),
            "usage limit reached (week (all models)), resets Dec 22 at 4pm (Europe/Berlin)"
        );
        // an account paid by key, and an answer in another form, say nothing
        assert!(usage("Total cost: $0.00").is_empty());
        assert!(claude_limits("not json").is_empty() && claude_limits("{}").is_empty());
    }

    #[test]
    fn a_window_of_one_model_stops_only_that_model() {
        let limits = usage("Current session: 10% used\nCurrent week (all models): 70% used\nCurrent week (Fable): 100% used");
        assert_eq!(claude_blocked(&limits, &["sonnet", ""], 100.0), None);
        assert!(claude_blocked(&limits, &["sonnet", "claude-fable-5-2"], 100.0).unwrap().contains("Fable"));
        assert!(claude_blocked(&usage("Current week (Sonnet only): 100% used"), &["sonnet"], 100.0).is_some());
        // a window that says when it resets is the one quoted
        let limits = usage("Current session: 100% used · resets Dec 18 at 12:50am\nCurrent week (Fable): 100% used");
        assert_eq!(claude_blocked(&limits, &["fable"], 100.0).unwrap(), "usage limit reached (session), resets Dec 18 at 12:50am");
    }

    #[test]
    fn a_login_is_denied_only_where_the_cli_can_know() {
        assert_eq!(claude_login(r#"{"loggedIn":true,"apiProvider":"bedrock"}"#), Some(true));
        assert_eq!(claude_login(r#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}"#), Some(false));
        assert_eq!(claude_login(r#"{"loggedIn":false,"apiProvider":"vertex"}"#), None);
        assert_eq!(claude_login("error: unknown command"), None);
        let said = |code, err: &str| codex_login(&Answer { err: err.into(), exit_code: code, ..Default::default() });
        assert_eq!(said(Some(0), "Logged in using ChatGPT"), Some(true));
        assert_eq!(said(Some(1), "Not logged in"), Some(false));
        assert_eq!(said(Some(2), "unrecognized subcommand"), None);
        assert_eq!(said(None, "Not logged in"), None);
    }

    #[test]
    fn codex_stops_at_its_limit_unless_credits_pay() {
        let answer = |allowed: bool, credits: bool, primary_pct: f64| {
            let rates = json!({
                "primary": {"usedPercent": primary_pct, "windowDurationMins": 300, "resetsAt": 1797500000},
                "secondary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 1797656437},
                "credits": {"hasCredits": credits, "unlimited": false},
                "rateLimitReachedType": if allowed { Value::Null } else { json!("rate_limit_reached") },
            });
            format!(
                "{}\n{}\n",
                json!({"id": 1, "result": {}}),
                json!({"id": 2, "result": {"ordinaryUsageAllowed": allowed, "rateLimits": rates}})
            )
        };
        let (limits, _, _, problem) = codex_limits(&answer(false, false, 12.0), 100.0);
        assert_eq!((limits[0].window.as_str(), limits[1].window.as_str()), ("5 hours", "week"));
        assert!(problem.unwrap().starts_with("usage limit reached (week), resets 2026-12-"));
        assert_eq!(codex_limits(&answer(false, true, 12.0), 100.0).3, None);
        assert_eq!(codex_limits(&answer(true, false, 12.0), 100.0).3, None);
        // threshold < 100 catches codex before ordinaryUsageAllowed flips, unless credits pay
        let near = json!({
            "id": 2,
            "result": {
                "ordinaryUsageAllowed": true,
                "rateLimits": {
                    "primary": {"usedPercent": 94.0, "windowDurationMins": 300, "resetsAt": 1797500000},
                    "secondary": {"usedPercent": 31.0, "windowDurationMins": 10080, "resetsAt": 1797656437},
                    "credits": {"hasCredits": false, "unlimited": false},
                    "rateLimitReachedType": null
                }
            }
        })
        .to_string();
        assert!(codex_limits(&near, 90.0).3.unwrap().contains("94% >= 90% threshold (5 hours)"));
        assert_eq!(codex_limits(&near, 95.0).3, None);
        assert_eq!(codex_limits(r#"{"error":{"code":-32600},"id":2}"#, 100.0).0, vec![]);
        assert_eq!(codex_limits("", 100.0).3, None);
    }

    #[test]
    fn agy_checks_quota_per_model_family_with_conservative_fallback() {
        let make = |gemini_rem: f64, claude_rem: f64| {
            json!({
                "command": {
                    "data": {
                        "groups": [
                            {
                                "name": "Gemini Models",
                                "buckets": [
                                    {"window": "weekly", "remaining_fraction": 0.675, "reset_time": "2026-12-26T12:30:00Z"},
                                    {"window": "5h", "remaining_fraction": gemini_rem, "reset_time": "2026-12-20T16:26:00Z"}
                                ]
                            },
                            {
                                "name": "Claude and GPT models",
                                "buckets": [
                                    {"window": "weekly", "remaining_fraction": 0.5, "reset_time": "2026-12-26T12:30:00Z"},
                                    {"window": "5h", "remaining_fraction": claude_rem, "reset_time": "2026-12-20T16:27:00Z"}
                                ]
                            }
                        ]
                    }
                }
            })
            .to_string()
        };
        // Claude/GPT exhausted, Gemini free
        let raw = make(1.0, 0.0);
        let (limits, prob_gemini) = agy_limits(&raw, &["gemini-4-neon"], 100.0);
        assert_eq!(limits.len(), 4);
        assert_eq!(prob_gemini, None, "gemini models are not blocked by Claude/GPT exhaustion");

        let (_, prob_claude) = agy_limits(&raw, &["claude-opus-5-5"], 100.0);
        assert!(prob_claude.as_deref().unwrap().contains("Claude and GPT models, 5h"), "{prob_claude:?}");

        let (_, prob_gpt) = agy_limits(&raw, &["gpt-6.2-sol"], 100.0);
        assert!(prob_gpt.as_deref().unwrap().contains("Claude and GPT models, 5h"), "{prob_gpt:?}");

        // Mixed profile naming both families is blocked when either relevant family is exhausted
        let (_, prob_both) = agy_limits(&raw, &["gemini-4-neon", "claude-opus-5-5"], 100.0);
        assert!(prob_both.as_deref().unwrap().contains("Claude and GPT models, 5h"), "{prob_both:?}");

        // Unknown or empty model name falls back conservatively to checking all groups
        assert!(agy_limits(&raw, &[""], 100.0).1.is_some());
        assert!(agy_limits(&raw, &["mystery-model"], 100.0).1.is_some());

        // Reverse: Gemini exhausted, Claude/GPT free
        let raw_rev = make(0.0, 1.0);
        assert_eq!(agy_limits(&raw_rev, &["claude-opus-5-5"], 100.0).1, None);
        assert!(agy_limits(&raw_rev, &["gemini-4-neon"], 100.0).1.unwrap().contains("Gemini Models, 5h"));

        // Status::problem_for evaluates individual models without re-querying
        let st = Status { executor: "agy".into(), path: Some("/usr/bin/agy".into()), limits, problem: prob_both, ..Default::default() };
        assert_eq!(st.problem_for("gemini-4-neon", 100.0), None);
        assert!(st.is_quota_problem("claude-opus-5-5", 100.0));
        assert!(st.reset_at_for("claude-opus-5-5", 100.0).is_some());

        // Unknown usage group name falls back conservatively
        let unknown_groups = json!({
            "command": {"data": {"groups": [
                {"name": "G", "buckets": [{"window": "weekly", "remaining_fraction": 0.0, "reset_time": "2026-12-20T10:00:00Z"}]}
            ]}}
        })
        .to_string();
        assert!(agy_limits(&unknown_groups, &["gemini-4-neon"], 100.0).1.unwrap().contains("G, weekly"));
        assert_eq!(agy_limits("Error: unknown command", &["gemini-4-neon"], 100.0), (vec![], None));

        // When BOTH weekly (6 days away) and 5h (1 hour away) are exhausted, weekly wins regardless of bucket order
        let both_hit = json!({
            "command": {"data": {"groups": [{
                "name": "Claude and GPT models",
                "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.0, "reset_time": "2026-12-26T12:30:00Z"},
                    {"window": "5h", "remaining_fraction": 0.0, "reset_time": "2026-12-20T16:27:00Z"}
                ]
            }]}}
        })
        .to_string();
        let (limits, prob) = agy_limits(&both_hit, &["claude-opus-5-5"], 100.0);
        assert!(prob.as_deref().unwrap().contains("Claude and GPT models, weekly"), "{prob:?}");
        let st = Status { executor: "agy".into(), path: Some("/usr/bin/agy".into()), limits, problem: prob, ..Default::default() };
        assert_eq!(st.reset_at_for("claude-opus-5-5", 100.0), Some(DateTime::parse_from_rfc3339("2026-12-26T12:30:00Z").unwrap().to_utc()));
    }

    #[test]
    fn parse_reset_handles_relative_and_absolute_formats() {
        assert_eq!(
            parse_reset_in("5-hour third-party usage limit reached. Resets in 4h53m3s."),
            Some(Duration::from_secs(4 * 3600 + 53 * 60 + 3))
        );
        assert_eq!(parse_reset_in("try again in 30s"), Some(Duration::from_secs(30)));
        assert_eq!(parse_reset_in("Resets in 500ms."), Some(Duration::from_millis(500)));
        assert_eq!(parse_reset_in("Resets in 10000000000000000h."), None, "oversized duration returns None, never panics");
        assert_eq!(parse_reset_in("no duration here"), None);
        assert!(parse_reset_at("in 30s").is_some());
        assert!(parse_reset_at("five_hour limit reached, resets 2026-12-20 17:26 +01:00").is_some());
        assert!(parse_reset_at("try again at Dec 10th, 2026 8:48 AM.").is_some());
        assert!(parse_reset_at("Dec 22 at 4pm (Europe/Berlin)").is_some());
        assert!(parse_reset_at("Dec 18 at 12:50am (Europe/Berlin)").is_some());
    }

    #[test]
    fn quota_summary_counts_agents_and_stages_per_group_with_usage() {
        let r = |s: &str| Runner::parse(s).unwrap();
        let agents = vec![
            r("agy/claude-opus-5-5:high"),
            r("agy/gemini-4-neon:high"),
            r("agy/claude-opus-5-5:high"),
            r("agy/gemini-4-neon:high"),
            r("agy/gemini-4-neon:high"),
        ];
        let stages = vec![r("agy/claude-opus-5-5:high"), r("agy/claude-opus-5-5:high")];
        let statuses = vec![Status {
            executor: "agy".into(),
            limits: vec![
                Limit { window: "Gemini Models, weekly".into(), used_percent: 32.5, ..Default::default() },
                Limit { window: "Gemini Models, 5h".into(), used_percent: 0.0, ..Default::default() },
                Limit { window: "Claude and GPT models, 5h".into(), used_percent: 0.0, ..Default::default() },
            ],
            ..Default::default()
        }];
        let line = quota_summary(&agents, &stages, &statuses).unwrap();
        assert_eq!(line, "quota groups: agy/claude-gpt (2 agents, 2 stages; 0% used), agy/gemini (3 agents; 32% used)");
        assert_eq!(quota_summary(&[], &[], &[]), None);
    }
}
