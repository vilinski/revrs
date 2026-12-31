//! The review data contract: a `Finding`, the `Report` carrying findings out of the pipeline, the JSON
//! schema each stage asks its model for, and the compact encodings findings travel between stages in.

use crate::util::{de_int, de_str, de_strs};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::OnceLock;

pub const CRITICAL: &str = "critical";
pub const MAJOR: &str = "major";
pub const MINOR: &str = "minor";

pub const CONFIRMED: &str = "confirmed";
pub const REFINED: &str = "refined";
pub const REJECTED: &str = "rejected";
pub const IMMATERIAL: &str = "immaterial";
pub const PRE_EXISTING: &str = "pre_existing";
/// Set by revrs, never by a model: the finding was not checked, which is not the same as cleared.
pub const UNVERIFIED: &str = "unverified";

pub const KIND_QUESTION: &str = "question";
pub const KIND_PRE_EXISTING: &str = "pre_existing";

/// How much a severity weighs. An unrecognized value weighs as minor: codex and opencode have no schema
/// enforcing the vocabulary, and a typo must not outrank a real major.
pub fn sev_weight(s: &str) -> u8 {
    match s {
        CRITICAL => 3,
        MAJOR => 2,
        _ => 1,
    }
}

/// Report ordering, most severe first; anything unrecognized sorts last rather than being dropped.
fn sev_order(s: &str) -> u8 {
    match s {
        CRITICAL => 0,
        MAJOR => 1,
        MINOR => 2,
        _ => 3,
    }
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

/// One reported problem.
///
/// `sources` holds agent names and is the only input to the cross-source confidence boost; `lenses`
/// holds the lens names that raised it and is informational. A source is a process, so the two are never
/// interchangeable, and revrs assigns `sources` itself — no schema exposes it to a model.
///
/// `evidence` is the source text the finder quoted, `anchor` what the mechanical check of that quote
/// found, `fp` a fingerprint stable across rounds, and `status` is `new` or `recurring` against the
/// previous round.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Finding {
    #[serde(deserialize_with = "de_str")]
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub fp: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(deserialize_with = "de_str")]
    pub file: String,
    #[serde(deserialize_with = "de_int")]
    pub line: i64,
    #[serde(deserialize_with = "de_int")]
    pub end_line: i64,
    #[serde(deserialize_with = "de_str")]
    pub severity: String,
    #[serde(deserialize_with = "de_int")]
    pub confidence: i64,
    #[serde(deserialize_with = "de_str")]
    pub title: String,
    #[serde(deserialize_with = "de_str")]
    pub body: String,
    #[serde(deserialize_with = "de_str")]
    pub fix: String,
    #[serde(deserialize_with = "de_str", skip_serializing_if = "String::is_empty")]
    pub evidence: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub anchor: String,
    #[serde(deserialize_with = "de_str", skip_serializing_if = "String::is_empty")]
    pub kind: String,
    #[serde(deserialize_with = "de_strs")]
    pub sources: Vec<String>,
    #[serde(deserialize_with = "de_strs")]
    pub lenses: Vec<String>,
    #[serde(deserialize_with = "de_str")]
    pub verdict: String,
    #[serde(deserialize_with = "de_str")]
    pub reason: String,
    /// Other places the same defect was reported from, when dedupe joined findings whose locations
    /// differ: the call site beside the definition, the check beside the use.
    #[serde(deserialize_with = "de_strs", skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<String>,
}

impl Finding {
    /// The three shapes an anchor takes: a file with no line, a single line, a range.
    pub fn location(&self) -> String {
        if self.file.is_empty() {
            "(no file)".into()
        } else if self.line <= 0 {
            self.file.clone()
        } else if self.end_line > self.line {
            format!("{}:{}-{}", self.file, self.line, self.end_line)
        } else {
            format!("{}:{}", self.file, self.line)
        }
    }

