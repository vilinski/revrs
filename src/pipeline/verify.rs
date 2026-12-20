//! The verify stage: one agent per group, each seeing only its own findings so it cannot anchor on a
//! neighbouring one. Every finding comes back with a verdict and is routed by it.

use super::limit::Recovery;
use super::{Ctx, Event, K_DEGRADED, K_DONE, K_NOTE, K_STARTED};
use crate::check::quota_group;
use crate::exec::Request;
use crate::finding::{
    self, CONFIRMED, Finding, IMMATERIAL, PRE_EXISTING, REFINED, REJECTED, Report, Stage, StageRun, UNVERIFIED, sev_weight,
};
use crate::prompt::Runner;
use crate::task;
use crate::util::{de_int, de_str, fmt_duration};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

/// The size below which a directory does not earn its own verifier and is merged with the other thin
/// ones.
const THIN_GROUP: usize = 2;
/// How many keys a merged group spells out in its label before the rest are counted.
const LABEL_DIRS: usize = 3;

/// What one verifier sees: the keys it covers, their findings and the names it goes by.
#[derive(Default, Clone, Debug)]
struct Group {
    keys: Vec<String>,
    findings: Vec<Finding>,
    /// the collision-free filename slug of the archived prompt
    name: String,
    /// the short, collision-free name a reader sees
    shown: String,
}

/// One entry the model returns. The correction fields apply to a refined verdict only, and an omitted
/// one leaves the original value alone.
#[derive(Deserialize, Default)]
#[serde(default)]
struct Verdict {
    #[serde(deserialize_with = "de_str")]
    id: String,
    #[serde(deserialize_with = "de_str")]
    verdict: String,
    #[serde(deserialize_with = "de_int")]
    line: i64,
    #[serde(deserialize_with = "de_int")]
    end_line: i64,
    #[serde(deserialize_with = "de_str")]
    severity: String,
    #[serde(deserialize_with = "de_int")]
    confidence: i64,
    #[serde(deserialize_with = "de_str")]
    title: String,
    #[serde(deserialize_with = "de_str")]
    body: String,
    #[serde(deserialize_with = "de_str")]
    fix: String,
    #[serde(deserialize_with = "de_str")]
    reason: String,
}

impl Verdict {
    /// Folds the verdict into the finding it judged. A verdict outside the enum must not reach the
    /// report as if it were a judgment — codex and opencode have no schema to enforce one.
    fn apply_to(&self, mut f: Finding) -> Finding {
        if ![CONFIRMED, REFINED, REJECTED, IMMATERIAL, PRE_EXISTING].contains(&self.verdict.as_str()) {
            f.verdict = UNVERIFIED.into();
            return f;
        }
        (f.verdict, f.reason) = (self.verdict.clone(), self.reason.clone());
        if self.verdict != REFINED {
            return f;
        }
        if self.line > 0 {
            f.line = self.line;
        }
        if self.end_line > 0 {
            f.end_line = self.end_line;
        }
        if [finding::CRITICAL, finding::MAJOR, finding::MINOR].contains(&self.severity.as_str()) {
            f.severity = self.severity.clone();
        }
        if self.confidence > 0 {
            f.confidence = self.confidence;
        }
        for (new, old) in [(&self.title, &mut f.title), (&self.body, &mut f.body), (&self.fix, &mut f.fix)] {
            if !new.is_empty() {
                *old = new.clone();
            }
        }
        f
    }
}

