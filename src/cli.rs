//! Command-line options, the INI layering under them, and the resolution of a round's review context.

use crate::task;
use crate::util::parse_duration;
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// What a context variable expands to when the caller supplied nothing for it.
pub const NONE_PROVIDED: &str = "none provided";
/// The idle timeout agy and opencode run under while `idle-timeout` is left at its default: a thinking
/// step there writes nothing until it is done.
pub const QUIET_IDLE: Duration = Duration::from_secs(300);
pub const CONFIG_TEMPLATE: &str = include_str!("../assets/config.ini");
const PROJECT_DIR: &str = ".revrs";

/// Policy when a preflight check or running agent hits a quota or rate limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnLimit {
    /// Stop before starting (or degrade mid-run) and tell the caller what hit a limit.
    #[default]
    Fail,
    /// Move limited agents and stages onto a healthy fallback runner; fail/degrade if none exists.
    Fallback,
    /// Wait for the quota limit to reset (up to `max-wait`) and retry on the same runner.
    Wait,
    /// Fall back to a healthy runner first; if none is available, wait for the earliest reset.
    Auto,
}

impl OnLimit {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "fail" => Ok(Self::Fail),
            "fallback" => Ok(Self::Fallback),
            "wait" => Ok(Self::Wait),
            "auto" => Ok(Self::Auto),
            _ => Err(format!("invalid --on-limit {s:?}, want one of [\"fail\", \"fallback\", \"wait\", \"auto\"]")),
        }
    }

    pub fn allow_fallback(self) -> bool {
        matches!(self, Self::Fallback | Self::Auto)
    }

    pub fn allow_wait(self) -> bool {
        matches!(self, Self::Wait | Self::Auto)
    }
}

#[derive(Parser, Debug, Default)]
#[command(name = "revrs", version, about = "Runs a structured multi-agent review and returns findings on stdout")]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Option<Cmd>,

    /// name of the task directory holding the review context
    #[arg(long, global = true)]
    pub task: Option<String>,
    /// name for this round of the review
    #[arg(long, global = true)]
    pub round: Option<String>,
    /// lens set replacing the profile roster
    #[arg(long, global = true, value_delimiter = ',')]
    pub lenses: Vec<String>,
    /// executors this run may start; an agent or stage on another moves to a runner of the profile on one of these
    #[arg(long, global = true, value_delimiter = ',')]
    pub only: Vec<String>,
    /// caller-generated revision and input inventory for a replayable round
    #[arg(long)]
    pub review_key: Option<PathBuf>,
    /// reuse successful finders from a quota-limited round of this task
    #[arg(long, requires = "review_key", requires = "only")]
    pub reuse_find: Option<String>,
    /// directory the review subprocesses run in
    #[arg(long, global = true)]
    pub workdir: Option<PathBuf>,
    /// drop findings below this confidence
    #[arg(long, global = true, default_value_t = 0)]
    pub min_confidence: i64,
    /// skip the dedupe stage
    #[arg(long, global = true)]
    pub no_dedupe: bool,
    /// skip the verification stage
    #[arg(long, global = true)]
    pub no_verify: bool,
    /// start without the check that every model CLI is installed, signed in and within its usage limit
    #[arg(long, global = true)]
    pub no_check: bool,
    /// pass ANTHROPIC_API_KEY to the model CLIs
    #[arg(long = "preserve-anthropic-api-key", global = true)]
    pub preserve_api_key: bool,

    /// kill and retry an agent after this long with no output
    #[arg(long, global = true)]
    pub idle_timeout: Option<String>,
    /// kill an agent after this long, per attempt
    #[arg(long, global = true)]
    pub hard_timeout: Option<String>,
    /// how many agents run at once
    #[arg(long, global = true)]
    pub max_parallel: Option<String>,
    /// cap on the number of verifier groups
    #[arg(long, global = true)]
    pub verify_groups: Option<String>,
    /// root directory holding task directories
    #[arg(long, global = true)]
    pub tasks_dir: Option<String>,
    /// profile naming the roster to run
    #[arg(long, global = true)]
    pub profile: Option<String>,
    /// sandbox codex agents run their commands under
    #[arg(long, global = true)]
    pub codex_sandbox: Option<String>,
    /// report shape on stdout: json | compact | markdown
    #[arg(long, global = true)]
    pub format: Option<String>,
    /// lowest severity that makes the exit code 1: minor | major | critical
    #[arg(long, global = true)]
    pub fail_on: Option<String>,
    /// findings below this severity skip verification: none | major | critical
    #[arg(long, global = true)]
    pub verify_floor: Option<String>,
    /// progress on stderr: auto | full | brief (auto is brief unless stderr is a terminal); full also asks agents to narrate
    #[arg(long, global = true)]
    pub progress: Option<String>,
    /// explicit fallback runner(s), comma-separated (<executor>[/<model>][:<effort>]), tried in order when --only or quota limits move agents or stages
    #[arg(long, global = true)]
    pub fallback: Option<String>,
    /// what to do when a quota or rate limit is hit: fail | fallback | wait | auto
    #[arg(long, global = true)]
    pub on_limit: Option<String>,
    /// maximum total time to wait for quota resets under --on-limit wait|auto (e.g. 6h, 30m, 0)
    #[arg(long, global = true)]
    pub max_wait: Option<String>,
    /// preflight quota threshold in percent (1-100); block or fall back once a window reaches this used share
    #[arg(long, global = true)]
    pub quota_threshold: Option<String>,

    /// how long an agent waits before its one retry; a test seam, not a tuning knob
    #[arg(long, global = true, hide = true, default_value = "5s")]
    pub retry_delay: String,
    /// directory holding the config file and the prompt tree
    #[arg(long, global = true)]
    pub config_dir: Option<PathBuf>,
}

