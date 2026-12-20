//! The dedupe stage: duplicate findings across sources are grouped, and each group is sorted into
//! findings, open questions or pre-existing issues.
//!
//! The model returns groups of ids and nothing else. Every field of a merged finding — text, location,
//! severity, the corroboration boost — is derived here from the inputs those ids name. That keeps the
//! stage's output to a few tokens per finding, makes the arithmetic exact, and means a finding's text
//! cannot be reworded or lost on its way through.

use super::find::{Fault, Source};
use super::limit::Recovery;
use super::{Ctx, Event, K_DONE, K_FINDINGS, K_NOTE, K_RETRIED, K_STARTED, MAX_ATTEMPTS};
use crate::check::quota_group;
use crate::exec::Request;
use crate::finding::{self, Finding, KIND_PRE_EXISTING, KIND_QUESTION, Stage, StageRun, sev_weight};
use crate::task;
use crate::util::{de_str, de_strs, fmt_duration};
use serde::Deserialize;
use std::collections::HashSet;

const NAME: &str = "dedupe";
const BUCKET_QUESTION: &str = "open_question";
const BUCKET_PRE_EXISTING: &str = "pre_existing";

#[derive(Default)]
pub(super) struct Output {
    pub findings: Vec<Finding>,
    pub open_questions: Vec<Finding>,
    pub pre_existing: Vec<Finding>,
    pub warning: Option<String>,
    pub stage: StageRun,
}

#[derive(Deserialize, Default, Debug)]
#[serde(default)]
struct Group {
    #[serde(deserialize_with = "de_strs")]
    ids: Vec<String>,
    #[serde(deserialize_with = "de_str")]
    bucket: String,
    #[serde(deserialize_with = "de_str")]
    title: String,
    #[serde(deserialize_with = "de_str")]
    body: String,
}

fn inputs_of(sources: &[Source]) -> Vec<Finding> {
    sources.iter().filter(|s| s.ok()).flat_map(|s| s.findings.iter().cloned()).collect()
}

/// Every finding on its own, in the list its finder named: what the stage yields without a model.
pub(super) fn ungrouped(sources: &[Source]) -> Output {
    passthrough(&inputs_of(sources))
}