    /// A fingerprint that survives a reworded title and a shifted line: the file plus the quoted
    /// evidence, or the title when the finder quoted nothing.
    pub fn fingerprint(&self) -> String {
        let text = if self.evidence.trim().is_empty() { &self.title } else { &self.evidence };
        let norm = text.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
        let sum = Sha256::digest(format!("{}\0{}", self.file, norm).as_bytes());
        sum.iter().take(5).map(|b| format!("{b:02x}")).collect()
    }

    fn markdown(&self, out: &mut Vec<String>) {
        out.extend([format!("### {}", self.title), String::new(), format!("`{}`", self.location()), String::new()]);
        let also = self.also.join(", ");
        for (label, text) in [("", &self.body), ("Also at: ", &also), ("Fix: ", &self.fix), ("Verifier: ", &self.reason)] {
            if !text.is_empty() {
                out.extend([format!("{label}{text}"), String::new()]);
            }
        }
        let mut meta = vec![format!("confidence: {}", self.confidence)];
        for (label, text) in [
            ("sources", self.sources.join(", ")),
            ("lenses", self.lenses.join(", ")),
            ("verdict", self.verdict.clone()),
            ("status", self.status.clone()),
            ("anchor", if self.anchor == "ok" { String::new() } else { self.anchor.clone() }),
        ] {
            if !text.is_empty() {
                meta.push(format!("{label}: {text}"));
            }
        }
        out.extend([format!("_{}_", meta.join(" | ")), String::new()]);
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Scope {
    pub task: String,
    pub round: String,
    pub scope_path: String,
}

/// What a run spent, split the way the CLI reported it. All zero for an executor that reports one
/// number only. Output tokens are the expensive part, cache reads the cheap one.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Usage {
    pub fn total(&self) -> u64 {
        self.input + self.output + self.cache_read + self.cache_write
    }
    pub fn add(&mut self, o: Usage) {
        (self.input, self.output) = (self.input + o.input, self.output + o.output);
        (self.cache_read, self.cache_write) = (self.cache_read + o.cache_read, self.cache_write + o.cache_write);
    }
    pub fn is_zero(&self) -> bool {
        self.total() == 0
    }
}

/// A subtotal of provider-reported USD. Missing prices never turn into free calls.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Cost {
    pub known_usd: Option<f64>,
    pub unknown: usize,
}
impl Cost {
    pub fn record(&mut self, price: Option<f64>) {
        if let Some(price) = price.filter(|v| v.is_finite() && *v >= 0.0) {
            *self.known_usd.get_or_insert(0.0) += price;
        } else {
            self.unknown += 1;
        }
    }
    pub fn add(&mut self, other: Self) {
        if other.known_usd.is_some() {
            self.record(other.known_usd);
        }
        self.unknown += other.unknown;
    }
    pub fn attempt(&mut self, result: &Result<crate::exec::RunResult, String>) {
        match result {
            Ok(run) if run.cost.known_usd.is_some() || run.cost.unknown > 0 => self.add(run.cost),
            _ => self.unknown += 1,
        }
    }
}

/// One agent's outcome. `tokens` is what the agent's own CLI reported and is not the same quantity
/// across executors — never compare one executor's number with another's. `raised` beside
/// `degraded: false` is the only place a reader learns an agent answered and contributed nothing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStat {
    pub cost: Cost,
    pub duration_ms: i64,
    pub name: String,
    pub lenses: Vec<String>,
    pub executor: String,
    pub requested_model: String,
    pub actual_model: String,
    pub effort: String,
    pub tokens: u64,
    #[serde(skip_serializing_if = "Usage::is_zero")]
    pub usage: Usage,
    pub raised: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reused_from: String,
    /// The runner the profile named, when `--only` moved this agent off it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub moved_from: String,
    /// The agent's sandbox started none of its commands, so whatever it reported comes from the prompt alone.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sandbox_refused: bool,
    pub degraded: bool,
    /// Why a degraded agent reported nothing, as the run recorded it: a caller deciding whether to rerun
    /// on another executor needs to tell a usage limit, with its reset time, from a crash.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceStatus {
    pub expected: usize,
    pub reported: usize,
    pub degraded: Vec<String>,
    pub agents: Vec<SourceStat>,
}

