//! Runs and supervises the model CLIs revrs fans out to.
//!
//! Every process is started in its own session, watched by an idle and a hard timer, teed verbatim to
//! the archive and torn down as a process group. Nothing here knows about lenses, stages or terminals.

pub mod agy;
pub mod claude;
pub mod codex;
pub mod opencode;
pub mod proc;

use crate::util::Cancel;
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

/// What an event reports. `Activity` and `Progress` both mean the process produced model output —
/// prose in one case, a tool call in the other — and are kept apart from everything else because the
/// stagger waits on first output and must not be released by a banner or a fork. There is deliberately
/// no "started" kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvKind {
    Info,
    Activity,
    Progress,
    RateLimit,
    Finished,
}

/// Receives activity as it happens. Called from the stdout reader, the stderr reader and, for codex,
/// the rollout tailer, hence `Sync`.
pub type Sink<'a> = &'a (dyn Fn(EvKind, String) + Sync);

/// Construction-time configuration shared by every run of one executor. Model and effort are absent on
/// purpose: they travel on the request, since one instance serves roster entries that differ.
#[derive(Debug, Clone)]
pub struct Opts {
    pub idle_timeout: Duration,
    pub hard_timeout: Duration,
    pub codex_sandbox: String,
    pub workdir: PathBuf,
    pub preserve_api_key: bool,
    /// Ask schema-bound models to narrate as they work. Worth its output tokens only while a person is
    /// watching; liveness for the watchdog does not depend on it.
    pub narrate: bool,
}

/// Everything that varies between runs of one executor.
pub struct Request<'a> {
    pub prompt: &'a str,
    pub model: &'a str,
    pub effort: &'a str,
    /// The stage's minified JSON schema, or `None` for a free-form run.
    pub schema: Option<&'a str>,
    /// Receives the process's verbatim stdout before anything parses it: a stream that fails to parse
    /// is exactly the one worth having on disk.
    pub raw: Option<Box<dyn Write + Send>>,
    /// Receives the process's verbatim stderr, for a CLI that does its talking there: codex writes its
    /// diagnostics, a usage limit among them, to stderr and nothing to stdout when it fails.
    pub raw_err: Option<Box<dyn Write + Send>>,
    pub cancel: &'a Cancel,
}

/// One completed run. A non-zero exit or an idle timeout is reported here rather than as an error:
/// whether that degrades the source is the pipeline's call.
#[derive(Debug, Default, Clone)]
pub struct RunResult {
    /// An interrupted process can still have billable steps.
    pub failure: Option<String>,
    pub cost: crate::finding::Cost,
    pub structured: Option<String>,
    pub raw: String,
    pub exit_code: i32,
    pub idle_timed_out: bool,
    pub rate_limited: bool,
    pub rate_limit: String,
    pub rate_limit_reset_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The CLI's sandbox refused to start every command, so whatever was answered was answered without
    /// reading the code. Only codex sets it.
    pub sandbox_refused: bool,
    pub actual_model: String,
    pub tokens: u64,
    pub usage: crate::finding::Usage,
}

impl RunResult {
    /// The sandbox refused every command and nothing else explains the run: a limit or a stall says more about
    /// what to do next than the sandbox does.
    pub fn blind(&self) -> bool {
        self.sandbox_refused && !self.rate_limited && !self.idle_timed_out
    }

    /// Records a usage limit that the CLI reported as `msg`, with its reset time when `msg` names one.
    fn limited(&mut self, msg: String, sink: Sink<'_>) {
        self.rate_limited = true;
        self.rate_limit_reset_at = crate::check::parse_reset_at(&msg);
        self.rate_limit = msg.clone();
        sink(EvKind::RateLimit, msg);
    }

    /// Check for a late process error after charging any usage already received.
    pub fn checked(self) -> Result<Self, String> {
        match self.failure {
            Some(e) => Err(e),
            None => Ok(self),
        }
    }
}

/// Lowercases text for pattern matching and folds typographic apostrophes to ASCII: codex prints
/// "You’ve hit your usage limit" with U+2019, which a pattern written with `'` never matches.
fn plain(s: &str) -> String {
    s.to_lowercase().replace(['’', '\u{2018}'], "'")
}

pub trait Runner: Send + Sync {
    fn run(&self, req: Request<'_>, sink: Sink<'_>) -> Result<RunResult, String>;
}

/// Asks a schema-bound model to say what it is doing. `--json-schema` otherwise makes it silent: every
/// conclusion goes through a StructuredOutput tool call and text blocks come back all but empty.
pub fn narration_contract(schema: Option<&str>) -> &'static str {
    if schema.is_none() {
        return "";
    }
    "\n\nAs you work, narrate what you are doing. This is a running commentary read live by a human \
     watching the run, and it is separate from your answer, which goes only in the structured output.\n\n\
     - Before each group of related tool calls, write one short line saying what you are about to check and why.\n\
     - When something turns out to matter, say so in one line as you find it.\n\
     - Keep going for the whole review; a reader who stops seeing lines cannot tell you apart from a hung process.\n\
     - One line at a time, under a dozen words, and never a summary of what you already said.\n"
}

/// The substitute for `--json-schema` that codex and opencode get appended to every prompt.
pub fn output_contract(schema: Option<&str>) -> String {
    match schema {
        None => String::new(),
        Some(s) => format!(
            "\n\nAnswer with one JSON object matching the schema below and nothing before or after it: the answer is parsed by a program.\n\nSchema:\n{s}\n"
        ),
    }
}

/// What the named executor appends to a composed prompt before dispatching it. The archive stores the
/// prompt with this applied: a prompt archived as composed describes a run that did not happen.
pub fn appended(executor: &str, schema: Option<&str>, narrate: bool) -> String {
    match executor {
        "codex" | "opencode" => output_contract(schema),
        _ if narrate => narration_contract(schema).to_string(),
        _ => String::new(),
    }
}

/// The first top-level key the stage's schema requires, which is what tells its answer apart from an
/// object quoted in prose, for the executors whose answer is found in text. No schema means any object.
pub fn answer_key(schema: Option<&str>) -> String {
    schema
        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .and_then(|v| v.pointer("/required/0").and_then(serde_json::Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

/// Builds the four executors once. Each holds immutable configuration only, and the roster runs them
/// concurrently. agy and opencode get the quiet idle timeout: a thinking step there writes nothing
/// until it is done.
pub struct Fleet {
    claude: claude::Claude,
    codex: codex::Codex,
    agy: agy::Agy,
    opencode: opencode::Opencode,
}

impl Fleet {
    pub fn new(opts: Opts, quiet_idle: Duration) -> Self {
        let quiet = Opts { idle_timeout: quiet_idle, ..opts.clone() };
        Self {
            claude: claude::Claude { opts: opts.clone() },
            codex: codex::Codex { opts },
            agy: agy::Agy { opts: quiet.clone() },
            opencode: opencode::Opencode { opts: quiet },
        }
    }

    pub fn get(&self, executor: &str) -> &dyn Runner {
        match executor {
            "codex" => &self.codex,
            "agy" => &self.agy,
            "opencode" => &self.opencode,
            _ => &self.claude,
        }
    }
}
