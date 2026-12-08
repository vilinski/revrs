//! The event subscriber that renders a run as timestamped lines on stderr.
//!
//! Two densities. `full` is for a person at a terminal: every line a model says and a heartbeat of what
//! each agent is doing. `brief` is for a caller that tails the log into its own context: stage changes,
//! starts, completions, retries, degradations and notes only — the rest is in events.jsonl, on disk,
//! where reading it costs nothing until someone wants it.

use crate::finding::Report;
use crate::pipeline::{self as p, Event};
use crate::prompt::{AgentSpec, name_color};
use crate::util::fmt_duration;
use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc::Receiver;
use std::time::Duration;

/// How often one agent's tool calls reach the log. Between beats only the newest is kept.
const HEARTBEAT: chrono::Duration = chrono::Duration::seconds(15);
const MIN_NAME_WIDTH: usize = "verify root".len();

pub struct Progress<W: Write> {
    pub out: W,
    pub full: bool,
    pub color: bool,
    pub roster: Vec<AgentSpec>,
    beats: HashMap<String, chrono::DateTime<chrono::Utc>>,
}

impl<W: Write> Progress<W> {
    pub fn new(out: W, full: bool, color: bool, roster: Vec<AgentSpec>) -> Self {
        Self { out, full, color, roster, beats: HashMap::new() }
    }

    /// Renders events until the pipeline drops its sender.
    pub fn run(&mut self, events: Receiver<Event>) {
        for ev in events {
            if let Some(what) = self.what(&ev) {
                self.line(&ev.at, &ev.agent, &what);
            }
        }
    }

    fn what(&mut self, ev: &Event) -> Option<String> {
        let text = ev.text.as_str();
        let opt = |prefix: &str, sep: &str| if text.is_empty() { prefix.to_string() } else { format!("{prefix}{sep}{text}") };
        let out = match ev.kind {
            p::K_STAGE => format!("── {} ──", ev.stage),
            p::K_STARTED if text.is_empty() => "started".to_string(),
            p::K_STARTED => format!("started [{text}]"),
            p::K_DONE => opt("done", ", "),
            p::K_RETRIED => format!("retrying: {text}"),
            p::K_DEGRADED => format!("degraded: {text}"),
            p::K_RATE_LIMIT => format!("rate limited: {text}"),
            p::K_CANCELED => format!("── canceled during {}: {text} ──", ev.stage),
            p::K_NOTE | p::K_DROPPED => text.to_string(),
            p::K_RESOLVED => return ev.launch.as_ref().map(|l| self.launch(l)),
            p::K_ACTIVITY | p::K_STATE if self.full => text.to_string(),
            p::K_PROGRESS if self.full => {
                // a tool name is liveness, not a log line: one per agent per heartbeat
                if self.beats.get(&ev.agent).is_some_and(|last| ev.at - *last < HEARTBEAT) {
                    return None;
                }
                text.to_string()
            }
            _ => return None,
        };
        if out.is_empty() {
            return None;
        }
        self.beats.insert(ev.agent.clone(), ev.at);
        Some(out)
    }

    fn launch(&self, l: &p::Launch) -> String {
        let stages: Vec<String> =
            l.stages.iter().map(|s| format!("{} {}", s.name, if s.skipped { "skipped".to_string() } else { s.runner.clone() })).collect();
        let mut out = format!("{} / {}  profile {} ({})  {}", l.task, l.round, l.profile.name, l.profile.layer, stages.join(", "));
        if self.full {
            for a in &l.agents {
                out += &format!("\n         {}  {}  [{}]", a.name, a.runner, a.lenses.join(", "));
            }
        }
        for lens in &l.lenses {
            out += &format!("\n         lens {} from the {} layer: {}", lens.name, lens.layer, lens.source);
        }
        out
    }

    fn line(&mut self, at: &chrono::DateTime<chrono::Utc>, agent: &str, what: &str) {
        let width = self.roster.iter().map(|s| s.name.chars().count()).max().unwrap_or(0).max(MIN_NAME_WIDTH);
        let pad = " ".repeat(width.saturating_sub(agent.chars().count()));
        let name = if self.color && !agent.is_empty() { format!("{}{agent}\x1b[39m", name_color(agent)) } else { agent.to_string() };
        let stamp = at.with_timezone(&chrono::Local).format("%H:%M:%S");
        let _ = writeln!(self.out, "{stamp} {name}{pad}  {what}");
    }