/// One pipeline stage: how long it took, what it spent, which runner it resolved to, and — when the
/// stage did not run a model the usual way — why.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StageRun {
    pub cost: Cost,
    pub name: String,
    pub duration_ms: i64,
    pub tokens: u64,
    #[serde(skip_serializing_if = "Usage::is_zero")]
    pub usage: Usage,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub executor: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub effort: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

impl StageRun {
    pub fn on(runner: &crate::prompt::Runner) -> Self {
        StageRun { executor: runner.executor.clone(), model: runner.model.clone(), effort: runner.effort.clone(), ..Default::default() }
    }

    /// Count all billed work, including a failed attempt that returned partial usage.
    pub fn record_attempt(&mut self, result: &Result<crate::exec::RunResult, String>) {
        self.cost.attempt(result);
        if let Ok(run) = result {
            self.tokens += run.tokens;
            self.usage.add(run.usage);
        }
    }

    /// Puts the stage on `next` after a usage limit, and says so in its note.
    pub fn moved_to(&mut self, next: &crate::prompt::Runner) {
        self.executor = next.executor.clone();
        self.model = next.model.clone();
        self.effort = next.effort.clone();
        self.note = format!("fallback: {next}");
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub cost: Cost,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub duration_ms: i64,
    pub tokens: u64,
    pub stages: Vec<StageRun>,
}

impl Stats {
    /// Find already charges each source. Later stages contribute their own totals.
    pub fn add_stage(&mut self, stage: StageRun) {
        self.cost.add(stage.cost);
        self.tokens += stage.tokens;
        self.stages.push(stage);
    }
}

/// A finding the previous round reported and this one did not. Resolved only if this round's scope
/// covered it, which revrs cannot know — the caller wrote the scope.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Gone {
    pub fp: String,
    pub file: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub line: i64,
    pub severity: String,
    pub title: String,
}

/// The result of one review run, in the shape written to stdout.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Report {
    pub scope: Scope,
    pub sources: SourceStatus,
    pub findings: Vec<Finding>,
    pub open_questions: Vec<Finding>,
    pub pre_existing: Vec<Finding>,
    pub immaterial: Vec<Finding>,
    pub rejected: Vec<Finding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gone: Vec<Gone>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    pub stats: Stats,
}

impl Report {
    pub fn json(&self) -> String {
        serde_json::to_string_pretty(self).expect("a report is plain data") + "\n"
    }

    /// Drops findings below `min` confidence. The other lists pass through untouched: they are never
    /// boosted or dropped, and filtering them would discard what the reviewer most needs.
    pub fn above(mut self, min: i64) -> Self {
        self.findings.retain(|f| f.confidence >= min);
        self
    }

    /// How many findings sit at or above the gate severity.
    pub fn gating(&self, gate: &str) -> usize {
        self.findings.iter().filter(|f| sev_weight(&f.severity) >= sev_weight(gate)).count()
    }

    /// `1` when a finding reaches the gate, whatever else happened: it is real and wants fixing. Else `3`
    /// when a source degraded, since silence from a reviewer that never reported is not a clean review.
    /// Else `0`. A run where every source degraded never gets here; it fails with `2`.
    pub fn exit_code(&self, gate: &str) -> i32 {
        if self.gating(gate) > 0 {
            1
        } else if !self.sources.degraded.is_empty() {
            3
        } else {
            0
        }
    }