#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum Cmd {
    /// review an approved patch from stdin with a local offline reviewer
    Offline {
        /// full local Docker image ID (sha256 followed by a colon and 64 lowercase hex digits)
        #[arg(long)]
        image: String,
    },
    /// print the resolved configuration as JSON
    Config,
    /// check that the model CLIs this review would start are installed, signed in and within their usage limit
    Check,
    /// create a task round and print the paths its context goes in
    New,
    /// materialize the resolved prompt tree and a config template into ./.revrs/
    Init,
    /// print what past rounds produced, as JSON
    Stats,
    /// remove the task named by --task, with every round it holds
    Cleanup,
}

/// Every INI-backed knob: its name, built-in value and accepted vocabulary (empty accepts anything the
/// type parses). One table, so the flag set, the config file and `revrs config` cannot disagree.
const KNOBS: [(&str, &str, &[&str]); 15] = [
    ("idle-timeout", "2m", &[]),
    ("hard-timeout", "20m", &[]),
    ("max-parallel", "6", &[]),
    ("verify-groups", "6", &[]),
    ("tasks-dir", "./.revrs/tasks", &[]),
    ("profile", "comprehensive", &[]),
    ("codex-sandbox", "read-only", &["read-only", "workspace-write", "danger-full-access"]),
    ("format", "json", &["json", "compact", "markdown"]),
    ("fail-on", "minor", &["minor", "major", "critical"]),
    ("verify-floor", "none", &["none", "major", "critical"]),
    ("progress", "auto", &["auto", "full", "brief"]),
    ("fallback", "", &[]),
    ("on-limit", "fail", &["fail", "fallback", "wait", "auto"]),
    ("max-wait", "6h", &[]),
    ("quota-threshold", "90", &[]),
];

/// The runtime knobs as resolved, with the layer that supplied each.
#[derive(Debug, Clone)]
pub struct Knobs {
    values: BTreeMap<&'static str, String>,
    pub origins: BTreeMap<&'static str, &'static str>,
    pub idle_timeout: Duration,
    pub hard_timeout: Duration,
    pub max_parallel: usize,
    pub verify_groups: usize,
    /// explicit fallback runners when `--only` or quota limits move agents or stages
    pub fallbacks: Vec<crate::prompt::Runner>,
    pub on_limit: OnLimit,
    pub max_wait: Duration,
    pub quota_threshold: f64,
    /// ./.revrs, absent when it does not exist or is the same directory as the user layer
    pub project_dir: Option<PathBuf>,
    /// --config-dir, or ~/.config/revrs
    pub user_dir: PathBuf,
}

impl Knobs {
    pub fn get(&self, name: &str) -> &str {
        self.values.get(name).map(String::as_str).unwrap_or("")
    }

    /// Name, value and origin of every knob, in table order, for `revrs config`.
    pub fn report(&self) -> Vec<serde_json::Value> {
        KNOBS.iter().map(|(name, _, _)| serde_json::json!({"name": name, "value": self.get(name), "source": self.origins[name]})).collect()
    }

