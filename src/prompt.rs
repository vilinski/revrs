//! The review prompt tree — profiles, lenses and stage prompts — resolved per file across the project,
//! user and embedded layers, and the composition of the prompt one agent or stage actually receives.
//!
//! Nothing here opens a caller's context file: context variables expand to absolute paths and the
//! agent reads them itself.

use include_dir::{Dir, include_dir};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

static DEFAULTS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/assets/defaults");

pub const EXECUTORS: [&str; 4] = ["claude", "codex", "agy", "opencode"];
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// The stages a profile's `stages:` block may name: the ones the pipeline dispatches.
pub const STAGES: [&str; 2] = ["dedupe", "verify"];
/// The closed substitution vocabulary. A prompt file naming anything else fails at load.
const VARIABLES: [&str; 7] = ["SCOPE", "GOAL", "PROFILE", "CONTEXT", "WORKDIR", "FINDINGS", "SOURCES"];
/// ANSI foreground digits: cyan, magenta, green, yellow, blue, red.
const PALETTE: [u8; 6] = [6, 5, 2, 3, 4, 1];
/// Closes the injected prior-round block. It lives beside the composer because the data and the guard
/// must not be separable: an agent told a prior round flagged something tends to confirm it.
const HISTORY_GUARD: &str = "Do not open prior rounds or other reviewers’ files.
Re-evaluate everything independently. A prior round reporting an issue is not evidence that it is real,
and a prior round missing one is not evidence that it is absent.";

/// One authored `model:` value, resolved: which binary, which of its models, how hard it thinks. One
/// field carries all three because they are not independent — `opus` means nothing to codex.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Runner {
    pub executor: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub effort: String,
}

impl Runner {
    /// Reads `<executor>[/<model>][:<effort>]`. Splits on the first slash, so a model name carrying one
    /// survives, and on the last colon, whose suffix must be a real effort — except under opencode,
    /// whose model ids carry colons of their own.
    pub fn parse(s: &str) -> Result<Runner, String> {
        let mut s = s.trim();
        let mut out = Runner::default();
        if s.is_empty() {
            return Ok(out);
        }
        if let Some(i) = s.rfind(':') {
            let effort = &s[i + 1..];
            if EFFORTS.contains(&effort) {
                out.effort = effort.to_string();
                s = &s[..i];
            } else if !s.starts_with("opencode/") {
                return Err(format!("unknown effort {effort:?}, want one of {EFFORTS:?}"));
            }
        }
        match s.split_once('/') {
            Some((_, "")) => {
                return Err(format!("no model after the slash in {s:?}, write the binary alone for its default"));
            }
            Some((e, m)) => (out.executor, out.model) = (e.to_string(), m.to_string()),
            None => out.executor = s.to_string(),
        }
        if !EXECUTORS.contains(&out.executor.as_str()) {
            return Err(format!("unknown executor {:?} in {s:?}, want one of {EXECUTORS:?}", out.executor));
        }
        Ok(out)
    }

    /// `self` with anything it omits taken from `fallback`. A model is never carried across binaries:
    /// that is the pairing this type exists to prevent. Only the effort can cross.
    pub fn or(mut self, fallback: &Runner) -> Runner {
        if self.executor.is_empty() {
            return fallback.clone();
        }
        if self.executor == fallback.executor && self.model.is_empty() {
            self.model = fallback.model.clone();
        }
        if self.effort.is_empty() {
            self.effort = fallback.effort.clone();
        }
        self
    }
}

impl std::fmt::Display for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.executor)?;
        if !self.model.is_empty() {
            write!(f, "/{}", self.model)?;
        }
        if !self.effort.is_empty() {
            write!(f, ":{}", self.effort)?;
        }
        Ok(())
    }
}

/// One roster entry. An agent is named for its lenses, never for its binary.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AgentSpec {
    pub name: String,
    pub lenses: Vec<String>,
    #[serde(flatten)]
    pub runner: Runner,
    /// The runner the profile named, when `--only` moved this agent off it.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub moved_from: String,
}

