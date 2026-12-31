//! Drives the built binary through whole reviews against stand-in model CLIs (tests/fake). No test
//! spawns a real model.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Bench {
    root: PathBuf,
}

impl Bench {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("revrs-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo/src")).unwrap();
        std::fs::create_dir_all(root.join("cfg")).unwrap();
        std::fs::write(
            root.join("repo/src/lock.rs"),
            "use std::fs::{self, File};\nfn refresh() -> std::io::Result<()> {\n    File::create_new(LOCK)?;\n    if let Err(err) = load() {\n        return Err(err);\n    }\n    fs::remove_file(LOCK)\n}\n",
        )
        .unwrap();
        Bench { root }
    }

    fn cmd(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.command(args, env).output().unwrap()
    }

    fn command(&self, args: &[&str], env: &[(&str, &str)]) -> Command {
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_revrs"));
        cmd.current_dir(self.root.join("repo"))
            .args(["--config-dir", self.root.join("cfg").to_str().unwrap(), "--retry-delay", "0s"])
            .args(args)
            .env("REVRS_CLAUDE_BIN", fake.join("claude"))
            .env("REVRS_CODEX_BIN", fake.join("codex"))
            .env("REVRS_AGY_BIN", fake.join("agy"))
            .env("FAKE_LOG", self.root.join("calls.jsonl"))
            .envs(env.iter().copied());
        cmd
    }

    /// The environment of a user who overrides no binary: only the fakes `names` are on PATH.
    fn on_path<'a>(&self, names: &[&str], extra: &[(&'a str, &str)]) -> Vec<(&'a str, String)> {
        let dir = self.root.join(format!("bin-{}", names.join("-")));
        let _ = std::fs::create_dir(&dir);
        for n in names {
            let _ = std::os::unix::fs::symlink(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake").join(n), dir.join(n));
        }
        // an empty override is none, and an empty key is none: a real one must not change what is asked
        let mut env: Vec<_> = ["REVRS_CLAUDE_BIN", "REVRS_CODEX_BIN", "REVRS_AGY_BIN", "CODEX_API_KEY"].map(|k| (k, String::new())).into();
        env.push(("PATH", format!("{}:/usr/bin:/bin", dir.display())));
        env.extend(extra.iter().map(|(k, v)| (*k, v.to_string())));
        env
    }

    fn profile(&self, text: &str) {
        std::fs::create_dir_all(self.root.join("cfg/profiles")).unwrap();
        std::fs::write(self.root.join("cfg/profiles/focused.md"), text).unwrap();
    }

    fn review_key(&self, input: &Path, rev: &str) -> PathBuf {
        let key = self.root.join("key.json");
        let out = Command::new("python3")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tools/review_key.py"))
            .arg(rev.repeat(40))
            .arg(input)
            .output()
            .unwrap();
        assert!(out.status.success());
        std::fs::write(&key, out.stdout).unwrap();
        key
    }

    fn round(&self, run: &str) {
        let out = self.cmd(&["new", "--task", "pr-1", "--round", run], &[]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let paths: Value = serde_json::from_slice(&out.stdout).unwrap();
        std::fs::write(paths["scope"].as_str().unwrap(), "Review the working tree.\n").unwrap();
    }

    fn review(&self, run: &str, args: &[&str], env: &[(&str, &str)]) -> (i32, Value, String) {
        self.round(run);
        let mut all = vec!["--task", "pr-1", "--round", run, "--profile", "focused"];
        all.extend(args);
        let out = self.cmd(&all, env);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        let report = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap(), report, err)
    }

    fn artifact(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join("repo/.revrs/tasks/pr-1").join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("calls.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

/// What the report says about the agent `name`.
fn agent<'a>(rep: &'a Value, name: &str) -> &'a Value {
    rep["sources"]["agents"].as_array().unwrap().iter().find(|a| a["name"] == name).unwrap()
}

impl Drop for Bench {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn stats_skips_an_unreadable_manifest_without_losing_other_rounds() {
    use std::os::unix::fs::PermissionsExt;
    let b = Bench::new("unreadable-manifest");
    for name in ["good", "private"] {
        b.round(name);
        std::fs::write(b.root.join("repo/.revrs/tasks/pr-1").join(name).join("manifest.json"), "{}").unwrap();
    }
    let marker = b.root.join("repo/.revrs/tasks/pr-1/private/manifest.json");
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&marker).is_ok() {
        return; // A privileged test process can read mode 000.
    }
    let out = b.cmd(&["stats"], &[]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(stats["tasks"][0]["rounds"][0]["round"], "good");
    assert!(stats["skipped"][0].as_str().unwrap().starts_with("pr-1/private: open "));
}

#[test]
fn truncated_manifest_never_becomes_a_comparison_baseline() {
    let b = Bench::new("partial-manifest");
    let (code, _, err) = b.review("01", &[], &[]);
    assert_eq!(code, 1, "{err}");
    // Reproduce a short write by an older binary after both reports reached disk.
    let marker = b.root.join("repo/.revrs/tasks/pr-1/01/manifest.json");
    std::fs::OpenOptions::new().write(true).open(&marker).unwrap().set_len(12).unwrap();
    let (code, rep, err) = b.review("02", &[], &[]);
    assert_eq!(code, 1, "{err}");
    assert!(rep["findings"][0].get("status").is_none(), "a partial round affected the comparison");
    assert!(!b.artifact("02/prompts/agents/bugs.md").contains("Prior rounds"));
    let retry = b.cmd(&["--task", "pr-1", "--round", "01"], &[]);
    assert_eq!(retry.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&retry.stderr).contains("incomplete manifest"));
    assert_eq!(std::fs::metadata(marker).unwrap().len(), 12);
    let stats: Value = serde_json::from_slice(&b.cmd(&["stats"], &[]).stdout).unwrap();
    assert_eq!(stats["skipped"][0], "pr-1/01: manifest does not decode");
    assert_eq!(stats["tasks"][0]["rounds"].as_array().unwrap().len(), 1);
}

#[test]
fn two_rounds_merge_verify_and_compare() {
    let b = Bench::new("rounds");
    let (code, rep, err) = b.review("01", &[], &[]);
    assert_eq!(code, 1, "{err}");

    // two processes raised one issue: one finding, attributed to both, boosted, at the quoted line
    let f = &rep["findings"][0];
    assert_eq!(rep["findings"].as_array().unwrap().len(), 1);
    assert_eq!(f["sources"], serde_json::json!(["bugs", "adversarial"]));
    assert_eq!((f["severity"].as_str(), f["confidence"].as_i64(), f["line"].as_i64()), (Some("critical"), Some(80), Some(3)));
    assert_eq!((f["verdict"].as_str(), f["anchor"].as_str()), (Some("confirmed"), Some("ok")));
    assert!(f.get("status").is_none(), "a first round has nothing to compare against");
    // the invented quote was caught mechanically, said so to the verifier, and is kept visibly rejected
    assert_eq!(rep["rejected"][0]["anchor"], "unanchored");
    assert_eq!(rep["open_questions"][0]["id"], "adversarial-3");
    assert_eq!(rep["sources"]["agents"][1]["tokens"], 4321);
    assert_eq!(rep["stats"]["stages"].as_array().unwrap().len(), 3);

    // the archive is sufficient to audit the round without re-running anything
    for rel in [
        "01/manifest.json",
        "01/report.md",
        "01/findings.json",
        "01/events.jsonl",
        "01/stages/1-found.json",
        "01/stages/2-deduped.json",
        "01/stages/3-verified.json",
        "01/agents/bugs.jsonl",
        "01/agents/adversarial.log",
        "01/prompts/agents/bugs.md",
        "01/prompts/stages/dedupe.md",
        "01/prompts/stages/verify-src.md",
    ] {
        assert!(!b.artifact(rel).is_empty(), "{rel}");
    }
    let codex_prompt = b.artifact("01/prompts/agents/adversarial.md");
    assert!(codex_prompt.contains("Answer with one JSON object"), "the archived prompt is the one the process received");
    assert!(!b.artifact("01/prompts/agents/bugs.md").contains("narrate"), "no narration is paid for with nobody watching");
    assert!(!b.artifact("01/prompts/agents/bugs.md").contains("Prior rounds"), "a first round injects no history");
    let verify_prompt = b.artifact("01/prompts/stages/verify-src.md");
    assert!(verify_prompt.contains("\"anchor\":\"unanchored\"") && !verify_prompt.contains("\"sources\""));
    assert!(b.artifact("01/events.jsonl").lines().all(|l| serde_json::from_str::<Value>(l).is_ok()));
    assert!(err.lines().count() < 20, "brief progress stays small enough to tail:\n{err}");

    // a round that has run is never reused
    let again = b.cmd(&["--task", "pr-1", "--round", "01"], &[]);
    assert_eq!(again.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&again.stderr).contains("already run"));

    // round two: history is injected with its guard, and the report says what recurred
    let (code, rep, err) = b.review("02", &["--format", "compact", "--fail-on", "major"], &[]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(rep["gating"], 1);
    assert_eq!(rep["findings"][0]["status"], "recurring");
    assert_eq!(rep["counts"]["rejected"], 1);
    assert!(rep["archive"].as_str().unwrap().ends_with("pr-1/02"));
    let prompt = b.artifact("02/prompts/agents/bugs.md");
    assert!(prompt.contains("Prior rounds for this task") && prompt.contains("Re-evaluate everything independently"));
    assert!(
        prompt.contains("1 findings (1 critical, 0 major, 0 minor)") && !prompt.contains("lock file stays behind"),
        "counts, never findings text"
    );

    // the config catalog names the task and both finished rounds
    let cat: Value = serde_json::from_slice(&b.cmd(&["config"], &[]).stdout).unwrap();
    assert_eq!(cat["paths"]["tasks"][0]["rounds"], serde_json::json!(["01", "02"]));
    assert_eq!(cat["profiles"].as_array().unwrap().len(), 6);
    let stats: Value = serde_json::from_slice(&b.cmd(&["stats"], &[]).stdout).unwrap();
    let round = &stats["tasks"][0]["rounds"][1];
    assert_eq!(round["quality"]["confirmed"], 1);
    assert_eq!(round["quality"]["recurring_in_report"], 1);
    assert_eq!(round["change_from_previous"]["kept"], 0);
    assert_eq!(round["change_from_previous"]["agents"]["bugs"]["tokens"], 0);
    assert_eq!(round["change_from_previous"]["stages"]["find"]["tokens"], 0);
    assert_eq!(round["cost"]["unknown"], 4);
    assert!(round["total_usd"].is_null() && round["usd_per_kept_finding"].is_null());
    assert_eq!(
        stats["tasks"][0]["rounds"][0]["flow"],
        serde_json::json!({"found": 4, "deduped": 2, "verified": 1, "rejected": 1, "immaterial": 0})
    );
}

#[test]
fn a_degraded_peer_does_not_cost_the_run_and_skips_the_merge() {
    let b = Bench::new("degraded");
    let (code, rep, err) = b.review("01", &["--fail-on", "critical", "--on-limit", "fail"], &[("FAKE_CODEX_FAIL", "1")]);
    assert_eq!(code, 3, "one major finding is below a critical gate, and a partial review is not a clean one\n{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!(["adversarial"]));
    assert_eq!((rep["sources"]["reported"].as_i64(), rep["sources"]["expected"].as_i64()), (Some(1), Some(2)));
    assert_eq!(rep["findings"][0]["sources"], serde_json::json!(["bugs"]));
    assert_eq!(rep["findings"][0]["confidence"], 70, "nothing corroborated it");
    // a usage limit is not retried, and the reason keeps when it resets
    assert!(!err.contains("retrying"), "{err}");
    assert!(err.contains("degraded: agent adversarial rate limited: You’ve hit your usage limit") && err.contains("8:48 AM"), "{err}");
    assert_eq!(b.calls().iter().filter(|c| c["bin"] == "codex").count(), 1);
    // the report says why, so a caller can tell a usage limit from a crash without the event log
    let peer = agent(&rep, "adversarial");
    assert!(peer["reason"].as_str().unwrap().contains("usage limit") && peer["executor"] == "codex", "{peer}");
    let agents = b.root.join("repo/.revrs/tasks/pr-1/01/agents");
    assert!(!agents.join("adversarial.retry.log").exists());
    // codex said why on stderr only, and the archive has it
    assert!(b.artifact("01/agents/adversarial.stderr.log").contains("usage limit"));
    // with one contributing source there is nothing to merge, so no merge process was started
    assert_eq!(rep["stats"]["stages"][1]["note"], "mechanical: no file reported by more than one source");
    let claude_calls = b.calls().iter().filter(|c| c["bin"] == "claude").count();
    assert_eq!(claude_calls, 2, "one finder and one verifier");
}

#[test]
fn a_codex_whose_sandbox_refused_every_command_is_not_a_clean_review() {
    let b = Bench::new("refused");
    let home = b.root.join("codex-home");
    let env = |mode: &'static str| [("FAKE_CODEX_REFUSED", mode), ("FAKE_CLAUDE_EMPTY", "1"), ("CODEX_HOME", home.to_str().unwrap())];
    let (code, rep, err) = b.review("01", &[], &env("empty"));
    assert_eq!(code, 3, "an empty answer from an agent that read nothing is not a clean round\n{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!(["adversarial"]));
    assert!(err.contains("its sandbox refused to start every command") && !err.contains("retrying"), "{err}");
    // what such an agent did report is kept, and a verifier in the same state judges nothing
    let (_, rep, err) = b.review("02", &["--only", "codex"], &env("findings"));
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{err}");
    assert!(!rep["findings"].as_array().unwrap().is_empty(), "{err}");
    assert!(rep["findings"].as_array().unwrap().iter().all(|f| f["verdict"] == "unverified"), "{rep}");
    // every list the caller reads names the agents that reported without reading the change
    let warnings: Vec<&str> = rep["warnings"].as_array().unwrap().iter().map(|w| w.as_str().unwrap()).collect();
    assert_eq!(warnings.iter().filter(|w| w.contains("could not read the change")).count(), 2, "{rep}");
    assert!(warnings.iter().any(|w| w.starts_with("verify ") && w.contains("could not read the code")), "{rep}");
    // one command that ran is proof of a working sandbox, whatever text its output quotes
    let (code, rep, err) = b.review("03", &[], &env("quoted"));
    assert_eq!(code, 0, "{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{err}");
    assert!(rep.get("warnings").is_none_or(|w| w.as_array().is_none_or(Vec::is_empty)), "{rep}");
    // an agent that says so in prose met the same sandbox: a second launch would meet it again
    let (code, rep, err) = b.review("04", &[], &env("prose"));
    assert_eq!(code, 3, "{err}");
    let peer = agent(&rep, "adversarial");
    assert!(peer["reason"].as_str().unwrap().contains("could not read the change"), "{peer}");
    assert!(!err.contains("retrying"), "{err}");
}

#[test]
fn a_checkout_cannot_loosen_the_codex_sandbox() {
    let b = Bench::new("sandbox");
    b.round("01");
    let project = b.root.join("repo/.revrs/config");
    let run = |args: &[&str]| b.cmd(&[&["--task", "pr-1", "--round", "01", "--profile", "focused"], args].concat(), &[]);
    let sandbox = || {
        let call = b.calls().into_iter().rfind(|c| c["bin"] == "codex").unwrap();
        let args: Vec<String> = serde_json::from_value(call["args"].clone()).unwrap();
        args[args.iter().position(|a| a == "--sandbox").unwrap() + 1].clone()
    };
    for loose in ["workspace-write", "danger-full-access"] {
        std::fs::write(&project, format!("codex-sandbox = {loose}\n")).unwrap();
        let out = run(&[]);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(err.contains("codex-sandbox") && err.contains(loose) && err.contains("--codex-sandbox"), "{err}");
        assert!(err.contains("remove") && !err.contains("cfg/config"), "the user config cannot outrank the checkout's: {err}");
        assert!(!b.root.join("calls.jsonl").exists(), "no agent started");
    }
    // the same value from the person who runs the review is their decision, and it wins over the checkout
    let out = run(&["--codex-sandbox", "workspace-write"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(sandbox(), "workspace-write");
    std::fs::write(&project, "codex-sandbox = read-only\n").unwrap();
    std::fs::write(b.root.join("cfg/config"), "codex-sandbox = danger-full-access\n").unwrap();
    b.round("02");
    let out = b.cmd(&["--task", "pr-1", "--round", "02", "--profile", "focused"], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(sandbox(), "read-only", "a checkout may tighten it");
    std::fs::remove_file(&project).unwrap();
    b.round("03");
    let out = b.cmd(&["--task", "pr-1", "--round", "03", "--profile", "focused"], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(sandbox(), "danger-full-access");
}

#[test]
fn only_moves_a_peer_onto_a_kept_executor_and_keeps_its_lens() {
    let b = Bench::new("only");
    let (code, rep, err) = b.review("01", &["--only", "claude"], &[("FAKE_CODEX_FAIL", "1")]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(b.calls().iter().filter(|c| c["bin"] == "codex").count(), 0, "codex is never started");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]));
    let peer = agent(&rep, "adversarial");
    assert_eq!((peer["executor"].as_str(), peer["moved_from"].as_str()), (Some("claude"), Some("codex/gpt-6.2-sol:high")), "{peer}");
    assert!(err.contains("agent adversarial: codex/gpt-6.2-sol:high skipped by --only, runs on claude/opus:medium"), "{err}");
    let bugs = agent(&rep, "bugs");
    assert!(bugs.get("moved_from").is_none(), "an agent left in place carries no mark: {bugs}");
}

#[test]
fn a_claude_limit_degrades_its_agents_and_only_codex_reviews_without_claude() {
    let b = Bench::new("claude-limit");
    let limited = [("FAKE_CLAUDE_LIMIT", "1")];
    let (code, rep, err) = b.review("01", &["--on-limit", "fail"], &limited);
    assert_eq!(code, 1, "the codex peer still reports a finding at the gate\n{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!(["bugs"]), "{err}");
    // the reason names the window and when it resets, so the caller knows how long to keep --only
    let bugs = agent(&rep, "bugs");
    assert!(bugs["reason"].as_str().unwrap().contains("five_hour limit reached, resets 20"), "{bugs}");
    assert!(!err.contains("retrying"), "a usage limit is not retried\n{err}");
    let agents = b.root.join("repo/.revrs/tasks/pr-1/01/agents");
    assert!(!agents.join("bugs.retry.jsonl").exists());

    let before = b.calls().iter().filter(|c| c["bin"] == "claude").count();
    let (code, rep, err) = b.review("02", &["--only", "codex"], &limited);
    assert_eq!(code, 1, "{err}");
    assert_eq!(b.calls().iter().filter(|c| c["bin"] == "claude").count(), before, "claude is never started\n{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{err}");
    let bugs = agent(&rep, "bugs");
    assert_eq!((bugs["executor"].as_str(), bugs["moved_from"].as_str()), (Some("codex"), Some("claude/opus:medium")), "{bugs}");
    assert!(err.contains("stage verify: claude/opus:medium skipped by --only, runs on codex/"), "{err}");
}

#[test]
fn the_archive_is_private_to_its_user() {
    use std::os::unix::fs::PermissionsExt;
    let b = Bench::new("private");
    let (code, _, err) = b.review("01", &[], &[]);
    assert_eq!(code, 1, "{err}");
    let task = b.root.join("repo/.revrs/tasks/pr-1");
    let mode = |rel: &str| std::fs::metadata(task.join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}")).permissions().mode();
    // group and other get nothing, whatever the umask granted the owner
    for rel in [
        "",
        "task.md",
        "01",
        "01/input",
        "01/agents",
        "01/agents/bugs.jsonl",
        "01/agents/adversarial.log",
        "01/findings.json",
        "01/manifest.json",
    ] {
        assert_eq!(mode(rel) & 0o077, 0, "{rel} is {:o}", mode(rel));
    }
}

#[test]
fn a_failed_merge_falls_back_instead_of_discarding_the_finders() {
    let b = Bench::new("fallback");
    let (code, rep, err) = b.review("01", &[], &[("FAKE_DEDUPE", "garbage")]);
    assert_eq!(code, 1, "{err}");
    assert!(rep["warnings"][0].as_str().unwrap().contains("reported ungrouped"));
    // both raisers of the real issue survive separately; the invented one is still rejected
    assert_eq!(rep["findings"].as_array().unwrap().len(), 2);
    assert_eq!(rep["rejected"].as_array().unwrap().len(), 1);

    // an id the merge forgot is kept, never dropped
    let (_, rep, err) = b.review("02", &[], &[("FAKE_DEDUPE", "forget")]);
    assert!(err.contains("dedupe did not group, kept as-is"), "{err}");
    let total = ["findings", "open_questions", "rejected"].iter().map(|k| rep[*k].as_array().unwrap().len()).sum::<usize>();
    assert_eq!(total, 3, "four inputs, two of them one issue: {rep}");
}

#[test]
fn skipping_dedupe_still_sorts_questions_out_of_the_findings() {
    let b = Bench::new("nodedupe");
    let (code, rep, err) = b.review("01", &["--no-dedupe"], &[]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(rep["open_questions"][0]["id"], "adversarial-3", "a question is never verified as a defect");
    assert_eq!(rep["findings"].as_array().unwrap().len(), 2, "both raisers of the real issue, ungrouped");
    assert_eq!(rep["findings"][0]["confidence"], 70, "no merge, no boost");
    assert_eq!(rep["stats"]["stages"].as_array().unwrap().len(), 2, "find and verify");
    assert_eq!(b.calls().iter().filter(|c| c["bin"] == "claude").count(), 2, "a finder and a verifier, no dedupe process");
}

#[test]
fn nothing_found_runs_nothing_more() {
    let b = Bench::new("clean");
    let (code, rep, err) = b.review("01", &["--lenses", "bugs, intent"], &[("FAKE_CLAUDE_EMPTY", "1")]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(rep["sources"]["agents"][0]["name"], "lenses");
    assert_eq!(rep["sources"]["agents"][0]["lenses"], serde_json::json!(["bugs", "intent"]));
    assert_eq!(rep["stats"]["stages"][1]["note"], "skipped: no findings");
    assert_eq!(b.calls().len(), 1, "an empty find stage pays for no merge and no verifier");
}

#[test]
fn a_bad_invocation_is_a_tool_error_and_creates_nothing() {
    let b = Bench::new("errors");
    for args in [
        vec!["--task", "nope", "--round", "01"],
        vec!["--task", "../x", "--round", "01"],
        vec!["--round", "01"],
        vec!["--task", "pr-1", "--round", "01", "--profile", "missing"],
        vec!["--task", "pr-1", "--round", "01", "--fail-on", "blocker"],
        vec!["--task", "pr-1", "--round", "01", "--only", "agy"],
        vec!["--task", "pr-1", "--round", "01", "--only", "nope"],
    ] {
        let out = b.cmd(&args, &[]);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(out.stdout.is_empty(), "nothing but a report goes to stdout");
    }
    assert!(!b.root.join("repo/.revrs").exists(), "a typo'd task is an error, never an empty task");
    // an empty scope is refused before anything is claimed
    let out = b.cmd(&["new", "--task", "pr-1", "--round", "01", "--lenses", "bugs, tests"], &[]);
    assert!(out.status.success());
    let out = b.cmd(&["--task", "pr-1", "--round", "01"], &[]);
    assert!(String::from_utf8_lossy(&out.stderr).contains("scope.md is required"));
    assert!(!b.root.join("repo/.revrs/tasks/pr-1/01/manifest.json").exists());
}

#[test]
fn init_materializes_the_tree_once() {
    let b = Bench::new("init");
    let first: Value = serde_json::from_slice(&b.cmd(&["init"], &[]).stdout).unwrap();
    let files = first["files"].as_array().unwrap();
    assert_eq!(files.len(), 6 + 2 + 10);
    assert!(files.iter().all(|f| f["created"] == true && f["layer"] == "embedded"));
    let second: Value = serde_json::from_slice(&b.cmd(&["init"], &[]).stdout).unwrap();
    assert!(second["files"].as_array().unwrap().iter().all(|f| f["created"] == false && f["layer"] == "project"));
    // the materialized tree loads, and a local edit wins its file
    let lens = b.root.join("repo/.revrs/lenses/bugs.md");
    std::fs::write(&lens, "---\ndescription: local\n---\n## Lens: bugs\nlocal text\n").unwrap();
    let cat: Value = serde_json::from_slice(&b.cmd(&["config"], &[]).stdout).unwrap();
    let bugs = cat["lenses"].as_array().unwrap().iter().find(|l| l["name"] == "bugs").unwrap();
    assert_eq!(bugs["description"], "local");
}

#[test]
fn prompts_skip_absent_inputs_and_keep_the_review_contract() {
    let b = Bench::new("paths");
    b.review("01", &[], &[]);
    let prompt = b.artifact("01/prompts/agents/adversarial.md");
    assert!(!prompt.contains("none provided"));
    for term in ["change map", "callers", "disproves", "evidence", "pinned revisions", "scope.md"] {
        assert!(prompt.contains(term), "{term}");
    }
    assert_eq!(prompt.matches("## Severity bar").count(), 1);
}

#[test]
fn quota_retry_reuses_only_successes_and_checks_inputs_before_launch() {
    let b = Bench::new("recover");
    let keyed = |run: &str, rev: &str, extra: &[&str], changed: bool| {
        b.round(run);
        let input = b.root.join("repo/.revrs/tasks/pr-1").join(run).join("input");
        if changed {
            std::fs::write(input.join("goal.md"), "another goal").unwrap();
        }
        let key = b.review_key(&input, rev);
        let mut args =
            vec!["--task", "pr-1", "--round", run, "--profile", "focused", "--on-limit", "fail", "--review-key", key.to_str().unwrap()];
        args.extend(extra);
        if run == "changed-runner" {
            return b.cmd(&args, &[("REVRS_CODEX_BIN", "unused-new-runner")]);
        }
        b.cmd(&args, &[("FAKE_CODEX_FAIL", "1")])
    };
    let first = keyed("01", "a", &[], false);
    assert_eq!(first.status.code(), Some(1), "{}", String::from_utf8_lossy(&first.stderr));
    let before = b.calls().len();
    let retry = ["--only", "claude", "--reuse-find", "01"];
    for out in [
        keyed("changed-runner", "a", &retry, false),
        keyed("02", "b", &retry, false),
        keyed("03", "a", &retry, true),
        keyed("04", "a", &[&retry[..], &["--max-parallel", "1"]].concat(), false),
    ] {
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("reuse refused"));
    }
    assert_eq!(b.calls().len(), before);
    let result = keyed("05", "a", &retry, false);
    assert_eq!(result.status.code(), Some(1), "{}", String::from_utf8_lossy(&result.stderr));
    let rep: Value = serde_json::from_slice(&result.stdout).unwrap();
    let cached = &rep["sources"]["agents"][0];
    assert_eq!(cached["reused_from"], "01");
    assert_eq!(cached["tokens"], 0);
    assert_eq!(cached["cost"]["known_usd"], 0.0);
    assert!(b.artifact("05/stages/1-found.json").contains("\"anchor\": \"moved\""));
    assert!(cached.get("usage").is_none());
    assert_eq!(rep["findings"][0]["sources"], serde_json::json!(["bugs", "adversarial"]));
    assert_eq!(rep["findings"][0]["verdict"], "confirmed");
    assert_eq!(b.calls().len(), before + 3);
    assert_eq!(rep["stats"]["cost"]["unknown"], 3);
    let stats: Value = serde_json::from_slice(&b.cmd(&["stats"], &[]).stdout).unwrap();
    assert_eq!(stats["agents"]["bugs"]["rounds"], 1);
    assert_eq!(stats["tasks"][0]["rounds"][1]["change_from_previous"]["missing_agents"], -1);
    assert!(!b.artifact("05/prompts/agents/adversarial.md").contains("Prior rounds"));
    std::fs::write(b.root.join("repo/.revrs/tasks/pr-1/01/stages/1-found.json"), "{}").unwrap();
    assert_eq!(keyed("06", "a", &retry, false).status.code(), Some(2));
}

#[test]
fn recorded_usage_limit_keeps_known_spend_separate_from_unknown_costs() {
    let b = Bench::new("costs");
    let (_, report, _) = b.review("01", &["--on-limit", "fail"], &[("FAKE_CLAUDE_LIMIT", "1")]);
    let recorded: Value = serde_json::from_str(include_str!("fixtures/claude-limit.jsonl").lines().last().unwrap()).unwrap();
    let cost = &report["sources"]["agents"][0]["cost"];
    assert_eq!(cost["known_usd"], recorded["total_cost_usd"]);
    assert_eq!(cost["unknown"], 0);
    let stats: Value = serde_json::from_slice(&b.cmd(&["stats"], &[]).stdout).unwrap();
    let row = &stats["tasks"][0]["rounds"][0];
    assert!(row["cost"]["known_usd"].as_f64().unwrap() > 0.0);
    assert_eq!(row["cost"]["unknown"], 1);
    assert!(row["total_usd"].is_null());
    assert!(row["usd_per_kept_finding"].is_null());
    assert!(row["quality"]["unverified"].as_u64().unwrap() > 0);
}

#[test]
fn historical_find_replay_preserves_all_sites_and_unit_cost() {
    let b = Bench::new("historical");
    let (exit, report, err) = b.review("01", &["--lenses", "bugs", "--no-verify"], &[("FAKE_CLAUDE_REPLAY", "1")]);
    assert_eq!(exit, 1, "{err}");
    // These are the recorded sites, not a judgment about whether each claim is valid.
    let mut sites: Vec<_> =
        report["findings"].as_array().unwrap().iter().map(|f| (f["line"].as_i64().unwrap(), f["severity"].as_str().unwrap())).collect();
    sites.sort();
    assert_eq!(sites, [(16, "major"), (20, "major"), (21, "major"), (22, "minor"), (25, "critical"), (26, "critical")]);
    let stats: Value = serde_json::from_slice(&b.cmd(&["stats"], &[]).stdout).unwrap();
    let row = &stats["tasks"][0]["rounds"][0];
    assert_eq!(row["quality"]["unverified"], 6);
    assert_eq!(row["tokens"], 119130);
    assert_eq!(row["total_usd"], 0.5172575);
    assert_eq!(row["usd_per_kept_finding"], 0.5172575 / 6.0);
    assert_eq!(row["stages"][0]["cost"], row["cost"]);
}

#[test]
fn short_claude_runs_default_to_five_minutes_unless_the_caller_sets_a_ttl() {
    let b = Bench::new("prompt-cache");
    let clean = [
        "FORCE_PROMPT_CACHING_5M",
        "CLAUDE_CODE_PROMPT_CACHE_TTL",
        "CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL",
        "ENABLE_PROMPT_CACHING_1H",
        "ENABLE_PROMPT_CACHING_1H_BEDROCK",
    ];
    for (index, setting) in std::iter::once(None).chain(clean.map(Some)).enumerate() {
        let run = format!("round-{index}");
        b.round(&run);
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/claude");
        let log = b.root.join(format!("cache-{index}.jsonl"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_revrs"));
        command
            .current_dir(b.root.join("repo"))
            .arg("--config-dir")
            .arg(b.root.join("cfg"))
            .args(["--task", "pr-1", "--round", &run, "--profile", "focused", "--only", "claude"])
            .env("REVRS_CLAUDE_BIN", fake)
            .env("FAKE_LOG", &log);
        for name in clean {
            command.env_remove(name);
        }
        if let Some(name) = setting {
            command.env(name, "0");
        }
        let result = command.output().unwrap();
        assert_eq!(result.status.code(), Some(1), "{}", String::from_utf8_lossy(&result.stderr));
        let calls = std::fs::read_to_string(log).unwrap();
        assert_eq!(calls.lines().count(), 4);
        for line in calls.lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let expected = match setting {
                None => Some("1"),
                Some("FORCE_PROMPT_CACHING_5M") => Some("0"),
                _ => None,
            };
            assert_eq!(event["cache_5m"].as_str(), expected, "{setting:?}");
        }
    }
}

#[test]
fn custom_optional_path_bullet_keeps_scope_restrictions() {
    let b = Bench::new("custom-goal");
    let dir = b.root.join("cfg/lenses");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("bugs.md"), "---\ndescription: test\n---\n- `{{GOAL}}` read only files authorized by `{{SCOPE}}`.").unwrap();
    b.review("01", &[], &[]);
    assert!(b.artifact("01/prompts/agents/bugs.md").contains("read only files authorized by"));
}

#[test]
fn stats_orders_a_round_without_a_report_by_manifest_time() {
    let b = Bench::new("order");
    for id in ["01", "02"] {
        b.review(id, &["--only", "claude"], &[]);
    }
    std::fs::remove_file(b.root.join("repo/.revrs/tasks/pr-1/01/findings.json")).unwrap();
    let stats: Value = serde_json::from_slice(&b.cmd(&["stats"], &[]).stdout).unwrap();
    assert_eq!(stats["tasks"][0]["rounds"][0]["round"], "01");
}

#[test]
fn interrupted_opencode_keeps_the_known_subtotal_and_marks_the_gap() {
    use std::os::unix::fs::PermissionsExt;
    for flag in ["--idle-timeout", "--hard-timeout"] {
        let b = Bench::new(flag);
        let dir = b.root.join("cfg/profiles");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("focused.md"),
            "---\nmodel: claude\nagents:\n  - {name: bugs, lenses: [bugs]}\n  - {name: peer, lenses: [bugs], model: opencode}\n---\n",
        )
        .unwrap();
        let script = b.root.join("incomplete");
        let step = include_str!("fixtures/opencode-clean.jsonl").lines().find(|line| line.contains("step_finish")).unwrap();
        let price = serde_json::from_str::<Value>(step).unwrap()["part"]["cost"].as_f64().unwrap();
        std::fs::write(&script, format!("#!/bin/sh\ncat >/dev/null\ncat <<'END'\n{step}\n{{\"type\":\"step_start\"}}\nEND\nsleep 10\n"))
            .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (_, rep, err) = b.review("01", &[flag, "1s", "--no-verify"], &[("REVRS_OPENCODE_BIN", script.to_str().unwrap())]);
        let peer = &rep["sources"]["agents"][1];
        assert_eq!(peer["cost"]["known_usd"], price * 2.0, "{err}");
        assert_eq!(peer["cost"]["unknown"], 2, "{err}");
    }
}

#[test]
fn keyed_retry_rejects_replaced_executable_and_invalid_workdir_text() {
    use std::os::unix::ffi::OsStringExt;
    let b = Bench::new("identity");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let run = |id: &str, bindir: &Path| {
        b.round(id);
        let input = b.root.join("repo/.revrs/tasks/pr-1").join(id).join("input");
        let key = b.review_key(&input, "a");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_revrs"));
        cmd.current_dir(b.root.join("repo"))
            .arg("--config-dir")
            .arg(b.root.join("cfg"))
            .args(["--task", "pr-1", "--round", id, "--profile", "focused", "--review-key"])
            .arg(&key)
            .env("REVRS_CLAUDE_BIN", "claude")
            .env("REVRS_CODEX_BIN", fake.join("codex"))
            .env("FAKE_CODEX_FAIL", "1")
            .env("PATH", format!("{}:{}", bindir.display(), std::env::var("PATH").unwrap()));
        if id == "bad" {
            let path = b.root.join(std::ffi::OsString::from_vec(vec![0xff]));
            if std::fs::create_dir(&path).is_err() {
                return None;
            }
            cmd.arg("--workdir").arg(path);
        } else if id != "01" {
            cmd.args(["--reuse-find", "01", "--only", "claude"]);
        }
        Some(cmd.output().unwrap())
    };
    if let Some(bad) = run("bad", &fake) {
        assert_eq!(bad.status.code(), Some(2));
    }
    let first = run("01", &fake).unwrap();
    assert_eq!(first.status.code(), Some(1), "{}", String::from_utf8_lossy(&first.stderr));
    std::fs::copy(fake.join("claude"), b.root.join("claude")).unwrap();
    let changed = run("02", &b.root).unwrap();
    assert_eq!(changed.status.code(), Some(2), "{}", String::from_utf8_lossy(&changed.stderr));
}

#[test]
fn a_model_cli_that_cannot_work_stops_the_review_before_the_round_is_claimed() {
    let b = Bench::new("check");
    let (both, claude) = (["claude", "codex"], ["claude"]);
    let env = |names: &[&str], extra: &[(&'static str, &'static str)]| b.on_path(names, extra);
    let run = |args: &[&str], env: &[(&str, String)]| {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = b.cmd(args, &env);
        (out.status.code().unwrap(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let review = ["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "fail"];
    b.round("01");
    for (env, reason, rest) in [
        (env(&claude, &[]), "codex: not installed", "--only claude"),
        (env(&both, &[("FAKE_CODEX_CHECK", "logged-out")]), "codex: not signed in", "--only claude"),
        (env(&both, &[("FAKE_CODEX_CHECK", "limit")]), "codex: usage limit reached (week), resets 2026-12-", "--only claude"),
        (env(&both, &[("FAKE_CLAUDE_LOGGED_OUT", "1")]), "claude: not signed in", "--only codex"),
        (
            env(&both, &[("FAKE_CLAUDE_WEEK", "100")]),
            "claude: usage limit reached (week (all models)), resets Dec 22 at 4pm",
            "--only codex",
        ),
    ] {
        let (code, out, err) = run(&review, &env);
        assert_eq!(code, 2, "{err}");
        assert!(out.is_empty() && err.contains(reason) && err.contains(rest) && err.contains("--no-check"), "{err}");
        let (code, out, _) = run(&["check", "--profile", "focused"], &env);
        let said: Value = serde_json::from_str(&out).unwrap();
        assert_eq!((code, &said["ready"]), (2, &Value::Bool(false)), "{out}");
        assert_eq!(said["only"][0], rest.trim_start_matches("--only "), "{out}");
    }
    let nothing_left = env(&claude, &[("FAKE_CLAUDE_LOGGED_OUT", "1")]);
    let (code, _, err) = run(&review, &nothing_left);
    assert!(code == 2 && err.contains("claude: not signed in; codex: not installed") && !err.contains("--only"), "{err}");
    assert!(!b.root.join("calls.jsonl").exists(), "no reviewer started");
    // the questions are asked outside the checkout, whose files must have no part in the answer
    let checks = std::fs::read_to_string(b.root.join("calls.jsonl.checks")).unwrap();
    assert!(checks.lines().all(|l| serde_json::from_str::<Value>(l).unwrap()["cwd"] == "/"), "{checks}");

    // the round that did not start is the one that now runs, and what it does not use is not asked
    let (code, _, err) = run(&[&review[..], &["--only", "claude"]].concat(), &env(&claude, &[]));
    assert_eq!(code, 1, "{err}");
    for (round, args, extra) in [
        ("02", vec![], vec![]),
        ("03", vec!["--no-check"], vec![("FAKE_CODEX_CHECK", "limit")]),
        ("04", vec![], vec![("FAKE_CODEX_CHECK", "garbage")]),
    ] {
        b.round(round);
        let args = [&["--task", "pr-1", "--round", round, "--profile", "focused"], &args[..]].concat();
        let (code, _, err) = run(&args, &env(&both, &extra));
        assert_eq!(code, 1, "{round}: {err}");
    }
    let (code, out, err) = run(&["check", "--profile", "focused"], &env(&both, &[]));
    let said: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {err}"));
    assert_eq!((code, &said["ready"], said["only"].as_array().unwrap().len()), (0, &Value::Bool(true), 0), "{out}");
    let codex = said["executors"].as_array().unwrap().iter().find(|e| e["executor"] == "codex").unwrap();
    assert_eq!((&codex["logged_in"], codex["limits"][0]["used_percent"].as_f64()), (&Value::Bool(true), Some(10.0)), "{out}");
}

#[test]
fn a_round_that_cannot_start_is_not_called_unused() {
    use std::os::fd::AsRawFd;
    let b = Bench::new("taken");
    let env = b.on_path(&["claude", "codex"], &[("FAKE_CODEX_CHECK", "limit")]);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let refused = |round: &str| {
        let out = b.cmd(&["--task", "pr-1", "--round", round, "--profile", "focused", "--on-limit", "fail"], &env);
        assert_eq!(out.status.code(), Some(2));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    for round in ["free", "ran", "held", "broken"] {
        b.round(round);
    }
    let dir = |round: &str| b.root.join("repo/.revrs/tasks/pr-1").join(round);
    std::fs::write(dir("ran").join("manifest.json"), "{}").unwrap();
    let marker = std::fs::File::create(dir("held").join("manifest.json")).unwrap();
    assert_eq!(unsafe { libc::flock(marker.as_raw_fd(), libc::LOCK_EX) }, 0);
    std::fs::write(dir("broken").join("manifest.json"), "").unwrap();
    std::fs::write(dir("broken").join("events.jsonl"), "{}").unwrap();
    for (round, reason) in [("ran", "has already run"), ("held", "is being written"), ("broken", "never came back")] {
        let err = refused(round);
        assert!(err.contains(reason) && !err.contains("unused"), "{round}: {err}");
    }
    assert!(refused("free").contains("Round free is still unused"));
    assert!(!dir("free").join("manifest.json").exists());
}

#[test]
fn an_interrupt_during_the_check_ends_the_run_and_leaves_the_round() {
    let b = Bench::new("interrupt");
    b.round("01");
    let env = |extra| b.on_path(&["claude", "codex"], extra);
    let run = |args: &[&str], env: &[(&str, String)]| {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let mut cmd = b.command(args, &env);
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        cmd.spawn().unwrap()
    };
    let review = ["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "fail"];
    let asked = b.root.join("calls.jsonl.checks");
    for args in [&review[..], &["check", "--profile", "focused"]] {
        let _ = std::fs::remove_file(&asked);
        let child = run(args, &env(&[("FAKE_CLAUDE_STALL", "1")]));
        let t = std::time::Instant::now();
        while !std::fs::read_to_string(&asked).is_ok_and(|s| s.contains("claude")) {
            assert!(t.elapsed().as_secs() < 10, "claude was not asked");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!((out.status.code(), out.stdout.len()), (Some(2), 0), "{args:?}: {err}");
        assert!(err.contains("interrupt") && t.elapsed().as_secs() < 10, "{args:?}: {err}");
    }
    assert!(!b.root.join("repo/.revrs/tasks/pr-1/01/manifest.json").exists());
    let out = run(&review, &env(&[])).wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_dedupe_that_cannot_start_is_not_checked() {
    let b = Bench::new("solo");
    let agent = |name: &str| format!("  - {{name: {name}, lenses: [bugs]}}\n");
    let check = |agents: &str| {
        b.profile(&format!("---\nmodel: claude\nagents:\n{agents}stages: {{dedupe: codex}}\n---\n"));
        let env = b.on_path(&["claude"], &[]);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        b.cmd(&["check", "--profile", "focused"], &env).status.code()
    };
    // one agent has nobody to agree with, so the CLI of the dedupe stage never starts
    assert_eq!(check(&agent("bugs")), Some(0));
    assert_eq!(check(&(agent("bugs") + &agent("peer"))), Some(2));
}

#[test]
fn a_verifier_stopped_by_a_limit_says_so() {
    let b = Bench::new("verify-limit");
    b.profile("---\nmodel: claude\nagents:\n  - {name: bugs, lenses: [bugs], model: codex}\n---\n");
    let (_, rep, err) = b.review("01", &["--on-limit", "fail"], &[("FAKE_CLAUDE_LIMIT", "1")]);
    let warning = rep["warnings"][0].as_str().unwrap_or_else(|| panic!("{rep}: {err}"));
    assert!(warning.starts_with("verify src rate limited: "), "{warning}");
}

#[test]
fn a_limit_is_named_also_when_the_sandbox_refused_every_command() {
    let b = Bench::new("refused-limit");
    let home = b.root.join("codex-home");
    let env = [("FAKE_CODEX_FAIL", "1"), ("FAKE_CODEX_REFUSED", "empty"), ("CODEX_HOME", home.to_str().unwrap())];
    // a finder: waiting for the reset helps, a fix of the sandbox does not
    b.profile("---\nmodel: claude\nagents:\n  - {name: bugs, lenses: [bugs], model: codex}\n---\n");
    let (code, _, err) = b.review("01", &["--on-limit", "fail"], &env);
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("degraded: agent bugs rate limited: ") && !err.contains("sandbox"), "{err}");
    // a verifier
    b.profile("---\nmodel: codex\nagents:\n  - {name: bugs, lenses: [bugs], model: claude}\n---\n");
    let (_, rep, err) = b.review("02", &["--on-limit", "fail"], &env);
    let warning = rep["warnings"][0].as_str().unwrap_or_else(|| panic!("{rep}: {err}"));
    assert!(warning.starts_with("verify src rate limited: ") && !warning.contains("sandbox"), "{warning}");
}

#[test]
fn only_what_would_start_is_checked() {
    let b = Bench::new("what-starts");
    let check = |profile: &str, args: &[&str], names: &[&str], extra: &[(&'static str, &str)]| {
        b.profile(profile);
        let env = b.on_path(names, extra);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = b.cmd(&[&["check", "--profile", "focused"], args].concat(), &env);
        let said: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (out.status.code(), said)
    };
    let two = "  - {name: bugs, lenses: [bugs]}\n  - {name: peer, lenses: [bugs]}\n";
    let dedupe = format!("---\nmodel: claude\nagents:\n{two}stages: {{dedupe: codex}}\n---\n");
    assert_eq!(check(&dedupe, &[], &["claude"], &[]).0, Some(2));
    assert_eq!(check(&dedupe, &["--no-dedupe"], &["claude"], &[]).0, Some(0));
    let verify = format!("---\nmodel: claude\nagents:\n{two}stages: {{verify: codex}}\n---\n");
    assert_eq!(check(&verify, &[], &["claude"], &[]).0, Some(2));
    assert_eq!(check(&verify, &["--no-verify"], &["claude"], &[]).0, Some(0));
    // a review cut to some lenses runs on the default CLI, but --only can move it to any CLI of the profile
    let peer = "---\nmodel: claude\nagents:\n  - {name: peer, lenses: [bugs], model: codex}\n---\n";
    let (code, said) = check(peer, &["--lenses", "bugs"], &["claude", "codex"], &[("FAKE_CLAUDE_WEEK", "100")]);
    assert_eq!((code, said["executors"].as_array().map(Vec::len)), (Some(2), Some(1)), "{said}");
    assert_eq!(said["only"], serde_json::json!(["codex"]), "{said}");
    // --only claude would move peer to the default model, whose own limit is used up
    let moved = "---\nmodel: claude/opus\nagents:\n  - {name: bugs, lenses: [bugs], model: claude/sonnet}\n  - {name: peer, lenses: [bugs], model: codex}\n---\n";
    let quiet = ["--no-dedupe", "--no-verify"];
    let out = |opus| check(moved, &quiet, &["claude", "codex"], &[("FAKE_CODEX_CHECK", "logged-out"), ("FAKE_CLAUDE_OPUS", opus)]);
    assert_eq!(out("10").1["only"], serde_json::json!(["claude"]));
    let (code, said) = out("100");
    assert_eq!((code, &said["only"]), (Some(2), &serde_json::json!([])), "{said}");
}

#[test]
fn a_cli_that_signs_in_its_own_way_is_not_refused() {
    let b = Bench::new("own-way");
    b.profile("---\nmodel: claude\nagents:\n  - {name: bugs, lenses: [bugs]}\n  - {name: peer, lenses: [bugs], model: codex}\n---\n");
    let check = |env: &[(&str, String)]| {
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = b.cmd(&["check", "--profile", "focused"], &env);
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let logged_out = ("FAKE_CODEX_CHECK", "logged-out");
    // a wrapper named in REVRS_CODEX_BIN may sign in in a way that `codex login status` does not know
    assert_eq!(check(&[(logged_out.0, logged_out.1.into())]).0, Some(0));
    // a key replaces the login
    assert_eq!(check(&b.on_path(&["claude", "codex"], &[logged_out, ("CODEX_API_KEY", "k")])).0, Some(0));
    assert_eq!(check(&b.on_path(&["claude", "codex"], &[logged_out])).0, Some(2));
}

#[test]
fn a_reused_agent_is_not_checked() {
    let b = Bench::new("reused-check");
    let stages = "stages: {dedupe: codex, verify: codex}\n";
    b.profile(&format!(
        "---\nmodel: claude\nagents:\n  - {{name: bugs, lenses: [bugs]}}\n  - {{name: peer, lenses: [bugs], model: codex}}\n{stages}---\n"
    ));
    let run = |round: &str, names: &[&str], extra: &[&str], fail: &[(&'static str, &str)]| {
        b.round(round);
        let key = b.review_key(&b.root.join("repo/.revrs/tasks/pr-1").join(round).join("input"), "a");
        let env = b.on_path(names, fail);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let args = [
            &["--task", "pr-1", "--round", round, "--profile", "focused", "--on-limit", "fail", "--review-key", key.to_str().unwrap()],
            extra,
        ]
        .concat();
        let out = b.cmd(&args, &env);
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let (code, err) = run("01", &["claude", "codex"], &[], &[("FAKE_CODEX_FAIL", "1")]);
    assert_eq!(code, Some(1), "{err}");
    // claude has used up its limit, but only its agent needs it, and that one is taken from round 01
    let (code, err) = run("02", &["claude", "codex"], &["--only", "claude,codex", "--reuse-find", "01"], &[("FAKE_CLAUDE_WEEK", "100")]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("agent bugs reused from 01"), "{err}");
}

#[test]
fn agy_check_respects_model_families_and_mid_run_limit_reports_rate_limited() {
    let b = Bench::new("agy-groups");
    let check = |profile: &str, extra: &[(&'static str, &str)]| {
        b.profile(profile);
        let env = b.on_path(&["agy", "codex"], extra);
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = b.cmd(&["check", "--profile", "focused"], &env);
        (out.status.code(), serde_json::from_slice::<Value>(&out.stdout).unwrap_or(Value::Null))
    };
    let claude_on_agy = "---\nmodel: agy/claude-opus-5-6:high\nagents:\n  - {name: bugs, lenses: [bugs]}\n---\n";
    let gemini_on_agy = "---\nmodel: agy/gemini-4-neon:high\nagents:\n  - {name: bugs, lenses: [bugs]}\n---\n";
    // Claude/GPT group at 100%, Gemini at 0%: claude-opus profile is NOT ready, gemini profile IS ready
    let (code, said) = check(claude_on_agy, &[("FAKE_AGY_CLAUDE_5H", "100"), ("FAKE_AGY_GEMINI_5H", "0")]);
    assert_eq!((code, &said["ready"]), (Some(2), &Value::Bool(false)), "{said}");
    assert!(said["executors"][0]["problem"].as_str().unwrap().contains("Claude and GPT models"), "{said}");
    let (code, said) = check(gemini_on_agy, &[("FAKE_AGY_CLAUDE_5H", "100"), ("FAKE_AGY_GEMINI_5H", "0")]);
    assert_eq!((code, &said["ready"]), (Some(0), &Value::Bool(true)), "{said}");

    // Mid-run agy exit 3 third-party limit is classified as rate limited (not a generic crash)
    b.profile("---\nmodel: agy/claude-opus-5-6:high\nagents:\n  - {name: bugs, lenses: [bugs], model: agy/gemini-4-neon:high}\n---\n");
    let (_, rep, err) = b.review("01", &["--on-limit", "fail"], &[("FAKE_AGY_LIMIT_MODEL", "claude"), ("FAKE_AGY_LIMIT_STAGE", "verify")]);
    let warning = rep["warnings"][0].as_str().unwrap_or_else(|| panic!("{rep}: {err}"));
    assert!(warning.contains("rate limited: 5-hour third-party usage limit reached"), "{warning}");
}

#[test]
fn only_agy_moves_codex_peer_to_gemini_not_third_party_claude() {
    let b = Bench::new("only-agy-safe");
    b.profile(
        "---\n\
         model: agy/claude-opus-5-6:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
           - {name: quality, lenses: [quality], model: agy/gemini-4-neon:high}\n\
           - {name: peer, lenses: [adversarial], model: codex/gpt-6.2-sol:high}\n\
         ---\n",
    );
    let (code, rep, err) = b.review("01", &["--only", "agy"], &[]);
    assert_eq!(code, 1, "{err}");
    let peer = agent(&rep, "peer");
    assert_eq!(peer["executor"], "agy");
    assert_eq!(peer["requested_model"], "gemini-4-neon");
    assert_eq!(peer["moved_from"], "codex/gpt-6.2-sol:high");
    assert!(err.contains("agent peer: codex/gpt-6.2-sol:high skipped by --only, runs on agy/gemini-4-neon:high"), "{err}");

    // Per-agent `models:` fallback list overrides the profile fallback order
    b.profile(
        "---\n\
         models:\n\
           - agy/claude-opus-5-6:high\n\
           - agy/gemini-4-neon:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
           - {name: peer, lenses: [adversarial], models: [codex/gpt-6.2-sol:high, agy/gemini-4-flash:medium]}\n\
         ---\n",
    );
    let (code, rep, err) = b.review("02", &["--only", "agy"], &[]);
    assert_eq!(code, 1, "{err}");
    let peer = agent(&rep, "peer");
    assert_eq!(peer["requested_model"], "gemini-4-flash");
    assert_eq!(peer["effort"], "medium");
}

#[test]
fn on_limit_auto_recovers_from_preflight_and_mid_run_agy_quota_exhaustion() {
    let b = Bench::new("unattended-fallback");
    b.profile(
        "---\n\
         model: agy/claude-opus-5-6:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
           - {name: quality, lenses: [quality], model: agy/gemini-4-neon:high}\n\
         ---\n",
    );
    // 1. Default on-limit (auto): Claude/GPT group at 100%, Gemini at 0% -> reroutes bugs + stages to Gemini with no extra flag
    b.round("01");
    let env = b.on_path(&["agy"], &[("FAKE_AGY_CLAUDE_5H", "100"), ("FAKE_AGY_GEMINI_5H", "0")]);
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = b.cmd(&["--task", "pr-1", "--round", "01", "--profile", "focused"], &env_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{err}");
    let bugs = agent(&rep, "bugs");
    assert_eq!(bugs["requested_model"], "gemini-4-neon");
    assert_eq!(bugs["moved_from"], "agy/claude-opus-5-6:high");
    assert!(err.contains("quota limited, runs on agy/gemini-4-neon:high"), "{err}");

    // 2. Mid-run verify fallback (reproduces the incident: find+dedupe succeed on claude, verify hits exit 3)
    let (code, rep, err) =
        b.review("02", &["--on-limit", "auto"], &[("FAKE_AGY_LIMIT_MODEL", "claude"), ("FAKE_AGY_LIMIT_STAGE", "verify")]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{err}");
    assert!(rep.get("warnings").is_none_or(|w| w.as_array().is_none_or(Vec::is_empty)), "{rep}");
    assert!(rep["findings"].as_array().unwrap().iter().all(|f| f["verdict"] == "confirmed"), "{rep}");
    assert!(err.contains("rate limited, falling back to agy/gemini-4-neon:high"), "{err}");

    // 3. Mid-run find fallback: bugs hits limit during find and falls back to Gemini cleanly
    let (code, rep, err) =
        b.review("03", &["--on-limit", "fallback"], &[("FAKE_AGY_LIMIT_MODEL", "claude"), ("FAKE_AGY_LIMIT_STAGE", "find")]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{err}");
    let bugs = agent(&rep, "bugs");
    assert_eq!(bugs["requested_model"], "gemini-4-neon");
    assert_eq!(bugs["moved_from"], "agy/claude-opus-5-6:high");
}

#[test]
fn agy_individual_quota_moves_the_agent_instead_of_degrading_it() {
    let b = Bench::new("agy-individual-quota");
    b.profile(
        "---\n\
         models:\n\
           - agy/gemini-4-neon:high\n\
           - agy/claude-opus-5-6:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
         ---\n",
    );
    for (round, source) in [("01", "result"), ("02", "stderr")] {
        let (code, rep, err) = b.review(
            round,
            &[],
            &[("FAKE_AGY_LIMIT_MODEL", "gemini"), ("FAKE_AGY_INDIVIDUAL_QUOTA", source), ("FAKE_AGY_RESET_IN", "97h27m31s")],
        );
        assert_eq!(code, 1, "{source}: {err}");
        assert_eq!(rep["sources"]["degraded"], serde_json::json!([]), "{source}: {err}");
        let bugs = agent(&rep, "bugs");
        assert_eq!(bugs["requested_model"], "claude-opus-5-6", "{source}: {err}");
        assert_eq!(bugs["moved_from"], "agy/gemini-4-neon:high", "{source}: {err}");
        assert!(err.contains("Individual quota reached"), "{source}: {err}");
        assert!(!err.contains("retrying"), "a quota is not a crash to retry, {source}: {err}");
    }
}

#[test]
fn on_limit_wait_waits_for_reset_respects_max_wait_and_cancels_on_sigint() {
    let b = Bench::new("unattended-wait");
    b.profile("---\nmodel: agy/claude-opus-5-6:high\nagents:\n  - {name: bugs, lenses: [bugs]}\n---\n");

    // 1. Mid-run wait: verify hits limit with Resets in 500ms once, waits, retries, succeeds
    let once = b.root.join("once-mid");
    let (code, rep, err) = b.review(
        "01",
        &["--on-limit", "auto", "--max-wait", "30s"],
        &[
            ("FAKE_AGY_LIMIT_MODEL", "claude"),
            ("FAKE_AGY_LIMIT_STAGE", "verify"),
            ("FAKE_AGY_RESET_IN", "500ms"),
            ("FAKE_AGY_LIMIT_ONCE_FILE", once.to_str().unwrap()),
        ],
    );
    assert_eq!(code, 1, "{err}");
    assert!(rep.get("warnings").is_none_or(|w| w.as_array().is_none_or(Vec::is_empty)), "{rep}");
    assert!(rep["findings"].as_array().unwrap().iter().all(|f| f["verdict"] == "confirmed"), "{rep}");
    assert!(err.contains("waiting ") && err.contains("for quota reset"), "{err}");

    // 2. Preflight wait: usage reports 100% resetting in 1s, waits, rechecks, succeeds
    b.round("02");
    let state = b.root.join("usage-state");
    let env = b.on_path(
        &["agy"],
        &[("FAKE_AGY_CLAUDE_5H", "100"), ("FAKE_AGY_RESET_OFFSET_SECS", "1"), ("FAKE_AGY_USAGE_STATE", state.to_str().unwrap())],
    );
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = b.cmd(&["--task", "pr-1", "--round", "02", "--profile", "focused", "--on-limit", "wait", "--max-wait", "30s"], &env_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("waiting ") && err.contains("for reset"), "{err}");

    // 3. Exceeding --max-wait fails fast and leaves the round unused
    b.round("03");
    let env_long = b.on_path(&["agy"], &[("FAKE_AGY_CLAUDE_5H", "100"), ("FAKE_AGY_RESET_OFFSET_SECS", "3600")]);
    let env_long_ref: Vec<(&str, &str)> = env_long.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = b.cmd(&["--task", "pr-1", "--round", "03", "--profile", "focused", "--on-limit", "wait", "--max-wait", "10s"], &env_long_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(out.stdout.is_empty());
    assert!(err.contains("exceeds --max-wait 10s") && err.contains("Round 03 is still unused"), "{err}");
    assert!(!b.root.join("repo/.revrs/tasks/pr-1/03/manifest.json").exists());

    // 4. SIGINT during preflight wait exits promptly with empty stdout and leaves the round unused
    use std::io::BufRead;
    let mut child = b
        .command(&["--task", "pr-1", "--round", "03", "--profile", "focused", "--on-limit", "wait", "--max-wait", "2h"], &env_long_ref)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let mut err_reader = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut err_buf = String::new();
    loop {
        let mut line = String::new();
        let n = err_reader.read_line(&mut line).unwrap();
        assert!(n > 0, "process exited before entering wait: {err_buf}");
        err_buf.push_str(&line);
        if line.contains("waiting ") {
            break;
        }
    }
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    std::io::Read::read_to_string(&mut err_reader, &mut err_buf).unwrap();
    let status = child.wait().unwrap();
    let mut out_buf = Vec::new();
    std::io::Read::read_to_end(&mut child.stdout.take().unwrap(), &mut out_buf).unwrap();
    assert_eq!((status.code(), out_buf.len()), (Some(2), 0), "{err_buf}");
    assert!(err_buf.contains("interrupt") && start.elapsed().as_secs() < 10, "{err_buf}");
    assert!(!b.root.join("repo/.revrs/tasks/pr-1/03/manifest.json").exists());

    // 5. Under --on-limit wait with two blocked runners, max reset time is checked immediately
    // (does not sleep for the shorter reset only to fail on the longer one)
    b.profile(
        "---\n\
         model: agy/claude-opus-5-6:high\n\
         agents:\n\
           - {name: a, lenses: [bugs], model: agy/claude-opus-5-6:high}\n\
           - {name: b, lenses: [bugs], model: agy/gemini-4-neon:high}\n\
         ---\n",
    );
    b.round("04");
    let env_mixed =
        b.on_path(&["agy"], &[("FAKE_AGY_CLAUDE_5H", "100"), ("FAKE_AGY_GEMINI_WEEK", "100"), ("FAKE_AGY_RESET_OFFSET_SECS", "2")]);
    let env_mixed_ref: Vec<(&str, &str)> = env_mixed.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let t = std::time::Instant::now();
    let out =
        b.cmd(&["--task", "pr-1", "--round", "04", "--profile", "focused", "--on-limit", "wait", "--max-wait", "10s"], &env_mixed_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("exceeds --max-wait 10s"), "{err}");
    assert!(t.elapsed() < std::time::Duration::from_secs(2), "must fail fast on longer weekly reset, not sleep for 2s 5h reset");
}

#[test]
fn quota_threshold_and_stderr_quota_group_summary() {
    let b = Bench::new("threshold-summary");
    b.profile(
        "---\n\
         model: agy/claude-opus-5-6:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
           - {name: quality, lenses: [quality], model: agy/gemini-4-neon:high}\n\
         ---\n",
    );
    let env_92 = b.on_path(&["agy"], &[("FAKE_AGY_CLAUDE_5H", "92"), ("FAKE_AGY_GEMINI_5H", "0")]);
    let env_ref: Vec<(&str, &str)> = env_92.iter().map(|(k, v)| (*k, v.as_str())).collect();

    // Default quota-threshold (90) catches 92% used before starting
    let out = b.cmd(&["check", "--profile", "focused"], &env_ref);
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((out.status.code(), &said["ready"]), (Some(2), &Value::Bool(false)), "{said}");
    assert!(said["executors"][0]["problem"].as_str().unwrap().contains("92% >= 90% threshold"), "{said}");

    // Raising --quota-threshold to 95 allows the 92% window
    let out = b.cmd(&["check", "--profile", "focused", "--quota-threshold", "95"], &env_ref);
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((out.status.code(), &said["ready"]), (Some(0), &Value::Bool(true)), "{said}");

    // With --on-limit auto at default threshold (90), 92% on Claude/GPT automatically reroutes to Gemini
    // and prints the quota-group breakdown on stderr (never stdout)
    b.round("01");
    let out = b.cmd(&["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "auto"], &env_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(serde_json::from_str::<Value>(&stdout).is_ok(), "stdout carries only the JSON report: {stdout}");
    assert!(!stdout.contains("quota groups:"), "summary must never go to stdout");
    assert!(err.contains("quota groups: agy/gemini (2 agents, 2 stages; 30% used)"), "{err}");
}

#[test]
fn profile_models_list_falls_back_in_order() {
    let b = Bench::new("models-chain");
    b.profile(
        "---\n\
         models:\n\
           - claude/opus:high\n\
           - agy/gemini-4-neon:high\n\
           - codex/gpt-6.2-sol:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
         ---\n",
    );
    // 1. claude exhausted -> falls back to 2nd entry (agy/gemini-4-neon:high)
    b.round("01");
    let env = b.on_path(&["claude", "agy", "codex"], &[("FAKE_CLAUDE_WEEK", "100"), ("FAKE_AGY_GEMINI_5H", "0")]);
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = b.cmd(&["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "auto"], &env_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["sources"]["agents"][0]["executor"], "agy");
    assert_eq!(rep["sources"]["agents"][0]["requested_model"], "gemini-4-neon");

    // 2. both claude AND agy/gemini exhausted -> falls back to 3rd entry (codex/gpt-6.2-sol:high)
    b.round("02");
    let env2 = b.on_path(&["claude", "agy", "codex"], &[("FAKE_CLAUDE_WEEK", "100"), ("FAKE_AGY_GEMINI_5H", "100")]);
    let env2_ref: Vec<(&str, &str)> = env2.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = b.cmd(&["--task", "pr-1", "--round", "02", "--profile", "focused", "--on-limit", "auto"], &env2_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    let rep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rep["sources"]["agents"][0]["executor"], "codex");
    assert_eq!(rep["sources"]["agents"][0]["requested_model"], "gpt-6.2-sol");
}

#[test]
fn a_sonnet_only_limit_leaves_opus_as_a_fallback() {
    let b = Bench::new("sonnet-only");
    b.profile(
        "---\n\
         models:\n\
           - codex/gpt-6.2-sol:high\n\
           - claude/sonnet:high\n\
           - claude/opus:high\n\
         agents:\n\
           - {name: bugs, lenses: [bugs]}\n\
         ---\n",
    );
    b.round("01");
    // codex runs out mid-run; the live check of claude then finds only the window of Sonnet used up
    let env = b.on_path(&["claude", "codex"], &[("FAKE_CODEX_FAIL", "1"), ("FAKE_CLAUDE_SONNET", "100")]);
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = b.cmd(&["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "fallback"], &env_ref);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("falling back to claude/opus:high"), "{err}");
    let models: Vec<Value> = b.calls().into_iter().filter(|c| c["bin"] == "claude").map(|c| c["args"].clone()).collect();
    assert!(!models.is_empty() && models.iter().all(|a| !a.to_string().contains("sonnet")), "{models:?}");
}

#[test]
fn limit_and_guard_do_not_burn_extra_invocations() {
    let profile = "---\n\
         models:\n\
           - claude/opus:high\n\
           - agy/gemini-4-neon:high\n\
           - codex/gpt-6.2-sol:high\n\
         agents:\n\
           - {name: bugs+intent, lenses: [bugs, intent]}\n\
           - {name: conventions+quality, lenses: [conventions, quality]}\n\
           - {name: docs+tests, lenses: [docs, tests]}\n\
         ---\n";
    let count_bin = |calls: &[Value], bin: &str| calls.iter().filter(|c| c["bin"] == bin).count();

    // A. Preflight limit (95% >= 90% threshold) on Claude: 0 Claude model invocations, all 3 agents start on agy/gemini
    {
        let b = Bench::new("burn-preflight");
        b.profile(profile);
        b.round("01");
        let env = b.on_path(&["claude", "agy", "codex"], &[("FAKE_CLAUDE_WEEK", "95"), ("FAKE_AGY_GEMINI_5H", "0")]);
        let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = b.cmd(&["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "auto"], &env_ref);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        let calls = b.calls();
        assert_eq!(count_bin(&calls, "claude"), 0, "preflight-limited claude must never be invoked: {calls:?}");
        assert!(count_bin(&calls, "agy") >= 3, "all 3 agents should run on agy: {calls:?}");
        assert_eq!(count_bin(&calls, "codex"), 0, "healthy agy must not spill into codex: {calls:?}");
    }

    // B. Mid-run 429 on leader Claude with 3 parallel agents: exactly 1 Claude call (leader only);
    // stagger gate keeps followers from piling onto the exhausted group, so they start directly on agy/gemini
    {
        let b = Bench::new("burn-midrun-leader");
        b.profile(profile);
        b.round("01");
        let env = b.on_path(&["claude", "agy", "codex"], &[("FAKE_CLAUDE_WEEK", "10"), ("FAKE_CLAUDE_LIMIT", "1")]);
        let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let out = b.cmd(&["--task", "pr-1", "--round", "01", "--profile", "focused", "--on-limit", "auto"], &env_ref);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{err}");
        let calls = b.calls();
        assert_eq!(count_bin(&calls, "claude"), 1, "only the leader may hit mid-run limited claude: {calls:?}");
        assert!(count_bin(&calls, "agy") >= 3, "all 3 agents should finish on agy: {calls:?}");
        assert_eq!(count_bin(&calls, "codex"), 0, "healthy agy must not spill into codex: {calls:?}");
    }

    // C. Every quota group hits mid-run 429 under --on-limit fallback: bounded calls, no retry storm. No source is left to report, so exit 2
    {
        let b = Bench::new("burn-all-limited");
        b.profile(profile);
        let (code, _, err) = b.review(
            "01",
            &["--no-check", "--no-dedupe", "--no-verify", "--on-limit", "fallback"],
            &[("FAKE_CLAUDE_LIMIT", "1"), ("FAKE_AGY_LIMIT_MODEL", "all"), ("FAKE_CODEX_FAIL", "1")],
        );
        assert_eq!(code, 2, "{err}");
        let calls = b.calls();
        assert_eq!(count_bin(&calls, "claude"), 1, "only leader hits claude before exhaustion is broadcast: {calls:?}");
        assert!(count_bin(&calls, "agy") <= 3, "at most 1 agy call per parallel agent: {calls:?}");
        assert!(count_bin(&calls, "codex") <= 3, "at most 1 codex call per parallel agent: {calls:?}");
    }

    // D. Simulated codeburn guard / non-rate-limit hard stop: at most 1 retry (2 calls total),
    // never burns fallback models (0 agy, 0 codex), ends with exit 2: no source is left to report
    {
        let b = Bench::new("burn-guard-stop");
        b.profile(
            "---\n\
             models:\n\
               - claude/opus:high\n\
               - agy/gemini-4-neon:high\n\
               - codex/gpt-6.2-sol:high\n\
             agents:\n\
               - {name: bugs, lenses: [bugs]}\n\
             ---\n",
        );
        let (code, _, err) =
            b.review("01", &["--no-check", "--no-dedupe", "--no-verify", "--on-limit", "auto"], &[("FAKE_CLAUDE_GUARD", "1")]);
        assert_eq!(code, 2, "{err}");
        let calls = b.calls();
        assert_eq!(count_bin(&calls, "claude"), 2, "non-rate-limit stop gets 1 initial + 1 retry only: {calls:?}");
        assert_eq!(count_bin(&calls, "agy"), 0, "guard stop must not spill onto agy fallback: {calls:?}");
        assert_eq!(count_bin(&calls, "codex"), 0, "guard stop must not spill onto codex fallback: {calls:?}");
    }
}