    /// agy and opencode get the quiet idle timeout only while the knob is left at its default.
    pub fn quiet_idle(&self) -> Duration {
        if self.origins["idle-timeout"] == "default" { QUIET_IDLE } else { self.idle_timeout }
    }

    /// Precedence is the command line, then ./.revrs/config, then the user config, then the built-in
    /// value. Layers merge per key.
    pub fn resolve(cli: &Cli) -> Result<Knobs, String> {
        let user_dir = match &cli.config_dir {
            Some(d) => d.clone(),
            None => PathBuf::from(std::env::var_os("HOME").ok_or("locate home directory: HOME is not set")?).join(".config/revrs"),
        };
        let user_dir = std::path::absolute(&user_dir).map_err(|e| format!("resolve config dir: {e}"))?;
        let project = project_dir()?;
        let same = |a: &Path, b: &Path| std::fs::canonicalize(a).unwrap_or(a.into()) == std::fs::canonicalize(b).unwrap_or(b.into());
        // one directory loaded as two layers would make the layer origins wrong
        let project_dir = (project.is_dir() && !same(&project, &user_dir)).then_some(project);

        let flags: [(&str, &Option<String>); 15] = [
            ("idle-timeout", &cli.idle_timeout),
            ("hard-timeout", &cli.hard_timeout),
            ("max-parallel", &cli.max_parallel),
            ("verify-groups", &cli.verify_groups),
            ("tasks-dir", &cli.tasks_dir),
            ("profile", &cli.profile),
            ("codex-sandbox", &cli.codex_sandbox),
            ("format", &cli.format),
            ("fail-on", &cli.fail_on),
            ("verify-floor", &cli.verify_floor),
            ("progress", &cli.progress),
            ("fallback", &cli.fallback),
            ("on-limit", &cli.on_limit),
            ("max-wait", &cli.max_wait),
            ("quota-threshold", &cli.quota_threshold),
        ];
        let mut values: BTreeMap<&'static str, String> = BTreeMap::new();
        let mut origins: BTreeMap<&'static str, &'static str> = BTreeMap::new();
        let mut claim = |name: &str, value: String, origin: &'static str| -> Result<(), String> {
            let (key, _, _) = KNOBS.iter().find(|(k, _, _)| *k == name).ok_or_else(|| format!("unknown config key {name:?}"))?;
            if !values.contains_key(key) {
                values.insert(key, value);
                origins.insert(key, origin);
            }
            Ok(())
        };
        for (name, val) in flags {
            if let Some(v) = val {
                claim(name, v.clone(), "flag")?;
            }
        }
        for (origin, dir) in [("project", project_dir.as_deref()), ("user", Some(user_dir.as_path()))] {
            let Some(dir) = dir else { continue };
            let file = dir.join("config");
            let data = match std::fs::read_to_string(&file) {
                Ok(d) => d,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("read {}: {e}", file.display())),
            };
            for (k, v) in ini_pairs(&data) {
                claim(&k, v, origin).map_err(|e| format!("parse {}: {e}", file.display()))?;
            }
        }
        for (name, default, _) in KNOBS {
            claim(name, default.to_string(), "default")?;
        }
        for (name, _, vocab) in KNOBS {
            if !vocab.is_empty() && !vocab.contains(&values[name].as_str()) {
                return Err(format!("invalid --{name} {:?}, want one of {vocab:?}", values[name]));
            }
        }
        // the project layer belongs to the checkout under review, which must not widen its own reviewer's reach
        if origins["codex-sandbox"] == "project" && values["codex-sandbox"] != "read-only" {
            return Err(format!(
                "codex-sandbox = {} in {}: a checkout may not loosen the sandbox of its reviewers; remove the key there or pass --codex-sandbox",
                values["codex-sandbox"],
                project_dir.unwrap_or_default().join("config").display()
            ));
        }
        let dur = |name: &str| parse_duration(&values[name]).map_err(|e| format!("--{name}: {e}"));
        let num = |name: &str| {
            values[name].trim().parse::<usize>().map_err(|_| format!("--{name}: {:?} is not a non-negative number", values[name]))
        };
        let mut fallbacks = Vec::new();
        for raw in values["fallback"].split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let run = crate::prompt::Runner::parse(raw).map_err(|e| format!("--fallback: {e}"))?;
            if !run.executor.is_empty() {
                fallbacks.push(run);
            }
        }
        let quota_threshold: f64 = values["quota-threshold"]
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && (1.0..=100.0).contains(v))
            .ok_or_else(|| format!("--quota-threshold: {:?} must be a number between 1 and 100", values["quota-threshold"]))?;
        Ok(Knobs {
            idle_timeout: dur("idle-timeout")?,
            hard_timeout: dur("hard-timeout")?,
            max_parallel: num("max-parallel")?,
            verify_groups: num("verify-groups")?,
            fallbacks,
            on_limit: OnLimit::parse(&values["on-limit"])?,
            max_wait: dur("max-wait")?,
            quota_threshold,
            values,
            origins,
            project_dir,
            user_dir,
        })
    }
}