    /// Stamps a fingerprint on every finding, and — when a previous round exists — marks each finding
    /// new or recurring and lists what the previous round reported that this one did not. This happens
    /// after every model has finished, so nothing here can anchor a reviewer on a prior conclusion.
    pub fn compare_with(&mut self, prior: Option<&Value>) {
        for list in [&mut self.findings, &mut self.open_questions, &mut self.pre_existing, &mut self.immaterial, &mut self.rejected] {
            for f in list.iter_mut() {
                f.fp = f.fingerprint();
            }
        }
        let Some(prior) = prior.and_then(|p| p.get("findings")).and_then(Value::as_array) else { return };
        let before: Vec<Finding> = prior.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect();
        let prints: Vec<String> = before.iter().map(Finding::fingerprint).collect();
        let mut matched = vec![false; before.len()];
        for f in &mut self.findings {
            // each earlier finding answers for one current finding: an exact fingerprint first, then a
            // title that says the same thing, and only then one that was already claimed — otherwise
            // two findings on one line would both claim the first and report the second as gone
            let free = |i: &usize| !matched[*i];
            let exact = |i: &usize| before[*i].file == f.file && prints[*i] == f.fp;
            let alike = |i: &usize| same_issue(&before[*i], f);
            let all = || 0..before.len();
            let hit = all().filter(free).find(exact).or_else(|| all().filter(free).find(alike)).or_else(|| all().find(alike));
            f.status = if hit.is_some() { "recurring" } else { "new" }.into();
            if let Some(i) = hit {
                matched[i] = true;
            }
        }
        self.gone = before
            .iter()
            .zip(&matched)
            .filter(|(_, m)| !**m)
            .map(|(b, _)| Gone {
                fp: b.fingerprint(),
                file: b.file.clone(),
                line: b.line,
                severity: b.severity.clone(),
                title: b.title.clone(),
            })
            .collect();
    }

    pub fn markdown(&self) -> String {
        let mut out = Vec::new();
        let mut title = "# Review".to_string();
        if !self.scope.task.is_empty() {
            title += &format!(": {}", self.scope.task);
            if !self.scope.round.is_empty() {
                title += &format!(" / {}", self.scope.round);
            }
        }
        out.extend([title, String::new()]);
        if !self.scope.scope_path.is_empty() {
            out.extend([format!("scope: `{}`", self.scope.scope_path), String::new()]);
        }
        if !self.sources.degraded.is_empty() {
            out.push(format!(
                "**Degraded run**: {} of {} sources reported, missing {}",
                self.sources.reported,
                self.sources.expected,
                self.sources.degraded.join(", ")
            ));
            out.push(String::new());
        }
        for w in &self.warnings {
            out.extend([format!("**Warning**: {w}"), String::new()]);
        }
        if self.findings.is_empty() {
            out.extend(["No findings.".to_string(), String::new()]);
        }
        let sorted = self.sorted();
        for (i, f) in sorted.iter().enumerate() {
            if i == 0 || f.severity != sorted[i - 1].severity {
                out.extend([format!("## {}", heading(&f.severity)), String::new()]);
            }
            f.markdown(&mut out);
        }
        for (name, list) in [
            ("Open questions", &self.open_questions),
            ("Pre-existing", &self.pre_existing),
            ("Immaterial", &self.immaterial),
            ("Rejected", &self.rejected),
        ] {
            if list.is_empty() {
                continue;
            }
            out.extend([format!("## {name}"), String::new()]);
            list.iter().for_each(|f| f.markdown(&mut out));
        }
        if !self.gone.is_empty() {
            out.extend(["## Not reported again".to_string(), String::new()]);
            for g in &self.gone {
                out.push(format!("- {} `{}` — {}", g.severity, g.file, g.title));
            }
            out.push(String::new());
        }
        if !self.sources.agents.is_empty() {
            out.extend([
                "## Sources".to_string(),
                String::new(),
                "| agent | executor | model | effort | tokens | raised | status |".to_string(),
                "| --- | --- | --- | --- | --- | --- | --- |".to_string(),
            ]);
            for a in &self.sources.agents {
                let model = match (a.actual_model.as_str(), a.requested_model.as_str()) {
                    ("", "") => "-".to_string(),
                    ("", r) => r.to_string(),
                    (m, r) if r.is_empty() || m == r => m.to_string(),
                    (m, r) => format!("{m} (requested {r})"),
                };
                // an agent that answered and raised nothing is the shape a broken one takes
                let status = if a.degraded {
                    "degraded"
                } else if a.raised == 0 {
                    "ok, nothing raised"
                } else {
                    "ok"
                };
                let moved = if !a.reused_from.is_empty() {
                    format!(", reused from {}", a.reused_from)
                } else if a.moved_from.is_empty() {
                    String::new()
                } else {
                    format!(", moved from {}", a.moved_from)
                };
                out.push(format!(
                    "| {} | {} | {} | {} | {} | {} | {}{} |",
                    a.name, a.executor, model, a.effort, a.tokens, a.raised, status, moved
                ));
            }
            out.push(String::new());
        }
        while out.last().is_some_and(String::is_empty) {
            out.pop();
        }
        out.join("\n") + "\n"
    }