/// Verifies `rep.findings` in place and routes each by the verdict it came back with: rejected,
/// immaterial and pre-existing each move to their own list. A rejected finding is kept there with the
/// verifier's reason, so a wrong rejection stays visible.
pub(super) fn run(ctx: &Ctx<'_>, rep: &mut Report) -> Result<StageRun, String> {
    let cfg = ctx.cfg;
    let (to_check, below): (Vec<Finding>, Vec<Finding>) = std::mem::take(&mut rep.findings)
        .into_iter()
        .partition(|f| cfg.verify_floor.is_empty() || sev_weight(&f.severity) >= sev_weight(&cfg.verify_floor));
    if !below.is_empty() {
        ctx.emit(Event::new(K_NOTE, "verify", format!("{} findings below {} reported unverified", below.len(), cfg.verify_floor)));
    }
    let unverified = |f: Finding| Finding { verdict: UNVERIFIED.into(), ..f };

    let mut groups = group(&to_check, cfg.verify_groups);
    let mut stage = StageRun::default();
    let mut judged: Vec<(Vec<Finding>, Option<String>)> = Vec::new();
    if !groups.is_empty() {
        // resolved through the profile, not the set: a profile may override which binary verifies. A
        // prompt tree that does not compose is a config error every group would hit identically, so it
        // fails the run rather than degrading each group in turn.
        let (prompt, mut runner) = cfg.set.resolve_stage(cfg.profile, "verify").map_err(|e| format!("resolve verify stage: {e}"))?;
        let mut stage_note = String::new();
        if let Some(next) = ctx.quota.resolve_initial(&runner, &[], &cfg.cancel) {
            ctx.emit(Event::new(K_NOTE, "verify", format!("{runner} quota limited, falling back to {next}")));
            stage_note = format!("fallback: {next}");
            runner = next;
        }
        name_groups(&mut groups);
        let mut texts = Vec::new();
        for g in &groups {
            let vars = cfg.compose.with(&[("FINDINGS", finding::verify_block(&g.findings))]);
            let text = vars.render(&prompt.body).map_err(|e| format!("compose verify prompt for {}: {e}", g.name))?;
            // one file per group: a single verify.md would lose every prompt but the last
            ctx.save(
                &format!("{}/verify-{}.md", task::STAGE_PROMPT_DIR, g.name),
                format!("{text}{}", ctx.schema_suffix(&runner.executor, Stage::Verify)).as_bytes(),
            );
            texts.push(text);
        }
        let totals = Mutex::new(StageRun {
            executor: runner.executor.clone(),
            model: runner.model.clone(),
            effort: runner.effort.clone(),
            note: stage_note,
            ..Default::default()
        });
        judged = std::thread::scope(|s| {
            let handles: Vec<_> = groups
                .iter()
                .zip(&texts)
                .enumerate()
                // index is never zero: the leader slot belongs to the find stage
                .map(|(i, (g, text))| {
                    s.spawn({
                        let (runner, totals) = (&runner, &totals);
                        move || judge(ctx, g, text, runner, i + 1, totals)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().expect("a verifier thread does not panic")).collect()
        });
        stage = totals.into_inner().unwrap();
    }

    let (judged, failed): (Vec<_>, Vec<_>) = judged.into_iter().unzip();
    rep.warnings.extend(failed.into_iter().flatten());
    for f in judged.into_iter().flatten().chain(below.into_iter().map(unverified)) {
        match f.verdict.as_str() {
            REJECTED => rep.rejected.push(f),
            IMMATERIAL => rep.immaterial.push(f),
            PRE_EXISTING => rep.pre_existing.push(f),
            _ => rep.findings.push(f),
        }
    }
    Ok(stage)
}

/// Runs one group. Verification is single-attempt for non-quota failures (never dropping findings and
/// marking them `unverified`), while rate and usage limits recover through [`QuotaGuard`] (fallback or
/// bounded reset wait).
fn judge(ctx: &Ctx<'_>, g: &Group, text: &str, runner: &Runner, index: usize, totals: &Mutex<StageRun>) -> (Vec<Finding>, Option<String>) {
    let agent = format!("verify {}", g.shown);
    let fail = |err: String| {
        ctx.emit(Event::new(K_DEGRADED, &agent, err.clone()));
        (g.findings.iter().cloned().map(|f| Finding { verdict: UNVERIFIED.into(), ..f }).collect(), Some(err))
    };
    let record_switch = |active: &mut Runner, next: Runner| {
        if active.executor != next.executor {
            ctx.save(
                &format!("{}/verify-{}.md", task::STAGE_PROMPT_DIR, g.name),
                format!("{text}{}", ctx.schema_suffix(&next.executor, Stage::Verify)).as_bytes(),
            );
        }
        let mut t = totals.lock().unwrap();
        t.executor = next.executor.clone();
        t.model = next.model.clone();
        t.effort = next.effort.clone();
        t.note = format!("fallback: {next}");
        *active = next;
    };
    if let Err(e) = ctx.stagger.acquire(index, &ctx.cfg.cancel) {
        return fail(e);
    }
    let mut active = runner.clone();
    if let Some(next) = ctx.quota.resolve_initial(&active, &[], &ctx.cfg.cancel) {
        ctx.emit(Event::new(K_NOTE, &agent, format!("{active} quota limited, falling back to {next}")));
        record_switch(&mut active, next);
    }
    ctx.emit(Event::new(K_STARTED, &agent, g.keys.join(", ")));
    let who = format!("verify {}", g.name);
    let mut tried_groups = vec![quota_group(&active)];
    let mut waits_done = 0usize;
    let raw = loop {
        let req = Request {
            prompt: text,
            model: &active.model,
            effort: &active.effort,
            schema: Some(finding::schema(Stage::Verify)),
            raw: None,
            raw_err: None,
            cancel: &ctx.cfg.cancel,
        };
        let result = ctx.cfg.runners.get(&active.executor).run(req, &|kind, t| ctx.forward(&agent, false, kind, t));
        totals.lock().unwrap().record_attempt(&result);
        let refused = result.as_ref().is_ok_and(|r| r.sandbox_refused);
        let blind = result.as_ref().is_ok_and(crate::exec::RunResult::blind);
        let result = result.and_then(crate::exec::RunResult::checked).map_err(|e| format!("{who}: {e}"));
        match super::find::judge(&who, result) {
            Ok(raw) if !refused => {
                ctx.stagger.release();
                break raw;
            }
            Err(f) if !blind && f.rate_limited => {
                if ctx.cfg.cancel.is_set() {
                    ctx.stagger.release();
                    return fail(f.reason);
                }
                match ctx.quota.on_rate_limit(&active, &[], f.reset_at, &tried_groups, waits_done, &ctx.cfg.cancel) {
                    Recovery::Fallback(next) => {
                        ctx.emit(Event::new(K_NOTE, &agent, format!("{active} rate limited, falling back to {next}")));
                        record_switch(&mut active, next);
                        let grp = quota_group(&active);
                        if !tried_groups.contains(&grp) {
                            tried_groups.push(grp);
                        }
                        continue;
                    }
                    Recovery::Wait { runner: next, wait } => {
                        waits_done += 1;
                        ctx.stagger.release();
                        ctx.emit(Event::new(
                            K_NOTE,
                            &agent,
                            format!("rate limited, waiting {} for quota reset (Ctrl-C to cancel)", fmt_duration(wait)),
                        ));
                        let ok = ctx.quota.wait(wait, &ctx.cfg.cancel, |rem| {
                            ctx.emit(Event::new(K_NOTE, &agent, format!("still waiting for quota reset ({} left)", fmt_duration(rem))));
                        });
                        if !ok {
                            return fail(format!("wait for quota reset: {}", ctx.cfg.cancel.cause()));
                        }
                        ctx.quota.clear_group(&next, chrono::Utc::now());
                        if next != active {
                            record_switch(&mut active, next);
                        }
                        if let Err(e) = ctx.stagger.acquire(index, &ctx.cfg.cancel) {
                            return fail(e);
                        }
                        continue;
                    }
                    Recovery::GiveUp(extra) => {
                        if let Some(msg) = extra {
                            ctx.emit(Event::new(K_NOTE, &agent, msg));
                        }
                        ctx.stagger.release();
                        return fail(f.reason);
                    }
                }
            }
            Err(f) if !blind => {
                ctx.stagger.release();
                return fail(f.reason);
            }
            // a verdict given without reading the code could reject a real finding
            _ => {
                ctx.stagger.release();
                return fail(format!("{who} could not read the code: its sandbox refused to start every command"));
            }
        }
    };
    match apply(g, &raw) {
        Ok(out) => {
            let kept: Vec<&Finding> = out.iter().filter(|f| f.verdict != REJECTED).collect();
            ctx.emit(Event::new(K_DONE, &agent, format!("{} of {} kept{}", kept.len(), g.findings.len(), adjusted(&g.findings, &kept))));
            (out, None)
        }
        Err(e) => fail(e),
    }
}

/// Turns the returned verdicts into findings. A finding the model said nothing about stays, marked
/// unverified: silence is not a rejection. A payload carrying no verdicts key at all is different — the
/// process answered something else — and degrades the group.
fn apply(g: &Group, raw: &str) -> Result<Vec<Finding>, String> {
    #[derive(Deserialize)]
    struct Out {
        #[serde(default)]
        verdicts: Vec<Verdict>,
    }
    if !finding::answered(raw, Stage::Verify) {
        return Err(format!("verify {} returned no verdicts object", g.name));
    }
    let out: Out = serde_json::from_str(raw).map_err(|e| format!("decode verdicts for {}: {e}", g.name))?;
    // the last verdict for an id wins, as a map keyed by id would have it
    let by_id: BTreeMap<&str, &Verdict> = out.verdicts.iter().map(|v| (v.id.as_str(), v)).collect();
    Ok(g.findings
        .iter()
        .cloned()
        .map(|f| match by_id.get(f.id.as_str()) {
            Some(v) => v.apply_to(f),
            None => Finding { verdict: UNVERIFIED.into(), ..f },
        })
        .collect())
}

/// Says what verification changed about a group beyond keeping or rejecting it. Most of what the stage
/// changes is severity, so a kept-count that did not move would read as a verifier that did nothing.
fn adjusted(before: &[Finding], after: &[&Finding]) -> String {
    let (mut lowered, mut raised, mut refined) = (0, 0, 0);
    for f in after {
        if let Some(old) = before.iter().find(|b| b.id == f.id) {
            match sev_weight(&f.severity).cmp(&sev_weight(&old.severity)) {
                std::cmp::Ordering::Less => lowered += 1,
                std::cmp::Ordering::Greater => raised += 1,
                _ => {}
            }
        }
        refined += (f.verdict == REFINED) as usize;
    }
    [(lowered, "lowered"), (raised, "raised"), (refined, "refined")]
        .iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, what)| format!(", {n} {what}"))
        .collect()
}

/// Buckets findings by directory, merges the thin buckets into one and caps how many groups result.
/// Directory approximates code locality, so one verifier reads that area once.
fn group(findings: &[Finding], limit: usize) -> Vec<Group> {
    let mut by_key: BTreeMap<String, Vec<Finding>> = BTreeMap::new();
    for f in findings {
        // a finding with no file and a repository-root file both land in the root bucket
        let key = match f.file.rsplit_once('/') {
            Some((dir, _)) if !dir.is_empty() => dir.to_string(),
            Some(_) => "/".into(),
            None => ".".into(),
        };
        by_key.entry(key).or_default().push(f.clone());
    }
    let merge = |a: Group, b: &Group| Group {
        keys: [a.keys, b.keys.clone()].concat(),
        findings: [a.findings, b.findings.clone()].concat(),
        ..Default::default()
    };
    let (mut groups, mut thin) = (Vec::new(), Group::default());
    for (key, list) in by_key {
        let g = Group { keys: vec![key], findings: list, ..Default::default() };
        if g.findings.len() < THIN_GROUP {
            thin = merge(thin, &g);
        } else {
            groups.push(g);
        }
    }
    if !thin.findings.is_empty() {
        groups.push(thin);
    }
    if limit == 0 || groups.len() <= limit {
        return groups;
    }
    // merge the smallest groups together until the count fits, taking whole groups rather than splitting one
    groups.sort_by_key(|g| g.findings.len());
    let rest = groups.split_off(groups.len() - limit + 1);
    let merged = groups.iter().fold(Group::default(), merge);
    let mut out = [vec![merged], rest].concat();
    out.sort_by_key(label);
    out
}

fn slug(key: &str) -> String {
    let mut out = String::new();
    for c in key.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
            out.push(c);
        } else if !out.ends_with('-') {
            // separators collapse to a dash rather than vanishing, so app/executor and appexecutor differ
            out.push('-');
        }
    }
    let out = out.trim_matches(|c| c == '-' || c == '.');
    if out.is_empty() { "root".into() } else { out.to_string() }
}