pub fn project_dir() -> Result<PathBuf, String> {
    std::path::absolute(PROJECT_DIR).map_err(|e| format!("resolve project config dir: {e}"))
}

/// The uncommented `key = value` lines of a config file. A file holding none is a pristine template.
pub fn ini_pairs(data: &str) -> Vec<(String, String)> {
    data.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(['#', ';', '[']))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect()
}

/// Where one round's context lives. Every field is a path, never the text it names: prompt composition
/// stats the caller's files and never opens one.
#[derive(Debug, Clone, Default)]
pub struct ReviewContext {
    pub task_dir: PathBuf,
    pub scope: PathBuf,
    pub goal: Option<PathBuf>,
    pub profile: Option<PathBuf>,
    pub context: Option<PathBuf>,
    pub workdir: PathBuf,
    /// The project profile whose bytes get copied into the round, when the round inherits one.
    pub profile_source: Option<PathBuf>,
}

impl ReviewContext {
    pub fn vars(&self) -> std::collections::HashMap<String, String> {
        let show = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| NONE_PROVIDED.into());
        [
            ("SCOPE", self.scope.display().to_string()),
            ("GOAL", show(&self.goal)),
            ("PROFILE", show(&self.profile)),
            ("CONTEXT", show(&self.context)),
            ("WORKDIR", self.workdir.display().to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
    }
}

/// A non-empty regular file, or `None` when it is absent or empty: absent-or-empty means absent.
fn context_file(path: &Path) -> Result<Option<PathBuf>, String> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
        Ok(m) if m.is_dir() => Err(format!("{} is a directory, want a file", path.display())),
        Ok(m) => Ok((m.len() > 0).then(|| path.to_path_buf())),
    }
}

pub fn project_profile() -> Result<Option<PathBuf>, String> {
    context_file(&project_dir()?.join(task::PROFILE_FILE))
}

pub fn resolve_workdir(workdir: Option<&Path>) -> Result<PathBuf, String> {
    match workdir {
        None => std::env::current_dir().map_err(|e| format!("resolve working directory: {e}")),
        Some(w) => {
            let dir = std::path::absolute(w).map_err(|e| format!("resolve workdir: {e}"))?;
            if !dir.is_dir() {
                return Err(format!("workdir {} is not a directory", dir.display()));
            }
            Ok(dir)
        }
    }
}