    fn sorted(&self) -> Vec<&Finding> {
        let mut v: Vec<&Finding> = self.findings.iter().collect();
        v.sort_by_key(|f| sev_order(&f.severity));
        v
    }

    /// The share of cache reads in all tokens of the run, in percent, and whether it is exact. A process
    /// that gives no breakdown (codex reports one total) adds its tokens as if none were cache reads, so
    /// the share is then a lower bound. None when no process gave a breakdown.
    pub fn cache_read_share(&self) -> Option<(u64, bool)> {
        let mut u = Usage::default();
        self.sources.agents.iter().for_each(|a| u.add(a.usage));
        self.stats.stages.iter().for_each(|s| u.add(s.usage));
        let total = self.stats.tokens.max(u.total());
        // a floor must not round up past the real share
        let exact = u.total() >= total;
        let half = if exact { total / 2 } else { 0 };
        (u.total() > 0).then(|| ((u.cache_read * 100 + half) / total, exact))
    }

    /// The report as an agent that is about to fix things needs it: one line of JSON, gating findings in
    /// full and ordered by file so edits batch, everything below the gate reduced to a location, a title
    /// and a fix, and the lists nobody acts on reduced to counts. The full record stays in the archive,
    /// whose path rides along.
    pub fn compact(&self, gate: &str, archive: &str) -> String {
        let mut list = self.sorted();
        list.sort_by(|a, b| {
            let gate_first = |f: &Finding| sev_weight(&f.severity) < sev_weight(gate);
            (gate_first(a), &a.file, a.line).cmp(&(gate_first(b), &b.file, b.line))
        });
        let findings: Vec<Value> = list
            .iter()
            .map(|f| {
                let full = sev_weight(&f.severity) >= sev_weight(gate);
                let mut m = Map::new();
                let mut put = |k: &str, v: Value| {
                    if !matches!(&v, Value::String(s) if s.is_empty()) {
                        m.insert(k.into(), v);
                    }
                };
                put("id", json!(f.id));
                put("fp", json!(f.fp));
                put("status", json!(f.status));
                put("sev", json!(f.severity));
                put("conf", json!(f.confidence));
                put("loc", json!(f.location()));
                put("title", json!(f.title));
                if full {
                    put("body", json!(f.body));
                    put("evidence", json!(f.evidence));
                    put("reason", json!(f.reason));
                    if !f.also.is_empty() {
                        put("also", json!(f.also));
                    }
                    put("sources", json!(f.sources.len()));
                }
                put("fix", json!(f.fix));
                if f.verdict != CONFIRMED {
                    put("verdict", json!(f.verdict));
                }
                if f.anchor != "ok" {
                    put("anchor", json!(f.anchor));
                }
                Value::Object(m)
            })
            .collect();
        let questions: Vec<Value> =
            self.open_questions.iter().map(|f| json!({"id": f.id, "loc": f.location(), "title": f.title, "body": f.body})).collect();
        let mut out = json!({
            "task": self.scope.task,
            "round": self.scope.round,
            "fail_on": gate,
            "gating": self.gating(gate),
            "sources": format!("{}/{}", self.sources.reported, self.sources.expected),
            "degraded": self.sources.degraded,
            "degraded_detail": self
                .sources
                .agents
                .iter()
                .filter(|a| a.degraded)
                .map(|a| (a.name.clone(), json!({"executor": a.executor, "reason": a.reason})))
                .collect::<Map<String, Value>>(),
            "findings": findings,
            "open_questions": questions,
            "counts": {
                "pre_existing": self.pre_existing.len(),
                "immaterial": self.immaterial.len(),
                "rejected": self.rejected.len(),
                "gone": self.gone.len(),
            },
            "cost":self.stats.cost,
            "tokens": self.stats.tokens,
            "duration_ms": self.stats.duration_ms,
            "archive": archive,
        });
        // only under --only: which agent ran without its own vendor, and which runner the profile named
        let moved: Map<String, Value> =
            self.sources.agents.iter().filter(|a| !a.moved_from.is_empty()).map(|a| (a.name.clone(), json!(a.moved_from))).collect();
        let reused: Map<String, Value> =
            self.sources.agents.iter().filter(|a| !a.reused_from.is_empty()).map(|a| (a.name.clone(), json!(a.reused_from))).collect();
        if !reused.is_empty() {
            out["reused_from"] = Value::Object(reused);
        }
        if !moved.is_empty() {
            out["moved_from"] = Value::Object(moved);
        }
        if !self.warnings.is_empty() {
            out["warnings"] = json!(self.warnings);
        }
        out.to_string() + "\n"
    }
}