    /// The run's closing summary, which the pipeline emits no event for.
    pub fn finish(&mut self, rep: &Report) {
        let at = rep.stats.finished_at;
        // most of a round's tokens are cache reads, billed at a tenth of input: the share says why a large
        // count can be cheap
        let share = match rep.cache_read_share() {
            Some((p, true)) => format!(" ({p}% cache reads)"),
            Some((p, false)) => format!(" (at least {p}% cache reads)"),
            None => String::new(),
        };
        let mut src = format!(
            "{}, sources {}/{}, {} tokens{share}",
            fmt_duration(Duration::from_millis(rep.stats.duration_ms.max(0) as u64)),
            rep.sources.reported,
            rep.sources.expected,
            rep.stats.tokens
        );
        src += &if rep.sources.degraded.is_empty() {
            ", degraded none".to_string()
        } else {
            format!(", DEGRADED: {}", rep.sources.degraded.join(", "))
        };
        let mut counts: Vec<(String, usize)> = Vec::new();
        for sev in ["critical", "major", "minor"] {
            let n = rep.findings.iter().filter(|f| f.severity == sev).count();
            if n > 0 {
                counts.push((sev.to_string(), n));
            }
        }
        let other = rep.findings.len() - counts.iter().map(|c| c.1).sum::<usize>();
        if other > 0 {
            counts.push(("unlabeled".into(), other));
        }
        let findings = if rep.findings.is_empty() {
            "no findings".to_string()
        } else {
            format!("{} findings: {}", rep.findings.len(), counts.iter().map(|(s, n)| format!("{n} {s}")).collect::<Vec<_>>().join(", "))
        };
        for what in ["── complete ──".to_string(), src, findings] {
            self.line(&at, "", &what);
        }
        for w in &rep.warnings {
            self.line(&at, "", &format!("warning: {w}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(full: bool, events: Vec<Event>) -> Vec<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        events.into_iter().for_each(|e| tx.send(e).unwrap());
        drop(tx);
        let mut pr = Progress::new(Vec::new(), full, false, vec![]);
        pr.run(rx);
        String::from_utf8(pr.out).unwrap().lines().map(|l| l[9..].trim().to_string()).collect()
    }

    #[test]
    fn brief_keeps_decisions_and_drops_chatter() {
        let evs = || {
            vec![
                Event::new(p::K_STARTED, "bugs", "bugs, impl"),
                Event::new(p::K_ACTIVITY, "bugs", "reading the diff"),
                Event::new(p::K_PROGRESS, "bugs", "Read a.go"),
                Event::new(p::K_PROGRESS, "bugs", "Read b.go"),
                Event::new(p::K_STATE, "bugs", "model: x"),
                Event::new(p::K_RETRIED, "bugs", "agent bugs stalled"),
                Event::new(p::K_FINDINGS, "bugs", ""),
                Event::new(p::K_DONE, "bugs", "2 findings"),
            ]
        };
        assert_eq!(
            lines(false, evs()),
            vec!["bugs         started [bugs, impl]", "bugs         retrying: agent bugs stalled", "bugs         done, 2 findings"]
        );
        let full = lines(true, evs());
        assert_eq!(full.len(), 5, "a tool call inside the heartbeat is held back: {full:?}");
        assert!(full.contains(&"bugs         reading the diff".to_string()));
    }

    #[test]
    fn summary() {
        let mut rep = Report::default();
        rep.sources.expected = 2;
        rep.sources.reported = 1;
        rep.sources.degraded = vec!["peer".into()];
        rep.findings = vec![crate::finding::Finding { severity: "major".into(), ..Default::default() }];
        rep.warnings = vec!["w".into()];
        rep.stats.tokens = 1000;
        let usage = |input, cache_read| crate::finding::Usage { input, cache_read, ..Default::default() };
        rep.sources.agents = vec![crate::finding::SourceStat { usage: usage(100, 600), ..Default::default() }];
        rep.stats.stages = vec![crate::finding::StageRun { usage: usage(100, 200), ..Default::default() }];
        let mut pr = Progress::new(Vec::new(), false, false, vec![]);
        pr.finish(&rep);
        let out = String::from_utf8(pr.out).unwrap();
        assert!(
            out.contains("sources 1/2")
                && out.contains("DEGRADED: peer")
                && out.contains("1 findings: 1 major")
                && out.contains("warning: w"),
            "{out}"
        );
        assert!(out.contains("1000 tokens (80% cache reads)"), "{out}");
        // codex gives one total and no breakdown: its tokens count as no cache reads, so the share is a floor
        rep.stats.tokens = 2000;
        let mut pr = Progress::new(Vec::new(), false, false, vec![]);
        pr.finish(&rep);
        let out = String::from_utf8(pr.out).unwrap();
        assert!(out.contains("2000 tokens (at least 40% cache reads)"), "{out}");
        // 800 of 2001 is 39.98%: a floor rounds down
        rep.stats.tokens = 2001;
        let mut pr = Progress::new(Vec::new(), false, false, vec![]);
        pr.finish(&rep);
        let out = String::from_utf8(pr.out).unwrap();
        assert!(out.contains("2001 tokens (at least 39% cache reads)"), "{out}");
        // without a usage breakdown there is no share to show
        let mut pr = Progress::new(Vec::new(), false, false, vec![]);
        pr.finish(&Report { stats: crate::finding::Stats { tokens: 5, ..Default::default() }, ..Default::default() });
        let out = String::from_utf8(pr.out).unwrap();
        assert!(out.contains(", 5 tokens, "), "{out}");
    }
}