impl AgentSpec {
    fn validate(&self, lenses: &BTreeMap<String, Doc>) -> Result<(), String> {
        crate::task::check_name("agent", &self.name)?;
        if self.lenses.is_empty() {
            return Err(format!("agent {}: no lenses", self.name));
        }
        if let Some(l) = self.lenses.iter().find(|l| !lenses.contains_key(*l)) {
            return Err(format!("agent {}: unknown lens {l:?}", self.name));
        }
        Ok(())
    }
}

/// The foreground escape that colors one process's name in the log: stable per name, so an agent
/// keeps its color across runs without anyone assigning one.
pub fn name_color(name: &str) -> String {
    let h = name.bytes().fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    format!("\x1b[3{}m", PALETTE[h as usize % PALETTE.len()])
}

#[derive(Debug, Clone, Default)]
pub struct Doc {
    pub description: String,
    pub body: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct ProfileYaml {
    description: String,
    /// The profile whose body this one composes. A profile that differs only in its roster names the
    /// one that carries the text, so a severity bar is written once.
    extends: String,
    /// Hides a built-in profile: the file wins its path and then takes the profile out of the tree.
    disabled: bool,
    model: String,
    agents: Vec<AgentYaml>,
    stages: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct AgentYaml {
    name: String,
    lenses: Vec<String>,
    model: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct StageYaml {
    description: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct LensYaml {
    description: String,
    /// Hides a built-in lens: the file wins its path and then takes the lens out of the tree.
    disabled: bool,
}

/// A roster plus the shared body every agent in it composes, and the runner it resolves each stage to.
#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub description: String,
    pub body: String,
    pub runner: Runner,
    extends: String,
    agents: Vec<AgentSpec>,
    stages: BTreeMap<String, Runner>,
    /// The runner the profile named, when `--only` moved its own runner off it: the `--lenses` agent runs there.
    moved_from: String,
}

impl Profile {
    /// This profile with every runner on an executor outside `only` moved to one on an executor inside
    /// it: the profile's own runner when that is kept, else the first agent or stage runner that is. The
    /// whole runner moves, since a model never crosses binaries. An agent keeps its name and lenses, so
    /// what it looks for, and how rounds compare, stay the same; it carries the runner it left in
    /// `moved_from`. Also returns one line per stage that moved. Errs when nothing here is kept.
    pub fn only(&self, only: &[String]) -> Result<(Profile, Vec<String>), String> {
        if only.is_empty() {
            return Ok((self.clone(), vec![]));
        }
        if let Some(e) = only.iter().find(|e| !EXECUTORS.contains(&e.as_str())) {
            return Err(format!("--only: unknown executor {e:?}, want one of {EXECUTORS:?}"));
        }
        let kept = |r: &Runner| only.contains(&r.executor);
        let mut p = self.clone();
        let target = p
            .runners_mut()
            .find(|r| kept(r))
            .map(|r| r.clone())
            .ok_or_else(|| format!("--only {}: profile {} runs nothing on it to move the rest to", only.join(","), self.name))?;
        let stages = STAGES
            .iter()
            .map(|s| (s, self.stages.get(*s).unwrap_or(&self.runner)))
            .filter(|(_, r)| !kept(r))
            .map(|(s, r)| format!("stage {s}: {r} skipped by --only, runs on {target}"))
            .collect();
        if !kept(&p.runner) {
            p.moved_from = p.runner.to_string();
        }
        for a in p.agents.iter_mut().filter(|a| !kept(&a.runner)) {
            a.moved_from = a.runner.to_string();
        }
        for r in p.runners_mut().filter(|r| !kept(r)) {
            *r = target.clone();
        }
        Ok((p, stages))
    }

    /// Every runner the profile names, in the order `only` picks a target from: its own, each agent's, each stage's.
    /// Every runner the profile names: its default, its agents and its stages.
    pub fn runners(&self) -> impl Iterator<Item = &Runner> {
        std::iter::once(&self.runner).chain(self.agents.iter().map(|a| &a.runner)).chain(self.stages.values())
    }

    fn runners_mut(&mut self) -> impl Iterator<Item = &mut Runner> {
        std::iter::once(&mut self.runner).chain(self.agents.iter_mut().map(|a| &mut a.runner)).chain(self.stages.values_mut())
    }
}

/// A stage prompt: text only. Which runner executes it is the profile's decision.
#[derive(Debug, Clone)]
pub struct StagePrompt {
    pub name: String,
    pub description: String,
    pub body: String,
}

/// Which layer supplied one loaded file and what it contained. Two rounds of one task can use different
/// lens text, so this goes into the manifest.
#[derive(Debug, Clone, Serialize)]
pub struct FileOrigin {
    pub path: String,
    pub layer: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub hash: String,
}

struct FileRef {
    layer: &'static str,
    source: String,
    data: String,
}

/// The resolved prompt tree: what each file resolved to, not what is embedded.
pub struct Set {
    profiles: BTreeMap<String, Profile>,
    stages: BTreeMap<String, StagePrompt>,
    lenses: BTreeMap<String, Doc>,
    files: BTreeMap<String, FileRef>,
}

impl Set {
    /// Resolves the tree per file, lowest layer first so a higher one overwrites it. Overriding one
    /// lens does not orphan the others, and deleting one on disk falls back to the embedded copy.
    pub fn load(project: Option<&Path>, user: Option<&Path>) -> Result<Set, String> {
        let mut files: BTreeMap<String, FileRef> = BTreeMap::new();
        for f in embedded_files() {
            files.insert(f.0, FileRef { layer: "embedded", source: String::new(), data: f.1 });
        }
        for (layer, root) in [("user", user), ("project", project)] {
            let Some(root) = root else { continue };
            for sub in ["profiles", "stages", "lenses"] {
                let Ok(rd) = std::fs::read_dir(root.join(sub)) else { continue };
                for e in rd.filter_map(Result::ok) {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) != Some("md") || !p.is_file() {
                        continue;
                    }
                    let data = std::fs::read_to_string(&p).map_err(|e| format!("read {}: {e}", p.display()))?;
                    let rel = format!("{sub}/{}", e.file_name().to_string_lossy());
                    files.insert(rel, FileRef { layer, source: p.display().to_string(), data });
                }
            }
        }

        let mut set = Set { profiles: BTreeMap::new(), stages: BTreeMap::new(), lenses: BTreeMap::new(), files };
        for (rel, file) in &set.files {
            let name = rel.rsplit('/').next().unwrap_or(rel).trim_end_matches(".md").to_string();
            let (meta, body) = crate::frontmatter::split(&file.data).map_err(|e| format!("{rel}: {e}"))?;
            check_variables(&body).map_err(|e| format!("{rel}: {e}"))?;
            let body = body.trim().to_string();
            let wrap = |e: String| format!("{rel}: {e}");
            if rel.starts_with("profiles/") {
                if let Some(p) = parse_profile(&name, &meta, body).map_err(wrap)? {
                    set.profiles.insert(name.clone(), p);
                }
            } else if rel.starts_with("stages/") {
                let fm: StageYaml = yaml(&meta).map_err(wrap)?;
                set.stages.insert(name.clone(), StagePrompt { name, description: fm.description, body });
            } else {
                let fm: LensYaml = yaml(&meta).map_err(wrap)?;
                if !fm.disabled {
                    set.lenses.insert(name, Doc { description: fm.description, body });
                }
            }
        }
        // a roster-only profile takes the body of the one it names; no chains, so what an agent is told
        // is always one file away from the profile that was asked for
        let bodies: BTreeMap<String, (String, bool)> =
            set.profiles.iter().map(|(n, p)| (n.clone(), (p.body.clone(), p.extends.is_empty()))).collect();
        for p in set.profiles.values_mut().filter(|p| !p.extends.is_empty()) {
            if !p.body.is_empty() {
                return Err(format!("profile {}: has a body of its own and extends {:?}; keep one", p.name, p.extends));
            }
            match bodies.get(&p.extends) {
                Some((body, true)) => p.body = body.clone(),
                Some(_) => return Err(format!("profile {}: extends {:?}, which itself extends another", p.name, p.extends)),
                None => return Err(format!("profile {}: extends unknown profile {:?}", p.name, p.extends)),
            }
        }
        for p in set.profiles.values() {
            if let Some(s) = p.stages.keys().find(|s| !STAGES.contains(&s.as_str())) {
                return Err(format!("profile {}: unknown stage {s:?}, want one of {STAGES:?}", p.name));
            }
            if p.agents.is_empty() {
                return Err(format!("profile {}: roster is empty", p.name));
            }
            let mut seen = std::collections::HashSet::new();
            for a in &p.agents {
                a.validate(&set.lenses).map_err(|e| format!("profile {}: {e}", p.name))?;
                if !seen.insert(&a.name) {
                    return Err(format!("profile {}: duplicate agent name {:?}", p.name, a.name));
                }
            }
        }
        Ok(set)
    }

    pub fn profile(&self, name: &str) -> Result<&Profile, String> {
        self.profiles
            .get(name)
            .ok_or_else(|| format!("unknown profile {name:?}, have {}", self.profiles.keys().cloned().collect::<Vec<_>>().join(", ")))
    }

    pub fn profiles(&self) -> impl Iterator<Item = &Profile> {
        self.profiles.values()
    }

    pub fn stage(&self, name: &str) -> Result<&StagePrompt, String> {
        self.stages.get(name).ok_or_else(|| format!("unknown stage {name:?}"))
    }

    pub fn lenses(&self) -> impl Iterator<Item = (&String, &Doc)> {
        self.lenses.iter()
    }

    pub fn provenance(&self) -> Vec<FileOrigin> {
        self.files.keys().filter_map(|rel| self.origin(rel)).collect()
    }

    pub fn origin(&self, rel: &str) -> Option<FileOrigin> {
        let f = self.files.get(rel)?;
        let hash = Sha256::digest(f.data.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        Some(FileOrigin { path: rel.to_string(), layer: f.layer, source: f.source.clone(), hash })
    }

    /// The unparsed text of the file that won the precedence chain, front matter included.
    pub fn content(&self, rel: &str) -> Option<&str> {
        self.files.get(rel).map(|f| f.data.as_str())
    }

    pub fn file_paths(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }

    /// The resolved roster. A non-empty `lens_override` replaces it with a single agent carrying every
    /// named lens — one viewpoint, not two corroborating votes — on the profile's own runner.
    pub fn roster(&self, profile: &Profile, lens_override: &[String]) -> Result<Vec<AgentSpec>, String> {
        if lens_override.is_empty() {
            return Ok(profile.agents.clone());
        }
        let spec = AgentSpec {
            name: "lenses".into(),
            lenses: lens_override.to_vec(),
            runner: profile.runner.clone(),
            moved_from: profile.moved_from.clone(),
        };
        spec.validate(&self.lenses).map_err(|e| format!("lens override: {e}"))?;
        Ok(vec![spec])
    }

    /// The stage prompt a profile runs and the runner it runs on: the profile's `stages:` entry when it
    /// has one, with anything that entry omits taken from the profile's `model:`.
    pub fn resolve_stage(&self, profile: &Profile, name: &str) -> Result<(StagePrompt, Runner), String> {
        let st = self.stage(name)?.clone();
        Ok((st, profile.stages.get(name).unwrap_or(&profile.runner).clone()))
    }

    /// One agent's prompt: the profile body, then every lens the entry carries, then substitution, then
    /// the injected history.
    pub fn compose_agent(&self, profile: &Profile, spec: &AgentSpec, opts: &Compose) -> Result<String, String> {
        let mut parts = Vec::new();
        if !profile.body.is_empty() {
            parts.push(profile.body.as_str());
        }
        for name in &spec.lenses {
            let lens = self.lenses.get(name).ok_or_else(|| format!("agent {}: unknown lens {name:?}", spec.name))?;
            if !lens.body.is_empty() {
                parts.push(lens.body.as_str());
            }
        }
        opts.render(&parts.join("\n\n")).map_err(|e| format!("agent {}: {e}", spec.name))
    }
}

/// The `{{VAR}}` substitutions for one prompt and the prior-round inventory appended after them.
/// Context variables carry absolute paths, never file contents.
#[derive(Default, Clone)]
pub struct Compose {
    pub vars: HashMap<String, String>,
    pub history: String,
}

impl Compose {
    pub fn with(&self, extra: &[(&str, String)]) -> Compose {
        let mut out = self.clone();
        for (k, v) in extra {
            out.vars.insert((*k).to_string(), v.clone());
        }
        out
    }

    /// Substitutes every variable in one pass and appends the history block with its guard. One pass
    /// matters: `{{FINDINGS}}` carries model-authored text that routinely quotes template syntax, and a
    /// re-scan of the result would read a finding about an unescaped `{{message}}` as an unresolved
    /// variable of this prompt.
    pub fn render(&self, body: &str) -> Result<String, String> {
        let mut out = String::with_capacity(body.len());
        // Optional path bullets stand alone. Keep inline substitutions in custom templates compatible.
        for line in body.split_inclusive('\n') {
            let mut rest = line;
            if let Some(bullet) = line.strip_prefix("<!-- optional -->") {
                let key = bullet.strip_prefix("- `{{").and_then(|s| s.split_once("}}` "));
                if matches!(key, Some((name @ ("PROFILE" | "GOAL" | "CONTEXT"), _))
                    if self.vars.get(name).is_some_and(|v| v == crate::cli::NONE_PROVIDED))
                {
                    continue;
                }
                rest = bullet;
            }
            while let Some(i) = rest.find("{{") {
                out.push_str(&rest[..i]);
                let after = &rest[i + 2..];
                match after.find("}}") {
                    Some(j) if is_var_name(&after[..j]) => {
                        let name = &after[..j];
                        out.push_str(self.vars.get(name).ok_or_else(|| format!("unresolved variable {{{{{name}}}}}"))?);
                        rest = &after[j + 2..];
                    }
                    _ => {
                        out.push_str("{{");
                        rest = after;
                    }
                }
            }
            out.push_str(rest);
        }
        let history = self.history.trim();
        if !history.is_empty() {
            out.push_str("\n\n");
            out.push_str(history);
            out.push_str("\n\n");
            out.push_str(HISTORY_GUARD);
        }
        Ok(out)
    }
}

fn is_var_name(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn check_variables(body: &str) -> Result<(), String> {
    let mut rest = body;
    while let Some(i) = rest.find("{{") {
        let after = &rest[i + 2..];
        if let Some(j) = after.find("}}") {
            let name = &after[..j];
            if is_var_name(name) && !VARIABLES.contains(&name) {
                return Err(format!("unknown variable {{{{{name}}}}}, vocabulary is {}", VARIABLES.join(", ")));
            }
        }
        rest = after;
    }
    Ok(())
}

fn yaml<T: for<'de> Deserialize<'de> + Default>(meta: &str) -> Result<T, String> {
    if meta.trim().is_empty() {
        return Ok(T::default());
    }
    let v: Option<T> = serde_yaml_ng::from_str(meta).map_err(|e| format!("parse front matter: {e}"))?;
    Ok(v.unwrap_or_default())
}

fn parse_profile(name: &str, meta: &str, body: String) -> Result<Option<Profile>, String> {
    let fm: ProfileYaml = yaml(meta)?;
    if fm.disabled {
        return Ok(None);
    }
    let mut base = Runner::parse(&fm.model).map_err(|e| format!("profile {name}: {e}"))?;
    if base.executor.is_empty() {
        base.executor = "claude".into();
    }
    let mut agents = Vec::new();
    for a in fm.agents {
        let run = Runner::parse(&a.model).map_err(|e| format!("profile {name}: agent {}: {e}", a.name))?;
        agents.push(AgentSpec { name: a.name, lenses: a.lenses, runner: run.or(&base), ..Default::default() });
    }
    let mut stages = BTreeMap::new();
    for (stage, over) in fm.stages {
        let run = Runner::parse(&over).map_err(|e| format!("profile {name}: stage {stage}: {e}"))?;
        if run.executor.is_empty() {
            return Err(format!("profile {name}: stage {stage}: empty runner, want <binary>[/<model>][:<effort>]"));
        }
        // completed here, as an agent is, so moving the profile runner later cannot change a stage left in place
        stages.insert(stage, run.or(&base));
    }
    Ok(Some(Profile {
        name: name.to_string(),
        description: fm.description,
        body,
        runner: base,
        extends: fm.extends,
        agents,
        stages,
        moved_from: String::new(),
    }))
}

fn embedded_files() -> Vec<(String, String)> {
    fn walk(dir: &Dir<'_>, out: &mut Vec<(String, String)>) {
        for f in dir.files() {
            let rel = f.path().to_string_lossy().replace('\\', "/");
            if rel.ends_with(".md") {
                out.push((rel, f.contents_utf8().unwrap_or_default().to_string()));
            }
        }
        dir.dirs().for_each(|d| walk(d, out));
    }
    let mut out = Vec::new();
    walk(&DEFAULTS, &mut out);
    out
}

/// Creates `path` with `data` unless something is already there; never overwrites, never follows a
/// link out of the destination.
pub fn write_new(path: &Path, data: &str) -> Result<bool, String> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    use std::io::Write;
    let mut f =
        std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(data.as_bytes()).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_grammar() {
        let r = Runner::parse("claude/opus:high").unwrap();
        assert_eq!((r.executor.as_str(), r.model.as_str(), r.effort.as_str()), ("claude", "opus", "high"));
        assert_eq!(Runner::parse("codex:high").unwrap().model, "");
        assert!(Runner::parse("claude/").is_err());
        assert!(Runner::parse("claude/opus:hgih").is_err());
        assert!(Runner::parse("gemini/x").is_err());
        let oc = Runner::parse("opencode/ollama/qwen3:8b").unwrap();
        assert_eq!((oc.model.as_str(), oc.effort.as_str()), ("ollama/qwen3:8b", ""));
        assert_eq!(Runner::parse("opencode/openrouter/x:free:high").unwrap().effort, "high");
        assert_eq!(r.to_string(), "claude/opus:high");
    }

    #[test]
    fn runner_inheritance_never_crosses_a_model_between_binaries() {
        let base = Runner::parse("claude/opus:high").unwrap();
        let codex = Runner::parse("codex").unwrap().or(&base);
        assert_eq!((codex.model.as_str(), codex.effort.as_str()), ("", "high"));
        let same = Runner::parse("claude:low").unwrap().or(&base);
        assert_eq!((same.model.as_str(), same.effort.as_str()), ("opus", "low"));
        assert_eq!(Runner::default().or(&base), base);
    }

    #[test]
    fn embedded_tree_loads_and_resolves() {
        let set = Set::load(None, None).unwrap();
        assert_eq!(set.profiles().count(), 6);
        assert_eq!(set.lenses().count(), 10);
        let p = set.profile("comprehensive").unwrap();
        let roster = set.roster(p, &[]).unwrap();
        assert_eq!(roster.len(), 4);
        assert_eq!(roster[3].runner.executor, "codex");
        assert!(set.profile("nope").is_err());
        // a profile on one CLI is --only: every agent and both stages move to the kept runner
        let (cx, _) = p.only(&["codex".into()]).unwrap();
        assert!(set.roster(&cx, &[]).unwrap().iter().all(|a| a.runner.to_string() == "codex/gpt-6.2-sol:high"));
        assert_eq!(set.resolve_stage(&cx, "dedupe").unwrap().1.executor, "codex");
        let over = set.roster(p, &["bugs".into(), "tests".into()]).unwrap();
        assert_eq!((over.len(), over[0].name.as_str()), (1, "lenses"));
        assert!(set.roster(p, &["nope".into()]).is_err());
        // --only moves whole runners onto a kept executor, agents and stages alike, and keeps every lens
        let only = |name: &str, ex: &[&str]| {
            set.profile(name).unwrap().only(&ex.iter().map(|e| e.to_string()).collect::<Vec<_>>()).map(|(p, _)| p)
        };
        let fc = only("final", &["claude"]).unwrap();
        let fc_roster = set.roster(&fc, &[]).unwrap();
        assert_eq!(fc_roster[1].runner.to_string(), "claude/opus:high");
        assert_eq!(fc_roster[1].lenses, vec!["adversarial"]);
        let fx = only("final", &["codex"]).unwrap();
        assert!(set.roster(&fx, &[]).unwrap().iter().all(|a| a.runner.to_string() == "codex/gpt-6.2-sol:high"));
        assert_eq!(set.resolve_stage(&fx, "verify").unwrap().1.executor, "codex");
        let lens_agent = set.roster(&fx, &["bugs".into()]).unwrap().remove(0);
        assert_eq!((lens_agent.runner.executor.as_str(), lens_agent.moved_from.as_str()), ("codex", "claude/opus:high"));
        let (_, stage_notes) = set.profile("final").unwrap().only(&["codex".into()]).unwrap();
        assert_eq!(stage_notes.len(), 2, "{stage_notes:?}");
        assert!(only("comprehensive", &["agy"]).is_err(), "nothing in it runs on agy");
        assert!(only("comprehensive", &["nope"]).is_err());
        assert_eq!(set.roster(&only("final", &["claude", "codex"]).unwrap(), &[]).unwrap()[1].runner.executor, "codex");
        // a stage written half-filled resolves against the authored profile runner, kept or moved
        let peer =
            "model: claude/opus:high\nagents:\n  - {name: peer, lenses: [bugs], model: codex/gpt-6.2-sol:low}\nstages: {verify: codex}";
        let pp = parse_profile("p", peer, String::new()).unwrap().unwrap().only(&["codex".into()]).unwrap().0;
        assert_eq!(set.resolve_stage(&pp, "verify").unwrap().1.to_string(), "codex:high", "a kept stage is left as authored");
        assert_eq!(set.resolve_stage(&pp, "dedupe").unwrap().1.to_string(), "codex/gpt-6.2-sol:low");
        let solo = "model: claude/opus:high\nagents:\n  - {name: a, lenses: [bugs]}\nstages: {verify: codex}";
        let sp = parse_profile("s", solo, String::new()).unwrap().unwrap().only(&["codex".into()]).unwrap().0;
        assert_eq!(set.roster(&sp, &[]).unwrap()[0].runner.to_string(), "codex:high", "a move target is the stage as it resolves");
        assert_eq!(set.origin("lenses/bugs.md").unwrap().layer, "embedded");
        // a roster-only profile composes the body of the one it extends, with its own roster
        let grill = set.profile("grill-me").unwrap();
        assert_eq!(grill.body, p.body);
        assert!(set.roster(grill, &[]).unwrap().iter().all(|a| a.lenses.contains(&"adversarial".to_string())));
        // every shipped lens is carried by some shipped profile, or nothing would ever run it
        for (lens, _) in set.lenses() {
            assert!(set.profiles().any(|p| set.roster(p, &[]).unwrap().iter().any(|a| a.lenses.contains(lens))), "{lens} is in no roster");
        }
    }

    #[test]
    fn compose_substitutes_once_and_guards_history() {
        let set = Set::load(None, None).unwrap();
        let p = set.profile("focused").unwrap();
        let spec = &set.roster(p, &[]).unwrap()[0];
        let mut c = Compose::default();
        assert!(set.compose_agent(p, spec, &c).unwrap_err().contains("unresolved variable"));
        for v in ["SCOPE", "GOAL", "PROFILE", "CONTEXT", "WORKDIR"] {
            c.vars.insert(v.into(), format!("/p/{v}"));
        }
        let text = set.compose_agent(p, spec, &c).unwrap();
        assert!(text.contains("/p/SCOPE") && text.contains("## Lens: bugs") && !text.contains("Re-evaluate"));
        c.history = "Prior rounds for this task: /t/".into();
        assert!(set.compose_agent(p, spec, &c).unwrap().ends_with("is not evidence that it is absent."));
        // model-authored text quoting template syntax is not this prompt's own variable
        let c2 = c.with(&[("FINDINGS", "uses {{message}} unescaped".into())]);
        assert!(c2.render("x {{FINDINGS}} y").unwrap().starts_with("x uses {{message}} unescaped y"));
    }

    #[test]
    fn project_layer_overrides_per_file() {
        let tmp = std::env::temp_dir().join(format!("revrs-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("lenses")).unwrap();
        std::fs::write(tmp.join("lenses/bugs.md"), "---\ndescription: mine\n---\n## Lens: bugs\nlocal").unwrap();
        let set = Set::load(Some(&tmp), None).unwrap();
        assert_eq!(set.origin("lenses/bugs.md").unwrap().layer, "project");
        assert_eq!(set.origin("lenses/tests.md").unwrap().layer, "embedded");
        std::fs::write(tmp.join("lenses/bad.md"), "{{NOPE}}").unwrap();
        assert!(Set::load(Some(&tmp), None).err().unwrap().contains("unknown variable"));
        std::fs::remove_file(tmp.join("lenses/bad.md")).unwrap();
        std::fs::create_dir_all(tmp.join("profiles")).unwrap();
        let mine = tmp.join("profiles/mine.md");
        std::fs::write(&mine, "---\nextends: final\nagents:\n  - {name: a, lenses: [bugs]}\n---\n").unwrap();
        let set = Set::load(Some(&tmp), None).unwrap();
        assert_eq!(set.profile("mine").unwrap().body, set.profile("final").unwrap().body);
        for (front, want) in
            [("extends: nope", "unknown profile"), ("extends: focused", "itself extends"), ("extends: final\n---\nbody", "keep one")]
        {
            let tail = if front.contains("---") { "" } else { "\n---\n" };
            std::fs::write(&mine, format!("---\nagents:\n  - {{name: a, lenses: [bugs]}}\n{front}{tail}")).unwrap();
            assert!(Set::load(Some(&tmp), None).err().unwrap().contains(want), "{front}");
        }
        std::fs::remove_file(&mine).unwrap();
        // a built-in profile or lens is removed by a file that wins its path and says so
        std::fs::write(tmp.join("profiles/expert.md"), "---\ndisabled: true\n---\n").unwrap();
        std::fs::write(tmp.join("lenses/docs.md"), "---\ndisabled: true\n---\n").unwrap();
        assert!(Set::load(Some(&tmp), None).err().unwrap().contains("unknown lens \"docs\""), "a roster still naming it says so");
        std::fs::write(tmp.join("lenses/docs.md"), "## Lens: docs\nmine").unwrap();
        let set = Set::load(Some(&tmp), None).unwrap();
        assert!(set.profile("expert").is_err() && set.profiles().count() == 5);
        std::fs::write(tmp.join("lenses/bad.md"), "---\nmodel: claude\n---\nx").unwrap();
        assert!(Set::load(Some(&tmp), None).is_err(), "a key from another file kind is rejected");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
