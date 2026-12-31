//! The task-directory layout: names, validation, round scaffolding and enumeration.
//!
//! Every layout name is spelled here once; the archive, the pipeline and the CLI join paths from these.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// The mode of every directory revrs creates under the tasks root. A round holds the prompts it sent and
/// each agent's verbatim stream, which can quote any file the agent read: they are the user's alone.
const PRIVATE_DIR: u32 = 0o700;
/// The mode of every file revrs writes under the tasks root, for the same reason.
const PRIVATE_FILE: u32 = 0o600;

/// Creates `path` and any missing parent with `PRIVATE_DIR`. A directory that already exists keeps its mode.
pub fn private_dir_all(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new().recursive(true).mode(PRIVATE_DIR).create(path)
}

/// Options for a file under the tasks root: written by this user, read by this user.
pub fn private_file() -> fs::OpenOptions {
    let mut o = fs::OpenOptions::new();
    o.mode(PRIVATE_FILE);
    o
}

pub const INPUT_DIR: &str = "input";
pub const SCOPE_FILE: &str = "scope.md";
pub const GOAL_FILE: &str = "goal.md";
pub const PROFILE_FILE: &str = "profile.md";
pub const CONTEXT_DIR: &str = "context";
pub const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const PENDING_MANIFEST: &str = ".manifest.json.tmp";
pub const FINDINGS_FILE: &str = "findings.json";
pub const REPORT_FILE: &str = "report.md";
pub const META_FILE: &str = "task.md";
pub const EVENTS_FILE: &str = "events.jsonl";
pub const AGENTS_DIR: &str = "agents";
pub const AGENT_PROMPT_DIR: &str = "prompts/agents";
pub const STAGE_PROMPT_DIR: &str = "prompts/stages";
pub const PROFILE_SNAPSHOT_FILE: &str = "prompts/input-profile.md";
pub const FOUND_FILE: &str = "stages/1-found.json";
pub const DEDUPED_FILE: &str = "stages/2-deduped.json";
pub const VERIFIED_FILE: &str = "stages/3-verified.json";

const META_TEMPLATE: &str = "---
# every key is optional, and revrs only stores what is here: a branch or a base ref is reported back,
# never resolved and never fetched. Uncomment what applies.
#
# description: one line naming what this task reviews
# url: https://github.com/owner/repo/pull/123
# branch: feature/oauth
# base: 4ed3259
---
<!-- what this task covers, in prose. revrs reads the front matter above and never this. -->
";

/// `task.md` front matter. Stored and reported, never resolved: revrs runs no git command to check it.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Meta {
    pub description: String,
    pub url: String,
    pub branch: String,
    pub base: String,
}