/// The group's filename-safe label: a separator here would silently create a nested directory.
fn label(g: &Group) -> String {
    if g.keys.is_empty() {
        return "root".into();
    }
    let named: Vec<String> = g.keys.iter().take(LABEL_DIRS).map(|k| slug(k)).collect();
    let more = g.keys.len().saturating_sub(LABEL_DIRS);
    named.join("+") + &if more > 0 { format!("+{more}-more") } else { String::new() }
}

/// Resolves each group's two names, suffixing any that collide: two distinct directories can slug to
/// one label and would otherwise share one archived prompt.
fn name_groups(groups: &mut [Group]) {
    fn free(base: String, taken: &mut HashSet<String>) -> String {
        let mut name = base.clone();
        let mut n = 2;
        while !taken.insert(name.clone()) {
            name = format!("{base}-{n}");
            n += 1;
        }
        name
    }
    let (mut names, mut shown) = (HashSet::new(), HashSet::new());
    for g in groups.iter_mut() {
        g.name = free(label(g), &mut names);
        // the displayed name stays short: the last element of the first key, since a directory's
        // leading path is the same for every group in one review
        let short = g.keys.first().map(|k| slug(k.trim_matches('/').rsplit('/').next().unwrap_or(k))).unwrap_or_else(|| "root".into());
        g.shown = free(short, &mut shown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(id: &str, file: &str, sev: &str) -> Finding {
        Finding {
            id: id.into(),
            file: file.into(),
            severity: sev.into(),
            confidence: 70,
            sources: vec![format!("src-{id}")],
            ..Default::default()
        }
    }

    #[test]
    fn grouping_merges_thin_directories_and_caps() {
        let list = vec![
            f("1", "app/a/x.go", "major"),
            f("2", "app/a/y.go", "minor"),
            f("3", "app/b/z.go", "minor"),
            f("4", "app/c/q.go", "minor"),
            f("5", "README.md", "minor"),
            f("6", "", "minor"),
        ];
        let g = group(&list, 6);
        assert_eq!(g.len(), 3);
        assert_eq!(g[0].keys, vec!["."], "a root file and a finding with no file share the root bucket");
        assert_eq!(g[1].keys, vec!["app/a"]);
        assert_eq!(g[2].keys, vec!["app/b", "app/c"], "thin buckets merge into one");
        // the cap merges whole groups, smallest first
        let capped = group(&list, 2);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped.iter().map(|g| g.findings.len()).sum::<usize>(), 6);
        assert!(group(&[], 6).is_empty());
    }

    #[test]
    fn labels_are_filename_safe_and_collision_free() {
        let mut groups = vec![
            Group { keys: vec!["app/executor".into()], ..Default::default() },
            Group { keys: vec!["app-executor".into()], ..Default::default() },
            Group { keys: vec!["a".into(), "b".into(), "c".into(), "d".into(), "e".into()], ..Default::default() },
            Group { keys: vec!["../..".into()], ..Default::default() },
        ];
        name_groups(&mut groups);
        assert_eq!(groups[0].name, "app-executor");
        assert_eq!(groups[1].name, "app-executor-2");
        assert_eq!(groups[2].name, "a+b+c+2-more");
        assert_eq!(groups[3].name, "root");
        assert_eq!((groups[0].shown.as_str(), groups[1].shown.as_str()), ("executor", "app-executor"));
    }

    #[test]
    fn verdicts_apply_and_silence_is_not_a_rejection() {
        let g = Group {
            findings: vec![f("a", "x.go", "major"), f("b", "x.go", "major"), f("c", "x.go", "minor"), f("d", "x.go", "minor")],
            ..Default::default()
        };
        let raw = r#"{"verdicts":[
            {"id":"a","verdict":"refined","severity":"minor","line":9,"title":"","reason":"overstated","confidence":"55"},
            {"id":"b","verdict":"rejected","reason":"guarded upstream","severity":"critical"},
            {"id":"c","verdict":"looks fine"},
            {"id":"zzz","verdict":"confirmed"}]}"#;
        let out = apply(&g, raw).unwrap();
        assert_eq!((out[0].verdict.as_str(), out[0].severity.as_str(), out[0].line, out[0].confidence), (REFINED, "minor", 9, 55));
        assert_eq!((out[1].verdict.as_str(), out[1].severity.as_str()), (REJECTED, "major"), "only a refined verdict carries corrections");
        assert_eq!(out[1].reason, "guarded upstream");
        assert_eq!(out[2].verdict, UNVERIFIED, "a verdict outside the enum is not a judgment");
        assert_eq!(out[3].verdict, UNVERIFIED);
        assert!(apply(&g, r#"{"findings":[]}"#).is_err());
        let kept: Vec<&Finding> = out.iter().filter(|f| f.verdict != REJECTED).collect();
        assert_eq!(adjusted(&g.findings, &kept), ", 1 lowered, 1 refined");
    }
}
