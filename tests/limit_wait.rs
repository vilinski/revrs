//! Agents of one built review that wait for the same usage limit. The stand-in CLI is a script of each
//! test, because it has to answer by the order of the calls.

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

/// What every script starts with. `call` counts the calls of one name over the whole review.
const HEAD: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

sys.stdin.read()
root = os.path.dirname(os.path.abspath(__file__))
model = sys.argv[sys.argv.index("--model") + 1]

def call(name):
    n = 1
    while True:
        try:
            os.mkdir(f"{root}/call-{name}-{n}")
            return n
        except FileExistsError:
            n += 1

def answer(code, result):
    print(json.dumps({"event": "result", "result": result}))
    sys.exit(code)

def refuse(reset):
    answer(3, {"status": "ERROR", "error": f"5-hour third-party usage limit reached. Resets in {reset}.", "structured_output": None})

def deliver():
    answer(0, {"status": "SUCCESS", "structured_output": {"findings": []}})

"#;

struct Outcome {
    code: Option<i32>,
    report: Value,
    err: String,
    calls: usize,
}

/// Reviews with `agents` (the front matter of a profile) and an `agy` that runs `script`.
fn review(name: &str, agents: &str, script: &str, args: &[&str]) -> Outcome {
    let root = std::env::temp_dir().join(format!("revrs-limit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("repo")).unwrap();
    std::fs::create_dir_all(root.join("cfg/profiles")).unwrap();
    std::fs::write(root.join("cfg/profiles/focused.md"), format!("---\n{agents}---\n")).unwrap();
    let agy = root.join("agy");
    std::fs::write(&agy, format!("{HEAD}{script}")).unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let revrs = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_revrs"));
        cmd.current_dir(root.join("repo")).arg("--config-dir").arg(root.join("cfg")).args(args).env("REVRS_AGY_BIN", &agy);
        // no other CLI may stand in, least of all a real one
        for other in ["REVRS_CLAUDE_BIN", "REVRS_CODEX_BIN", "REVRS_OPENCODE_BIN"] {
            cmd.env(other, "/usr/bin/false");
        }
        cmd.output().unwrap()
    };

    let new = revrs(&["new", "--task", "t", "--round", "01"]);
    let paths: Value = serde_json::from_slice(&new.stdout).unwrap();
    std::fs::write(paths["scope"].as_str().unwrap(), "Review the working tree.\n").unwrap();
    let mut all = "--task t --round 01 --profile focused --only agy --no-check --no-dedupe --no-verify".split(' ').collect::<Vec<_>>();
    all.extend(args);
    let out = revrs(&all);
    let calls = std::fs::read_dir(&root).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("call-"));
    let calls = calls.count();
    let _ = std::fs::remove_dir_all(&root);
    Outcome {
        code: out.status.code(),
        report: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        err: String::from_utf8_lossy(&out.stderr).into_owned(),
        calls,
    }
}

/// The first call learns that the limit resets soon, the second that it resets later.
#[test]
fn an_agent_that_waited_does_not_start_while_a_later_reset_is_known() {
    let script = r#"
n = call("any")
if n == 1:
    refuse("3s")
if n == 2:
    with open(f"{root}/free-at", "w") as f:
        f.write(str(time.time() + 6))
    refuse("6s")
if time.time() < float(open(f"{root}/free-at").read()):
    refuse("1s")
deliver()
"#;
    let agents = "model: agy/claude-opus-5-6:high\nagents:\n  - {name: bugs, lenses: [bugs]}\n  - {name: tests, lenses: [tests]}\n";
    let out = review("later", agents, script, &["--on-limit", "wait", "--max-wait", "60s"]);
    assert_eq!(out.code, Some(0), "{}", out.err);
    assert_eq!(out.calls, 4, "one refused and one accepted call for each agent\n{}", out.err);
}

/// Two agents start on claude, end up on different runners and wait for gemini, whose limit resets first. One gets the only slot, starts there and learns
/// of a reset beyond the budget, so the other gives up without a start on gemini.
#[test]
fn an_agent_that_gives_up_after_a_wait_is_reported_on_the_model_it_ran_on() {
    let script = r#"
if "gemini" in model:
    refuse("3s" if call("gemini") == 1 else "60s")
if "other" in model and call("other") == 1:
    deliver()
call("refused")
refuse("60s")
"#;
    let agents = "models:\n  - agy/claude-opus-5-6:high\n  - agy/gemini-4-neon:high\n  - agy/other-1:high\nagents:\n  \
                  - {name: docs, lenses: [docs], model: agy/other-1:high}\n  \
                  - {name: bugs, lenses: [bugs]}\n  - {name: tests, lenses: [tests]}\n";
    let out = review("reported", agents, script, &["--on-limit", "auto", "--max-wait", "10s", "--max-parallel", "1"]);
    let agents = out.report["sources"]["agents"].as_array().unwrap_or_else(|| panic!("{}", out.err));
    let on_gemini = agents.iter().filter(|a| a["requested_model"].as_str().unwrap_or_default().contains("gemini")).count();
    assert!(out.err.contains("exceeds --max-wait"), "{}", out.err);
    assert_eq!(on_gemini, 1, "{agents:?}\n{}", out.err);
}