pub fn load_meta(dir: &Path) -> Result<Meta, String> {
    let path = dir.join(META_FILE);
    let data = match fs::read_to_string(&path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Meta::default()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let (block, _) = crate::frontmatter::split(&data).map_err(|e| format!("parse {}: {e}", path.display()))?;
    if block.trim().is_empty() {
        return Ok(Meta::default());
    }
    let v: Option<Meta> = serde_yaml_ng::from_str(&block).map_err(|e| format!("parse {} front matter: {e}", path.display()))?;
    Ok(v.unwrap_or_default())
}

/// Older binaries could leave a nonempty prefix of the JSON after a failed write.
/// Keep unreadable manifests distinct from damaged ones.
pub(crate) fn read_manifest(round: &Path) -> Result<Option<serde_json::Value>, String> {
    let path = round.join(MANIFEST_FILE);
    if !has_marker(round)? {
        return Ok(None);
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    if !file.metadata().map_err(|e| format!("stat {}: {e}", path.display()))?.is_file() {
        return Ok(None);
    }
    match serde_json::from_reader::<_, serde_json::Value>(std::io::BufReader::new(file)) {
        Ok(record) => Ok(record.is_object().then_some(record)),
        Err(e) if e.is_io() => Err(format!("read {}: {e}", path.display())),
        Err(_) => Ok(None),
    }
}

fn has_marker(round: &Path) -> Result<bool, String> {
    let path = round.join(MANIFEST_FILE);
    match fs::symlink_metadata(&path) {
        Ok(m) => Ok(m.is_file() && m.len() > 0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
    }
}

pub fn has_run(round: &Path) -> bool {
    matches!(read_manifest(round), Ok(Some(_)))
}

/// Finished rounds in directory order.
pub fn rounds(task_dir: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for name in marked_rounds(task_dir)? {
        if read_manifest(&task_dir.join(&name))?.is_some() {
            names.push(name);
        }
    }
    Ok(names)
}

/// Include damaged records so that stats can report them in `skipped`.
pub(crate) fn marked_rounds(task_dir: &Path) -> Result<Vec<String>, String> {
    let rd = match fs::read_dir(task_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("read {}: {e}", task_dir.display())),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("read {}: {e}", task_dir.display()))?;
        if entry.path().is_dir() && has_marker(&entry.path())? {
            out.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    out.sort();
    Ok(out)
}

/// Task ids under the tasks root, sorted.
pub fn list(root: &Path) -> Result<Vec<String>, String> {
    let rd = match fs::read_dir(root) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => return Err(format!("read {}: {e}", root.display())),
    };
    let mut out: Vec<String> =
        rd.filter_map(Result::ok).filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    out.sort();
    Ok(out)
}

/// The single definition of what a caller-supplied name may be before it becomes one path component.
pub fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{what} is empty"));
    }
    if Path::new(name).is_absolute() {
        return Err(format!("{what} {name:?} is absolute"));
    }
    if name.contains('/') || name.contains('\\') {
        return Err(format!("{what} {name:?} contains a path separator"));
    }
    if name.contains("..") {
        return Err(format!("{what} {name:?} references a parent directory"));
    }
    if name.starts_with('.') {
        return Err(format!("{what} {name:?} starts with a dot"));
    }
    Ok(())
}

pub fn check_round_name(what: &str, name: &str) -> Result<(), String> {
    check_name(what, name)?;
    if name == META_FILE {
        return Err(format!("{what} {name:?} is reserved: the task directory keeps {META_FILE} beside its rounds"));
    }
    Ok(())
}

/// Re-checks containment on the resolved path, because a symlink defeats the lexical test.
pub fn check_contained(root: &Path, path: &Path) -> Result<(), String> {
    let real = fs::canonicalize(path).map_err(|e| format!("resolve {}: {e}", path.display()))?;
    let real_root = fs::canonicalize(root).map_err(|e| format!("resolve tasks directory {}: {e}", root.display()))?;
    if real == real_root || !real.starts_with(&real_root) {
        return Err(format!("{} escapes the tasks root {}", real.display(), real_root.display()));
    }
    Ok(())
}

/// Refuses a path that is a symlink or not a directory: revrs writes only a real directory it was handed.
pub fn check_real_dir(path: &Path) -> Result<(), String> {
    let m = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if m.file_type().is_symlink() {
        return Err(format!("{} is a symlink, and revrs writes only a real directory it was handed", path.display()));
    }
    if !m.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    Ok(())
}

/// What an unfinished claim left behind besides the caller's `input/` and the empty marker. A second
/// run over those would put two runs' artifacts under one manifest, so the round is refused.
pub fn check_reclaim(round: &Path) -> Result<(), String> {
    let mut left: Vec<String> = fs::read_dir(round)
        .map_err(|e| format!("read {}: {e}", round.display()))?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != INPUT_DIR && n != MANIFEST_FILE)
        .collect();
    left.sort();
    if left.is_empty() {
        return Ok(());
    }
    Err(format!(
        "round {} was claimed by a run that never came back and still holds what it wrote ({}): open a new \
         round instead — the {INPUT_DIR}/ you wrote copies across, and nothing here deletes it",
        round.display(),
        left.join(", ")
    ))
}

/// Every path a caller writes to, absolute, plus which of them this call created.
#[derive(Debug, Serialize)]
pub struct Paths {
    pub task_dir: PathBuf,
    pub task_file: PathBuf,
    pub round_dir: PathBuf,
    pub input_dir: PathBuf,
    pub scope: PathBuf,
    pub goal: PathBuf,
    pub profile: PathBuf,
    pub context: PathBuf,
    pub created: Vec<&'static str>,
}