/// Titlecases a severity for a section heading, by char so a non-ASCII value from a schema-less
/// executor is not cut mid-character.
fn heading(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        None => "Unspecified".into(),
        Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
    }
}

fn words(s: &str) -> BTreeSet<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '_').filter(|w| w.len() > 2).map(str::to_string).collect()
}

/// Whether two findings from different rounds name the same issue: the same fingerprint, or the same
/// file with titles sharing most of their words.
fn same_issue(a: &Finding, b: &Finding) -> bool {
    if a.file != b.file {
        return false;
    }
    if a.fingerprint() == b.fingerprint() {
        return true;
    }
    let (wa, wb) = (words(&a.title), words(&b.title));
    let union = wa.union(&wb).count();
    union > 0 && wa.intersection(&wb).count() * 10 >= union * 6
}

/// Which stage's contract is being asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    Find,
    Dedupe,
    Verify,
}

impl Stage {
    /// The top-level key the stage's answer carries. Decoding alone does not say a payload is the
    /// answer: an object of another shape decodes to an empty list and reads as "found nothing".
    pub fn key(self) -> &'static str {
        match self {
            Stage::Find => "findings",
            Stage::Dedupe => "groups",
            Stage::Verify => "verdicts",
        }
    }
}

/// The stage's JSON schema, minified. It rides on every request — as a tool definition under
/// `--json-schema`, or appended to the prompt for the executors with no such flag — so its whitespace
/// is paid for on every run.
pub fn schema(stage: Stage) -> &'static str {
    static CELLS: [OnceLock<String>; 3] = [OnceLock::new(), OnceLock::new(), OnceLock::new()];
    let (i, src) = match stage {
        Stage::Find => (0, include_str!("../assets/schemas/finder.json")),
        Stage::Dedupe => (1, include_str!("../assets/schemas/dedupe.json")),
        Stage::Verify => (2, include_str!("../assets/schemas/verify.json")),
    };
    CELLS[i].get_or_init(|| {
        let mut v: Value = serde_json::from_str(src).expect("embedded schema is valid JSON");
        if let Some(obj) = v.as_object_mut() {
            obj.remove("$schema");
        }
        v.to_string()
    })
}

/// Whether a decoded payload is the shape the stage asked for.
pub fn answered(raw: &str, stage: Stage) -> bool {
    serde_json::from_str::<Value>(raw).ok().is_some_and(|v| v.get(stage.key()).is_some())
}

fn line_of(pairs: &[(&str, Value)]) -> String {
    let mut m = Map::new();
    for (k, v) in pairs {
        let empty = match v {
            Value::String(s) => s.is_empty(),
            Value::Number(n) => n.as_i64() == Some(0) && *k != "line" && *k != "confidence",
            Value::Null => true,
            Value::Array(a) => a.is_empty(),
            _ => false,
        };
        if !empty {
            m.insert((*k).into(), v.clone());
        }
    }
    Value::Object(m).to_string()
}