pub(super) fn run(ctx: &Ctx<'_>, sources: &[Source]) -> Result<Output, String> {
    let cfg = ctx.cfg;
    let inputs = inputs_of(sources);

    // a duplicate needs two processes pointing at the same place. When no file is named by findings from
    // two different sources there is nothing for a model to group, and a run here would be paid for
    // an answer already known: every finding stands alone, in the bucket its finder gave it.
    if !overlap(&inputs) {
        let note = if inputs.is_empty() { "skipped: no findings" } else { "mechanical: no file reported by more than one source" };
        ctx.emit(Event::new(K_NOTE, NAME, note));
        return Ok(Output { stage: StageRun { note: note.into(), ..Default::default() }, ..passthrough(&inputs) });
    }

    // resolved through the profile, not the set: a profile may override which binary groups the findings
    let (stage, mut runner) = cfg.set.resolve_stage(cfg.profile, NAME).map_err(|e| format!("resolve dedupe stage: {e}"))?;
    let mut stage_note = String::new();
    if let Some(next) = ctx.quota.resolve_initial(&runner, &[], &cfg.cancel) {
        ctx.emit(Event::new(K_NOTE, NAME, format!("{runner} quota limited, falling back to {next}")));
        stage_note = format!("fallback: {next}");
        runner = next;
    }
    let vars = cfg.compose.with(&[("FINDINGS", finding::dedupe_block(&inputs)), ("SOURCES", sources_block(sources))]);
    let text = vars.render(&stage.body).map_err(|e| format!("compose dedupe prompt: {e}"))?;
    ctx.save(
        &format!("{}/{NAME}.md", task::STAGE_PROMPT_DIR),
        format!("{text}{}", ctx.schema_suffix(&runner.executor, Stage::Dedupe)).as_bytes(),
    );
    ctx.emit(Event::new(K_STARTED, NAME, format!("grouping {} findings", inputs.len())));

    let mut stage_run = StageRun {
        executor: runner.executor.clone(),
        model: runner.model.clone(),
        effort: runner.effort.clone(),
        note: stage_note,
        ..Default::default()
    };
    // retried once: this is a single call standing between every finder's completed work and the report
    let mut normal_attempts = 0usize;
    let mut waits_done = 0usize;
    let mut tried_groups = vec![quota_group(&runner)];
    let fault = loop {
        let req = Request {
            prompt: &text,
            model: &runner.model,
            effort: &runner.effort,
            schema: Some(finding::schema(Stage::Dedupe)),
            raw: None,
            raw_err: None,
            cancel: &cfg.cancel,
        };
        let result = cfg.runners.get(&runner.executor).run(req, &|kind, t| ctx.forward(NAME, false, kind, t));
        stage_run.record_attempt(&result);
        let fault = match super::find::judge(NAME, result).and_then(|raw| parse(&raw).map_err(Fault::from)) {
            Ok(groups) => {
                let (mut out, notes) = apply(&groups, &inputs);
                for note in notes {
                    ctx.emit(Event::new(K_NOTE, NAME, note));
                }
                ctx.emit(Event::new(K_FINDINGS, NAME, "").with(&out.findings));
                ctx.emit(Event::new(K_DONE, NAME, format!("{} findings from {} inputs", out.findings.len(), inputs.len())));
                out.stage = stage_run;
                return Ok(out);
            }
            Err(f) if f.rate_limited => {
                if cfg.cancel.is_set() {
                    break f.reason;
                }
                match ctx.quota.on_rate_limit(&runner, &[], f.reset_at, &tried_groups, waits_done, &cfg.cancel) {
                    Recovery::Fallback(next) => {
                        ctx.emit(Event::new(K_NOTE, NAME, format!("{runner} rate limited, falling back to {next}")));
                        if runner.executor != next.executor {
                            ctx.save(
                                &format!("{}/{NAME}.md", task::STAGE_PROMPT_DIR),
                                format!("{text}{}", ctx.schema_suffix(&next.executor, Stage::Dedupe)).as_bytes(),
                            );
                        }
                        stage_run.executor = next.executor.clone();
                        stage_run.model = next.model.clone();
                        stage_run.effort = next.effort.clone();
                        stage_run.note = format!("fallback: {next}");
                        runner = next;
                        let g = quota_group(&runner);
                        if !tried_groups.contains(&g) {
                            tried_groups.push(g);
                        }
                        normal_attempts = 0;
                        continue;
                    }
                    Recovery::Wait { runner: next, wait } => {
                        waits_done += 1;
                        ctx.emit(Event::new(
                            K_NOTE,
                            NAME,
                            format!("rate limited, waiting {} for quota reset (Ctrl-C to cancel)", fmt_duration(wait)),
                        ));
                        let ok = ctx.quota.wait(wait, &cfg.cancel, |rem| {
                            ctx.emit(Event::new(K_NOTE, NAME, format!("still waiting for quota reset ({} left)", fmt_duration(rem))));
                        });
                        if !ok {
                            break f.reason;
                        }
                        ctx.quota.clear_group(&next, chrono::Utc::now());
                        if next != runner {
                            if runner.executor != next.executor {
                                ctx.save(
                                    &format!("{}/{NAME}.md", task::STAGE_PROMPT_DIR),
                                    format!("{text}{}", ctx.schema_suffix(&next.executor, Stage::Dedupe)).as_bytes(),
                                );
                            }
                            stage_run.executor = next.executor.clone();
                            stage_run.model = next.model.clone();
                            stage_run.effort = next.effort.clone();
                            stage_run.note = format!("fallback: {next}");
                            runner = next;
                        }
                        normal_attempts = 0;
                        continue;
                    }
                    Recovery::GiveUp(extra) => {
                        if let Some(msg) = extra {
                            ctx.emit(Event::new(K_NOTE, NAME, msg));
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
        ctx.emit(Event::new(K_RETRIED, NAME, fault));
    };

    if cfg.cancel.is_set() {
        return Err(format!("dedupe stage: {fault}"));
    }
    // the finders' work is already paid for and is not thrown away over a failed dedupe: it goes on
    // ungrouped, and the report says so where the caller will read it
    let warning = format!("dedupe failed ({fault}); findings are reported ungrouped, with no cross-source confidence boost");
    ctx.emit(Event::new(K_NOTE, NAME, warning.clone()));
    stage_run.note = "fallback: ungrouped".into();
    Ok(Output { warning: Some(warning), stage: stage_run, ..passthrough(&inputs) })
}

/// Whether any file — or the no-file bucket a panel's arguments share — carries findings from two
/// distinct sources.
fn overlap(inputs: &[Finding]) -> bool {
    inputs.iter().enumerate().any(|(i, a)| inputs[i + 1..].iter().any(|b| a.file == b.file && a.sources != b.sources))
}

fn parse(raw: &str) -> Result<Vec<Group>, String> {
    #[derive(Deserialize)]
    struct Out {
        #[serde(default)]
        groups: Vec<Group>,
    }
    // the key must be present rather than merely decodable: an object of another shape leaves the list
    // empty without error, and the run would report no findings having discarded every source's work
    if !finding::answered(raw, Stage::Dedupe) {
        return Err("dedupe returned no groups object".into());
    }
    serde_json::from_str::<Out>(raw).map(|o| o.groups).map_err(|e| format!("decode dedupe output: {e}"))
}

/// Every input as its own finding, in the bucket its finder claimed for it.
fn passthrough(inputs: &[Finding]) -> Output {
    let mut out = Output::default();
    for f in inputs {
        route(&mut out, bucket_of(f), f.clone());
    }
    out
}

fn bucket_of(f: &Finding) -> &'static str {
    match f.kind.as_str() {
        KIND_QUESTION => BUCKET_QUESTION,
        KIND_PRE_EXISTING => BUCKET_PRE_EXISTING,
        _ => "finding",
    }
}

fn route(out: &mut Output, bucket: &str, mut f: Finding) {
    match bucket {
        BUCKET_QUESTION => {
            f.kind = KIND_QUESTION.into();
            out.open_questions.push(f)
        }
        BUCKET_PRE_EXISTING => {
            f.kind = KIND_PRE_EXISTING.into();
            out.pre_existing.push(f)
        }
        _ => {
            f.kind.clear();
            out.findings.push(f)
        }
    }
}

/// Builds the merged findings from the groups the model returned. Attribution is derived from the ids,
/// never taken from the model. A group naming an unknown id loses that id, a second claim on an input
/// is ignored, and an input no group claimed is kept as a finding of its own — so nothing a finder
/// reported can be dropped or double-counted here, whatever came back. Each of those is returned as a
/// note for the event log.
fn apply(groups: &[Group], inputs: &[Finding]) -> (Output, Vec<String>) {
    let mut out = Output::default();
    let mut claimed: HashSet<&str> = HashSet::new();
    let (mut unknown, mut reclaimed) = (Vec::new(), Vec::new());

    for g in groups {
        let mut members: Vec<&Finding> = Vec::new();
        for id in &g.ids {
            match inputs.iter().find(|f| &f.id == id) {
                None => unknown.push(id.clone()),
                Some(f) if claimed.insert(f.id.as_str()) => members.push(f),
                // one group listing an input twice merges it once; a second group claiming it does not
                Some(_) if members.iter().any(|m| &m.id == id) => {}
                Some(_) => reclaimed.push(id.clone()),
            }
        }
        let Some(base) = members.iter().copied().reduce(|a, b| {
            // the first of equals wins, so the clearest-by-position input is kept when nothing ranks them
            if (sev_weight(&b.severity), b.confidence) > (sev_weight(&a.severity), a.confidence) { b } else { a }
        }) else {
            continue;
        };
        let mut f = base.clone();
        f.id = members[0].id.clone();
        (f.sources, f.lenses) = (vec![], vec![]);
        for m in &members {
            for s in m.sources.iter().filter(|s| !f.sources.contains(s)).cloned().collect::<Vec<_>>() {
                f.sources.push(s);
            }
            for l in m.lenses.iter().filter(|l| !f.lenses.contains(l)).cloned().collect::<Vec<_>>() {
                f.lenses.push(l);
            }
        }
        let top = members.iter().map(|m| m.confidence).max().unwrap_or(0);
        let is_finding = g.bucket != BUCKET_QUESTION && g.bucket != BUCKET_PRE_EXISTING;
        // a source is a process: the boost counts distinct agents, so one agent raising an issue under
        // two lenses earns nothing. Open questions and pre-existing issues are never boosted.
        f.confidence = if is_finding && f.sources.len() > 1 { top.max((top + 10 * (f.sources.len() as i64 - 1)).min(99)) } else { top };
        if members.len() > 1 && !g.title.trim().is_empty() {
            f.title = g.title.trim().to_string();
            if !g.body.trim().is_empty() {
                f.body = g.body.trim().to_string();
            }
        }
        // a group may join one defect seen from two places; the places the kept text does not name stay
        // on the finding, so the fixer still sees every site
        let at = f.location();
        for m in &members {
            let loc = m.location();
            if !m.file.is_empty() && loc != at && !f.also.contains(&loc) {
                f.also.push(loc);
            }
        }
        route(&mut out, &g.bucket, f);
    }

    let mut notes = Vec::new();
    let orphans: Vec<&Finding> = inputs.iter().filter(|f| !claimed.contains(f.id.as_str())).collect();
    if !orphans.is_empty() {
        notes.push(format!(
            "{} findings dedupe did not group, kept as-is: {}",
            orphans.len(),
            orphans.iter().map(|f| f.id.as_str()).collect::<Vec<_>>().join(", ")
        ));
        for f in orphans {
            route(&mut out, bucket_of(f), f.clone());
        }
    }
    if !unknown.is_empty() {
        notes.push(format!("dedupe named ids that are not inputs, ignored: {}", unknown.join(", ")));
    }
    if !reclaimed.is_empty() {
        notes.push(format!("dedupe put an input in more than one group, first group kept: {}", reclaimed.join(", ")));
    }
    (out, notes)
}

/// States what actually ran. A degraded source has to be loud here as well as in the report, since the
/// prompt tells the model to take this roster as fact.
fn sources_block(sources: &[Source]) -> String {
    let mut lines = Vec::new();
    let degraded: Vec<&str> = sources.iter().filter(|s| !s.ok()).map(|s| s.spec.name.as_str()).collect();
    for s in sources {
        let what = if !s.ok() {
            "DEGRADED, reported nothing".to_string()
        } else if s.findings.is_empty() {
            "reported no findings".to_string()
        } else {
            format!("reported {} findings: {}", s.findings.len(), s.findings.iter().map(|f| f.id.as_str()).collect::<Vec<_>>().join(", "))
        };
        lines.push(format!("- {} (lenses: {}) {what}", s.spec.name, s.spec.lenses.join(", ")));
    }
    let mut head = format!("{} sources ran, {} reported.", sources.len(), sources.len() - degraded.len());
    if !degraded.is_empty() {
        head += &format!(" This run is DEGRADED: {} reported nothing.", degraded.join(", "));
    }
    format!("{head}\n{}", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(id: &str, src: &str, sev: &str, conf: i64) -> Finding {
        Finding {
            id: id.into(),
            sources: vec![src.into()],
            lenses: vec![format!("lens-{src}")],
            severity: sev.into(),
            confidence: conf,
            title: format!("title {id}"),
            body: format!("body {id}"),
            ..Default::default()
        }
    }

    fn groups(raw: &str) -> Vec<Group> {
        parse(raw).unwrap()
    }

    #[test]
    fn merge_derives_everything_from_the_inputs() {
        let inputs = vec![f("a-1", "a", "minor", 60), f("b-1", "b", "major", 70), f("a-2", "a", "minor", 40)];
        let (out, notes) =
            apply(&groups(r#"{"groups":[{"ids":["a-1","b-1"],"bucket":"finding"},{"ids":["a-2"],"bucket":"open_question"}]}"#), &inputs);
        assert!(notes.is_empty());
        let m = &out.findings[0];
        assert_eq!(m.id, "a-1");
        assert_eq!(m.sources, vec!["a", "b"]);
        assert_eq!(m.lenses, vec!["lens-a", "lens-b"]);
        assert_eq!((m.severity.as_str(), m.confidence), ("major", 80), "highest severity, highest confidence + 10 per extra source");
        assert_eq!(m.title, "title b-1", "text comes from the strongest input when the model writes none");
        assert_eq!((out.open_questions.len(), out.open_questions[0].confidence), (1, 40));
        assert!(m.also.is_empty(), "members at one location add nothing");
        let mut far = inputs.clone();
        (far[0].file, far[0].line) = ("caller.go".into(), 7);
        (far[1].file, far[1].line) = ("def.go".into(), 40);
        let (out, _) = apply(&groups(r#"{"groups":[{"ids":["a-1","b-1"],"bucket":"finding"}]}"#), &far);
        assert_eq!((out.findings[0].location(), out.findings[0].also.clone()), ("def.go:40".to_string(), vec!["caller.go:7".to_string()]));
    }

    #[test]
    fn one_process_cannot_corroborate_itself() {
        let inputs = vec![f("a-1", "a", "major", 70), f("a-2", "a", "major", 60)];
        let (out, _) = apply(&groups(r#"{"groups":[{"ids":["a-1","a-2"],"bucket":"finding","title":"merged","body":"both"}]}"#), &inputs);
        assert_eq!(out.findings[0].confidence, 70, "two findings from one agent are one source");
        assert_eq!((out.findings[0].title.as_str(), out.findings[0].body.as_str()), ("merged", "both"));
        // the cap never lowers a confidence that was already above it
        let inputs = vec![f("a-1", "a", "major", 100), f("b-1", "b", "major", 95)];
        assert_eq!(apply(&groups(r#"{"groups":[{"ids":["a-1","b-1"],"bucket":"finding"}]}"#), &inputs).0.findings[0].confidence, 100);
    }

    #[test]
    fn nothing_is_lost_or_double_counted_whatever_comes_back() {
        let mut q = f("b-2", "b", "minor", 30);
        q.kind = KIND_PRE_EXISTING.into();
        let inputs = vec![f("a-1", "a", "major", 70), f("b-1", "b", "major", 70), q];
        let raw = r#"{"groups":[
            {"ids":["a-1","a-1","ghost"],"bucket":"finding","title":"ignored for a group of one"},
            {"ids":["a-1"],"bucket":"pre_existing"},
            {"ids":[],"bucket":"finding"}]}"#;
        let (out, notes) = apply(&groups(raw), &inputs);
        assert_eq!(out.findings.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(), vec!["a-1", "b-1"]);
        assert_eq!(out.findings[0].title, "title a-1");
        assert_eq!(out.pre_existing.len(), 1, "an ungrouped input lands in the bucket its finder claimed");
        assert_eq!(notes.len(), 3);
        assert!(notes[0].contains("b-1, b-2") && notes[1].contains("ghost") && notes[2].contains("a-1"));
    }

    #[test]
    fn a_model_is_asked_only_when_two_sources_meet_in_a_file() {
        let at = |id: &str, src: &str, file: &str| Finding { file: file.into(), ..f(id, src, "major", 70) };
        assert!(!overlap(&[]));
        assert!(!overlap(&[at("a-1", "a", "x.go"), at("a-2", "a", "x.go")]), "one source cannot corroborate itself");
        assert!(!overlap(&[at("a-1", "a", "x.go"), at("b-1", "b", "y.go")]));
        assert!(overlap(&[at("a-1", "a", "x.go"), at("b-1", "b", "y.go"), at("b-2", "b", "x.go")]));
        assert!(overlap(&[at("a-1", "a", ""), at("b-1", "b", "")]), "file-less points from two panelists may be one point");
    }

    #[test]
    fn another_shape_is_not_an_answer() {
        assert!(parse(r#"{"findings":[]}"#).is_err());
        assert!(parse(r#"{"groups":[{"ids":"a-1","bucket":null}]}"#).is_ok(), "types are read leniently");
    }
}