/// Creates a task, a round and its `input/`. The one thing in revrs that creates any of the layout.
pub fn scaffold(tasks_dir: &Path, task: &str, run: &str) -> Result<Paths, String> {
    check_name("--task", task)?;
    check_round_name("--round", run)?;
    let root = std::path::absolute(tasks_dir).map_err(|e| format!("resolve tasks directory: {e}"))?;
    private_dir_all(&root).map_err(|e| format!("create {}: {e}", root.display()))?;

    let dir = root.join(task);
    let round = dir.join(run);
    let input = round.join(INPUT_DIR);
    let mut p = Paths {
        task_file: dir.join(META_FILE),
        scope: input.join(SCOPE_FILE),
        goal: input.join(GOAL_FILE),
        profile: input.join(PROFILE_FILE),
        context: input.join(CONTEXT_DIR),
        task_dir: dir.clone(),
        round_dir: round.clone(),
        input_dir: input.clone(),
        created: vec![],
    };

    if mkdir(&dir)? {
        p.created.push("task_dir");
    }
    check_real_dir(&dir)?;
    check_contained(&root, &dir)?;

    match fs::symlink_metadata(&p.task_file) {
        Ok(m) if m.file_type().is_symlink() || m.is_dir() => {
            return Err(format!("{} is not a regular file", p.task_file.display()));
        }
        Ok(_) => {}
        Err(_) => {
            let mut f = private_file()
                .write(true)
                .create_new(true)
                .open(&p.task_file)
                .map_err(|e| format!("create {}: {e}", p.task_file.display()))?;
            f.write_all(META_TEMPLATE.as_bytes()).map_err(|e| format!("write {}: {e}", p.task_file.display()))?;
            p.created.push("task_file");
        }
    }

    if mkdir(&round)? {
        p.created.push("round_dir");
    }
    check_real_dir(&round)?;
    if read_manifest(&round)?.is_some() {
        return Err(format!(
            "round {} has already run, {MANIFEST_FILE} is in place: a round that went badly is exactly the \
             one a later reflection agent reads, so it is never reused",
            round.display()
        ));
    }
    if round.join(MANIFEST_FILE).exists() {
        if fs::symlink_metadata(round.join(MANIFEST_FILE)).is_ok_and(|m| m.len() > 0) {
            return Err(format!("round {} has an incomplete manifest: open a new round instead", round.display()));
        }
        check_reclaim(&round)?;
    }
    if mkdir(&input)? {
        p.created.push("input_dir");
    }
    check_real_dir(&input)?;
    Ok(p)
}

fn mkdir(path: &Path) -> Result<bool, String> {
    match fs::DirBuilder::new().mode(PRIVATE_DIR).create(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("create {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(check_name("--task", "pr-123").is_ok());
        for bad in ["", "/abs", "a/b", "a\\b", "..", "a..b", ".hidden"] {
            assert!(check_name("--task", bad).is_err(), "{bad}");
        }
        assert!(check_round_name("--round", "task.md").is_err());
    }

    #[test]
    fn scaffold_and_rounds() {
        let tmp = std::env::temp_dir().join(format!("revrs-task-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let p = scaffold(&tmp, "pr-1", "01").unwrap();
        assert_eq!(p.created, vec!["task_dir", "task_file", "round_dir", "input_dir"]);
        assert!(p.scope.ends_with("pr-1/01/input/scope.md"));
        let again = scaffold(&tmp, "pr-1", "01").unwrap();
        assert!(again.created.is_empty());
        assert!(rounds(&p.task_dir).unwrap().is_empty());
        fs::write(p.round_dir.join(MANIFEST_FILE), "{}").unwrap();
        assert_eq!(rounds(&p.task_dir).unwrap(), vec!["01"]);
        assert!(scaffold(&tmp, "pr-1", "01").is_err());
        assert_eq!(load_meta(&p.task_dir).unwrap(), Meta::default());
        fs::write(&p.task_file, "---\nurl: https://x/1\nbranch: f\n---\n").unwrap();
        assert_eq!(load_meta(&p.task_dir).unwrap().branch, "f");
        let _ = fs::remove_dir_all(&tmp);
    }
}