/// What dedupe is given: one compact JSON object per line, ordered by file and line so duplicates
/// sit next to each other. Only what deciding "same issue, which bucket" needs — no fix, no evidence,
/// no attribution, since revrs derives all of that from the ids that come back.
pub fn dedupe_block(findings: &[Finding]) -> String {
    let mut list: Vec<&Finding> = findings.iter().collect();
    list.sort_by(|a, b| (&a.file, a.line).cmp(&(&b.file, b.line)));
    list.iter()
        .map(|f| {
            line_of(&[
                ("id", json!(f.id)),
                ("file", json!(f.file)),
                ("line", json!(f.line)),
                ("severity", json!(f.severity)),
                ("kind", json!(f.kind)),
                ("title", json!(f.title)),
                ("body", json!(f.body)),
            ])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What one verifier is given: its own group's findings, one compact JSON object per line.
pub fn verify_block(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| {
            line_of(&[
                ("id", json!(f.id)),
                ("file", json!(f.file)),
                ("line", json!(f.line)),
                ("end_line", json!(f.end_line)),
                ("severity", json!(f.severity)),
                ("confidence", json!(f.confidence)),
                ("title", json!(f.title)),
                ("body", json!(f.body)),
                ("fix", json!(f.fix)),
                ("evidence", json!(f.evidence)),
                ("also", json!(f.also)),
                ("anchor", json!(f.anchor)),
            ])
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(id: &str, file: &str, line: i64, sev: &str, title: &str) -> Finding {
        Finding { id: id.into(), file: file.into(), line, severity: sev.into(), title: title.into(), confidence: 80, ..Default::default() }
    }

    #[test]
    fn lenient_decode() {
        let v: Finding =
            serde_json::from_str(r#"{"file":null,"line":"12","end_line":3.0,"confidence":"85","lenses":"bugs","title":7,"sources":null}"#)
                .unwrap();
        assert_eq!((v.line, v.end_line, v.confidence), (12, 3, 85));
        assert_eq!(v.lenses, vec!["bugs"]);
        assert_eq!((v.file.as_str(), v.title.as_str()), ("", "7"));
    }

    #[test]
    fn schemas_are_minified_and_keyed() {
        for st in [Stage::Find, Stage::Dedupe, Stage::Verify] {
            let s = schema(st);
            assert!(!s.contains('\n') && !s.contains("$schema"));
            let v: Value = serde_json::from_str(s).unwrap();
            assert_eq!(v["required"][0], st.key(), "the answer key is the first required property");
            assert!(!s.contains("\"sources\""), "no schema may expose sources to a model");
        }
        assert!(answered(r#"{"findings":[]}"#, Stage::Find));
        assert!(!answered(r#"{"result":[]}"#, Stage::Find));
    }

    #[test]
    fn fingerprint_ignores_line_and_spacing() {
        let mut a = f("1", "a.rs", 10, MAJOR, "t");
        a.evidence = "if  x.is_none() {".into();
        let mut b = f("2", "a.rs", 42, MINOR, "other words");
        b.evidence = "if x.is_none() {".into();
        assert_eq!(a.fingerprint(), b.fingerprint());
        b.file = "b.rs".into();
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn round_comparison() {
        let prior = json!({"findings":[
            {"file":"a.rs","line":3,"severity":"major","title":"lock is not released on the error path"},
            {"file":"b.rs","line":9,"severity":"minor","title":"stale comment"}]});
        let mut rep = Report {
            findings: vec![f("x", "a.rs", 5, MAJOR, "the lock is not released on error path"), f("y", "c.rs", 1, MINOR, "new thing")],
            ..Default::default()
        };
        rep.compare_with(Some(&prior));
        assert_eq!(rep.findings[0].status, "recurring");
        assert_eq!(rep.findings[1].status, "new");
        assert_eq!(rep.gone.len(), 1);
        assert_eq!(rep.gone[0].file, "b.rs");
        assert!(!rep.findings[0].fp.is_empty());

        // two earlier findings on one line, both still there: neither is reported as gone
        let twin = |title: &str| {
            let mut t = f("t", "a.rs", 3, MAJOR, title);
            t.evidence = "mu.lock()".into();
            t
        };
        let prior = json!({"findings": [twin("lock held across the call"), twin("lock taken twice")]});
        let mut rep = Report { findings: vec![twin("lock taken twice"), twin("lock held across the call")], ..Default::default() };
        rep.compare_with(Some(&prior));
        assert!(rep.gone.is_empty() && rep.findings.iter().all(|f| f.status == "recurring"));
    }

    #[test]
    fn gate_and_compact() {
        let mut rep = Report { findings: vec![f("m", "z.rs", 1, MINOR, "nit"), f("j", "a.rs", 2, MAJOR, "bug")], ..Default::default() };
        rep.findings[1].body = "explained".into();
        rep.findings[0].body = "long minor body".into();
        assert_eq!((rep.exit_code(MINOR), rep.exit_code(MAJOR), rep.exit_code(CRITICAL)), (1, 1, 0));
        // a degraded source turns a clean gate into 3 and leaves a reached gate at 1
        let mut partial = rep.clone();
        partial.sources.degraded = vec!["adversarial".into()];
        assert_eq!((partial.exit_code(MAJOR), partial.exit_code(CRITICAL)), (1, 3));
        partial.sources.agents = vec![
            SourceStat { name: "bugs".into(), executor: "claude".into(), ..Default::default() },
            SourceStat {
                name: "adversarial".into(),
                executor: "codex".into(),
                degraded: true,
                reason: "rate limited: try again at 8:48".into(),
                ..Default::default()
            },
        ];
        let pc: Value = serde_json::from_str(&partial.compact(MAJOR, "/arc")).unwrap();
        assert_eq!(
            pc["degraded_detail"],
            serde_json::json!({"adversarial": {"executor": "codex", "reason": "rate limited: try again at 8:48"}})
        );
        assert!(
            serde_json::to_value(&partial.sources.agents[0]).unwrap().get("reason").is_none(),
            "a source that reported carries no reason"
        );
        let c: Value = serde_json::from_str(&rep.compact(MAJOR, "/arc")).unwrap();
        assert_eq!(c["gating"], 1);
        assert_eq!(c["findings"][0]["id"], "j", "gating findings come first");
        assert_eq!(c["findings"][0]["body"], "explained");
        assert!(c["findings"][1].get("body").is_none(), "a finding below the gate drops its body");
        assert!(rep.clone().above(90).findings.is_empty());
    }

    #[test]
    fn a_moved_agent_shows_in_compact_and_markdown() {
        let mut rep = Report { findings: vec![f("j", "a.rs", 2, MAJOR, "bug")], ..Default::default() };
        rep.sources.agents = vec![
            SourceStat { name: "bugs".into(), executor: "claude".into(), raised: 1, ..Default::default() },
            SourceStat {
                name: "adversarial".into(),
                executor: "claude".into(),
                requested_model: "opus".into(),
                effort: "high".into(),
                moved_from: "codex/gpt-6.2-sol:high".into(),
                ..Default::default()
            },
        ];
        // the skill reads compact: it has to see which agent ran without its own vendor
        let c: Value = serde_json::from_str(&rep.compact(MAJOR, "/arc")).unwrap();
        assert_eq!(c["moved_from"], serde_json::json!({"adversarial": "codex/gpt-6.2-sol:high"}));
        let md = rep.markdown();
        assert!(
            md.contains("| adversarial | claude | opus | high | 0 | 0 | ok, nothing raised, moved from codex/gpt-6.2-sol:high |"),
            "{md}"
        );
        assert!(md.contains("| bugs | claude | - |  | 0 | 1 | ok |"), "{md}");
        // a run without --only keeps the compact line as it was
        rep.sources.agents[1].moved_from.clear();
        let c: Value = serde_json::from_str(&rep.compact(MAJOR, "/arc")).unwrap();
        assert!(c.get("moved_from").is_none(), "{c}");
    }

    #[test]
    fn blocks_drop_empty_fields() {
        let mut a = f("a-1", "x.rs", 0, MAJOR, "t");
        a.anchor = "ok".into();
        let line = verify_block(&[a.clone()]);
        assert!(line.contains("\"line\":0") && !line.contains("fix") && line.contains("\"anchor\":\"ok\"") && !line.contains("sources"));
        assert!(!dedupe_block(&[a]).contains("confidence"));
    }
}