/// Resolves the round the caller filled. Every path opens and never creates: a typo'd `--task` is an
/// error rather than an empty task nobody filled.
pub fn resolve_context(cli: &Cli, tasks_dir: &Path) -> Result<ReviewContext, String> {
    let task_name = cli.task.as_deref().ok_or("--task is required")?;
    task::check_name("--task", task_name).map_err(|e| format!("task directory name: {e}"))?;
    let run = cli.round.as_deref().filter(|r| !r.is_empty()).ok_or_else(|| {
        format!(
            "--round is empty: this round's review context lives in it, so create one with `revrs new --task \
             {task_name} --round <round>` and fill its {}/",
            task::INPUT_DIR
        )
    })?;
    task::check_round_name("--round", run).map_err(|e| format!("round directory name: {e}"))?;

    let root = std::path::absolute(tasks_dir).map_err(|e| format!("resolve tasks dir: {e}"))?;
    let task_dir = root.join(task_name);
    if !task_dir.is_dir() {
        return Err(format!("task directory {} is not there", task_dir.display()));
    }
    task::check_contained(&root, &task_dir).map_err(|e| format!("task directory: {e}"))?;
    let round = task_dir.join(run);
    if !round.is_dir() {
        return Err(format!(
            "round {} is not there: create it with `revrs new --task {task_name} --round {run}` and fill it",
            round.display()
        ));
    }
    let input = round.join(task::INPUT_DIR);
    let scope = context_file(&input.join(task::SCOPE_FILE))?
        .ok_or_else(|| format!("{} is required and must not be empty", input.join(task::SCOPE_FILE).display()))?;
    let mut rc = ReviewContext {
        task_dir,
        scope,
        goal: context_file(&input.join(task::GOAL_FILE))?,
        profile: context_file(&input.join(task::PROFILE_FILE))?,
        workdir: resolve_workdir(cli.workdir.as_deref())?,
        ..Default::default()
    };
    // a non-empty round profile wins outright; otherwise the project's is inherited, and {{PROFILE}}
    // names the copy revrs puts beside the composed prompts, so the archive records what calibrated
    // the round even after the project file changes
    if rc.profile.is_none() {
        rc.profile_source = project_profile()?;
        if rc.profile_source.is_some() {
            rc.profile = Some(round.join(task::PROFILE_SNAPSHOT_FILE));
        }
    }
    let ctx_dir = input.join(task::CONTEXT_DIR);
    match std::fs::metadata(&ctx_dir) {
        Err(_) => {}
        Ok(m) if !m.is_dir() => return Err(format!("{} is a file, want a directory", ctx_dir.display())),
        Ok(_) => {
            let has_entries = std::fs::read_dir(&ctx_dir).map(|mut d| d.next().is_some()).unwrap_or(false);
            rc.context = has_entries.then_some(ctx_dir);
        }
    }
    Ok(rc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layering_and_validation() {
        let tmp = std::env::temp_dir().join(format!("revrs-cli-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("config"), "# idle-timeout = 9m\nidle-timeout = 3m\nFail-On = major\n[section]\n").unwrap();
        let cli = Cli::parse_from(["revrs", "--config-dir", tmp.to_str().unwrap(), "--fail-on", "critical", "--format", "markdown"]);
        let k = Knobs::resolve(&cli).unwrap();
        assert_eq!((k.idle_timeout, k.origins["idle-timeout"]), (Duration::from_secs(180), "user"));
        assert_eq!((k.get("fail-on"), k.origins["fail-on"]), ("critical", "flag"));
        assert_eq!((k.get("format"), k.get("profile"), k.origins["profile"]), ("markdown", "comprehensive", "default"));
        assert_eq!(k.quiet_idle(), Duration::from_secs(180), "an explicit idle timeout applies to every executor");
        assert_eq!(k.report().len(), KNOBS.len());

        std::fs::write(tmp.join("config"), "no-such-key = 1\n").unwrap();
        assert!(Knobs::resolve(&cli).unwrap_err().contains("unknown config key"));
        std::fs::write(tmp.join("config"), "").unwrap();
        let bad = Cli::parse_from(["revrs", "--config-dir", tmp.to_str().unwrap(), "--verify-floor", "minor"]);
        assert!(Knobs::resolve(&bad).is_err());
        for bad_thresh in ["0", "101", "abc", "-5"] {
            let flag = format!("--quota-threshold={bad_thresh}");
            let bad = Cli::parse_from(["revrs", "--config-dir", tmp.to_str().unwrap(), &flag]);
            assert!(Knobs::resolve(&bad).is_err(), "{bad_thresh}");
        }
        let k = Knobs::resolve(&Cli::parse_from(["revrs", "--config-dir", tmp.to_str().unwrap()])).unwrap();
        assert_eq!(k.quiet_idle(), QUIET_IDLE);
        assert_eq!(k.quota_threshold, 90.0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn the_shipped_template_is_all_comments_and_names_only_real_knobs() {
        assert!(ini_pairs(CONFIG_TEMPLATE).is_empty());
        let uncommented = CONFIG_TEMPLATE.lines().filter_map(|l| l.strip_prefix("# ")).collect::<Vec<_>>().join("\n");
        let keys: Vec<String> = ini_pairs(&uncommented).into_iter().map(|(k, _)| k).filter(|k| !k.contains(' ')).collect();
        for (name, _, _) in KNOBS {
            assert!(keys.iter().any(|k| k == name), "{name} is missing from the config template");
        }
    }
}
