//! One round's artifacts, written beside the caller's `input/`, plus what is read back out of finished
//! rounds: the prior-round inventory, the corpus stats and the task removal.

use crate::task;
use serde::Serialize;
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// A claimed round. The marker (`manifest.json`) is created empty and held under an exclusive lock for
/// the whole run; a locked, complete manifest replaces the empty claim as the last step.
pub struct Archive {
    dir: PathBuf,
    _claim: File,
    published: Mutex<Option<File>>,
}

impl Archive {
    pub fn new(tasks_dir: &Path, task: &str, run: &str) -> Result<Self, String> {
        task::check_name("--task", task)?;
        task::check_round_name("--round", run)?;
        let root = std::path::absolute(tasks_dir).map_err(|e| format!("resolve tasks directory: {e}"))?;
        let dir = root.join(task).join(run);
        if !dir.exists() {
            return Err(format!(
                "round directory {} is not there: it holds this round's {}/, so create it with `revrs new`",
                dir.display(),
                task::INPUT_DIR
            ));
        }
        task::check_real_dir(&dir)?;
        task::check_contained(&root, &dir)?;
        let input = dir.join(task::INPUT_DIR);
        if !input.exists() {
            return Err(format!("{} is not there, and it is what carries this round's review context", input.display()));
        }
        task::check_real_dir(&input)?;
        let marker = Self::claim(&dir)?;
        Ok(Self { dir, _claim: marker, published: Mutex::new(None) })
    }

    fn claim(dir: &Path) -> Result<File, String> {
        let path = dir.join(task::MANIFEST_FILE);
        match task::private_file().write(true).create_new(true).open(&path) {
            Ok(f) => lock_claim(f, dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => reclaim(dir),
            Err(e) => Err(format!("create {}: {e}", path.display())),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Opens one artifact for writing, creating its parent directories. `name` is relative and may
    /// carry a separator, but may not leave the round.
    pub fn writer(&self, name: &str) -> Result<File, String> {
        let rel = Path::new(name);
        if name.is_empty() || rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(format!("artifact {name:?} escapes the round directory"));
        }
        if rel == Path::new(task::MANIFEST_FILE) || rel == Path::new(task::PENDING_MANIFEST) {
            return Err(format!("artifact {name} is reserved for manifest publication"));
        }
        let path = self.dir.join(rel);
        if let Some(parent) = path.parent() {
            task::private_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        task::private_file().write(true).create(true).truncate(true).open(&path).map_err(|e| format!("open {}: {e}", path.display()))
    }

    pub fn write(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if name == task::MANIFEST_FILE {
            return self.publish(|file| file.write_all(data));
        }
        let mut f = self.writer(name)?;
        f.write_all(data).and_then(|_| f.flush()).map_err(|e| format!("write {name}: {e}"))
    }

    /// Keep both inodes locked across the rename so cleanup cannot remove a live round.
    fn publish(&self, write: impl FnOnce(&mut File) -> std::io::Result<()>) -> Result<(), String> {
        let mut published = self.published.lock().unwrap();
        if published.is_some() {
            return Err(format!("round {} has already run", self.dir.display()));
        }
        let pending = self.dir.join(task::PENDING_MANIFEST);
        let mut file =
            task::private_file().write(true).create_new(true).open(&pending).map_err(|e| format!("create {}: {e}", pending.display()))?;
        let result = (|| {
            hold(&file, &self.dir)?;
            write(&mut file).and_then(|_| file.sync_all()).map_err(|e| format!("write {}: {e}", task::MANIFEST_FILE))?;
            fs::rename(&pending, self.dir.join(task::MANIFEST_FILE)).map_err(|e| format!("publish {}: {e}", task::MANIFEST_FILE))?;
            *published = Some(file);
            Ok(())
        })();
        if result.is_err() {
            // Preserve the publication error even if cleanup also fails.
            let _ = fs::remove_file(pending);
        }
        result
    }
}

/// Why the round in `dir` cannot be claimed now. It claims nothing, so a run that stops before its claim
/// can ask.
pub fn free(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir.join(task::MANIFEST_FILE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        _ => reclaim(dir).map(drop),
    }
}

/// Holds a round whose marker exists, when the run that made the marker ended before it wrote anything.
fn reclaim(dir: &Path) -> Result<File, String> {
    let path = dir.join(task::MANIFEST_FILE);
    let m = fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !m.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if m.len() > 0 && task::read_manifest(dir)?.is_none() {
        return Err(format!("round {} has an incomplete manifest: open a new round instead", dir.display()));
    }
    if m.len() > 0 {
        return Err(format!("round {} has already run, {} is in place: open a new round instead", dir.display(), task::MANIFEST_FILE));
    }
    let f = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    lock_claim(f, dir)
}

/// A competing run may have completed between creation or open and the lock.
fn lock_claim(f: File, dir: &Path) -> Result<File, String> {
    hold(&f, dir)?;
    let path = dir.join(task::MANIFEST_FILE);
    let current = fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let held = f.metadata().map_err(|e| format!("stat claim {}: {e}", path.display()))?;
    if !current.is_file() || current.len() != 0 || (current.dev(), current.ino()) != (held.dev(), held.ino()) {
        return Err(format!("round {} changed before locking: open a new round instead", dir.display()));
    }
    task::check_reclaim(dir)?;
    Ok(f)
}

/// Takes the exclusive lock the kernel drops when the holder dies, so a live run is distinguishable
/// from a killed one.
fn hold(f: &File, dir: &Path) -> Result<(), String> {
    if try_lock(f) {
        return Ok(());
    }
    Err(format!(
        "round {} is being written by a run holding it: two runs sharing a round truncate each other's \
         artifacts, so open a new round instead",
        dir.display()
    ))
}

fn try_lock(f: &File) -> bool {
    // SAFETY: flock on a descriptor this process owns; no memory is involved.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// One prior round as the inventory and the round-to-round comparison read it.
pub struct PriorRound {
    pub name: String,
    pub started: Option<chrono::DateTime<chrono::Utc>>,
    pub mtime: std::time::SystemTime,
    pub report: Option<Value>,
    manifest: Value,
}

fn read_json(path: PathBuf) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn start_time(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let at = chrono::DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
    (at.timestamp() > 0).then(|| at.with_timezone(&chrono::Utc))
}

/// Every finished round of a task, oldest first.
pub fn prior_rounds(task_dir: &Path) -> Result<Vec<PriorRound>, String> {
    load_rounds(task_dir, |_, _| {})
}

fn load_rounds(task_dir: &Path, mut damaged: impl FnMut(&str, &str)) -> Result<Vec<PriorRound>, String> {
    let mut out = Vec::new();
    for name in task::round_dirs(task_dir)? {
        let dir = task_dir.join(&name);
        let manifest = match task::read_manifest(&dir) {
            Ok(Some(record)) => record,
            Ok(None) => {
                if task::has_marker(&dir).unwrap_or(false) {
                    damaged(&name, "manifest does not decode");
                }
                continue;
            }
            Err(error) => {
                damaged(&name, &error);
                continue;
            }
        };
        let mtime = fs::metadata(&dir).and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        let report = read_json(dir.join(task::FINDINGS_FILE));
        let started = report.as_ref().and_then(|r| start_time(&r["stats"]["started_at"]));
        let started = started.or_else(|| start_time(&manifest["started_at"]));
        out.push(PriorRound { name, started, mtime, report, manifest });
    }
    out.sort_by_key(|r| r.started.map(std::time::SystemTime::from).unwrap_or(r.mtime));
    Ok(out)
}

/// The prior-round inventory injected into every prompt: the task directory plus one generated line per
/// round. Counts only, never findings text, so nothing here anchors a reviewer on a prior conclusion.
pub fn history(task_dir: &Path, rounds: &[PriorRound]) -> String {
    if rounds.is_empty() {
        return String::new();
    }
    let rows: Vec<[String; 4]> = rounds
        .iter()
        .map(|r| {
            let at = r.started.map(|t| t.format("%Y-%m-%dT%H:%MZ").to_string()).unwrap_or_else(|| "unknown".into());
            let (counts, sources) = match &r.report {
                None => ("counts unknown".to_string(), "sources unknown".to_string()),
                Some(rep) => {
                    let list = rep.get("findings").and_then(Value::as_array).cloned().unwrap_or_default();
                    let n = |sev: &str| list.iter().filter(|f| f.get("severity").and_then(Value::as_str) == Some(sev)).count();
                    let counts =
                        format!("{} findings ({} critical, {} major, {} minor)", list.len(), n("critical"), n("major"), n("minor"));
                    let num = |p: &str| rep.pointer(p).and_then(Value::as_i64).unwrap_or(0);
                    let mut src = format!("sources {}/{}", num("/sources/reported"), num("/sources/expected"));
                    let degraded: Vec<&str> = rep
                        .pointer("/sources/degraded")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if !degraded.is_empty() {
                        src += &format!(", {} degraded", degraded.join(", "));
                    }
                    (counts, src)
                }
            };
            [r.name.clone(), at, counts, sources]
        })
        .collect();
    let width = |i: usize| rows.iter().map(|r| r[i].len()).max().unwrap_or(0);
    let (w0, w1, w2) = (width(0), width(1), width(2));
    let mut out = vec![format!("Prior rounds for this task: {}/", task_dir.display())];
    for r in &rows {
        out.push(format!("  {:<w0$}  {:<w1$}  {:<w2$}  {}", r[0], r[1], r[2], r[3]));
    }
    out.join("\n")
}

#[derive(Serialize)]
pub struct CleanupResult {
    pub tasks_dir: PathBuf,
    pub removed: Vec<Removal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_mb_after: Option<f64>,
}

#[derive(Serialize)]
pub struct Removal {
    pub id: String,
    pub rounds: usize,
    pub size_mb: f64,
}

/// Removes one task and everything under it. Refuses a task any
/// round of which is claimed by a live run. That is a check and not a guarantee: the lock is released as
/// the check moves on.
pub fn cleanup(tasks_dir: &Path, id: &str) -> Result<CleanupResult, String> {
    task::check_name("--task", id)?;
    let root = std::path::absolute(tasks_dir).map_err(|e| format!("resolve tasks directory: {e}"))?;
    let dir = root.join(id);
    task::check_real_dir(&dir)?;
    task::check_contained(&root, &dir)?;
    let mut rounds = 0;
    for entry in fs::read_dir(&dir).map_err(|e| format!("read {}: {e}", dir.display()))?.filter_map(Result::ok) {
        let marker = entry.path().join(task::MANIFEST_FILE);
        if !entry.path().is_dir() {
            continue;
        }
        rounds += 1;
        match OpenOptions::new().write(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&marker) {
            Ok(f) if !try_lock(&f) => return Err(format!("task {id} has a live run in {}, not removed", entry.path().display())),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("check lock {}: {e}", marker.display())),
        }
    }
    let size_mb = dir_size(&dir) as f64 / (1024.0 * 1024.0);
    fs::remove_dir_all(&dir).map_err(|e| format!("remove {}: {e} (part of the task may be left behind)", dir.display()))?;
    Ok(CleanupResult {
        removed: vec![Removal { id: id.to_string(), rounds, size_mb: (size_mb * 100.0).round() / 100.0 }],
        total_mb_after: Some((dir_size(&root) as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0),
        tasks_dir: root,
    })
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    rd.filter_map(Result::ok)
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

fn total_usd(manifest: &Value) -> Option<f64> {
    let cost = manifest.get("cost")?;
    if cost["unknown"] != 0 {
        return None;
    }
    cost["known_usd"].as_f64()
}

fn spending_delta(previous: &Value, current: &Value) -> Value {
    let delta = |key: &str| current[key].as_i64()?.checked_sub(previous[key].as_i64()?);
    json!({
        "duration_ms":delta("duration_ms"),
        "tokens":delta("tokens"),
        "usd":total_usd(current).zip(total_usd(previous)).map(|(a,b)|a-b)
    })
}

fn comparison(previous: &Value, current: &Value) -> Value {
    let mut changes = spending_delta(previous, current);
    changes["round"] = previous["round"].clone();
    for path in ["/kept", "/quality/confirmed", "/quality/refined", "/quality/unverified", "/flow/rejected", "/missing_agents"] {
        let delta = current
            .pointer(path)
            .and_then(Value::as_i64)
            .zip(previous.pointer(path).and_then(Value::as_i64))
            .and_then(|(a, b)| a.checked_sub(b));
        changes[path.rsplit('/').next().unwrap()] = json!(delta);
    }
    for key in ["agents", "stages"] {
        if let (Some(old), Some(new)) = (previous[key].as_array(), current[key].as_array()) {
            let mut rows = serde_json::Map::new();
            for entry in new {
                let Some(name) = entry["name"].as_str() else { continue };
                if let Some(before) = old.iter().find(|row| row["name"] == name) {
                    rows.insert(name.to_string(), spending_delta(before, entry));
                }
            }
            changes[key] = Value::Object(rows);
        }
    }
    changes
}

/// Arithmetic over the archive: per task and round, what each agent and stage spent and what survived
/// each stage. Survivors come from the per-stage snapshots, never from the `--min-confidence`-filtered
/// `findings.json`. A round whose artifacts will not decode is named in `skipped` rather than dropped
/// without a word.
pub fn stats(tasks_dir: &Path, only: Option<&str>) -> Result<Value, String> {
    let root = std::path::absolute(tasks_dir).map_err(|e| format!("resolve tasks directory: {e}"))?;
    let (mut tasks, mut skipped) = (Vec::new(), Vec::new());
    let mut agents: serde_json::Map<String, Value> = Default::default();
    let count = |v: &Option<Value>, key: &str| -> Value {
        v.as_ref().and_then(|v| v.get(key)).and_then(Value::as_array).map(|a| a.len().into()).unwrap_or(Value::Null)
    };
    for id in task::list(&root)? {
        if only.is_some_and(|o| o != id) {
            continue;
        }
        let dir = root.join(&id);
        let mut rounds = Vec::new();
        for prior in load_rounds(&dir, |name, reason| skipped.push(format!("{id}/{name}: {reason}")))? {
            let name = prior.name;
            let rd = dir.join(&name);
            let manifest = prior.manifest;
            let (found, synth, verified) =
                (read_json(rd.join(task::FOUND_FILE)), read_json(rd.join(task::DEDUPED_FILE)), read_json(rd.join(task::VERIFIED_FILE)));
            let retries = fs::read_to_string(rd.join(task::EVENTS_FILE))
                .ok()
                .map(|s| s.lines().filter(|l| l.contains("\"kind\":\"agent_retried\"")).count());
            for a in manifest.get("agents").and_then(Value::as_array).into_iter().flatten() {
                if a.get("reused_from").is_some() {
                    continue;
                }
                let name = a.get("name").and_then(Value::as_str).unwrap_or("?").to_string();
                let slot = agents.entry(name).or_insert_with(|| serde_json::json!({"rounds":0,"tokens":0,"raised":0,"degraded":0}));
                for (key, add) in [
                    ("rounds", 1),
                    ("tokens", a.get("tokens").and_then(Value::as_i64).unwrap_or(0)),
                    ("raised", a.get("raised").and_then(Value::as_i64).unwrap_or(0)),
                    ("degraded", a.get("degraded").and_then(Value::as_bool).unwrap_or(false) as i64),
                ] {
                    slot[key] = (slot[key].as_i64().unwrap_or(0) + add).into();
                }
            }
            // A missing expected stage means unknown. Do not silently substitute an earlier stage.
            let disabled = |name: &str| manifest.pointer(name).and_then(Value::as_bool) == Some(true);
            let no_verify = disabled("/options/no_verify");
            let final_stage = if !no_verify {
                verified.as_ref()
            } else if !disabled("/options/no_dedupe") {
                synth.as_ref()
            } else {
                found.as_ref()
            };
            let rows = final_stage.and_then(|v| v.get("findings")).and_then(Value::as_array);
            let kept = rows.map(|fs| fs.iter().filter(|f| !matches!(f["kind"].as_str(), Some("question" | "pre_existing"))).count());
            let verdict = |kind: &str| rows.map(|fs| fs.iter().filter(|f| f["verdict"] == kind).count());
            let unverified = if no_verify { kept } else { verdict("unverified") };
            let usd = total_usd(&manifest);
            let divisor = kept.filter(|n| *n > 0);
            let price = usd.zip(divisor).map(|(t, n)| t / n as f64);
            let missing = manifest["degraded"].as_array().map(Vec::len);
            let recurring = prior
                .report
                .as_ref()
                .and_then(|r| r["findings"].as_array())
                .map(|fs| fs.iter().filter(|f| f["status"] == "recurring").count());
            let per_kept = manifest["tokens"].as_u64().zip(divisor).map(|(t, n)| t / n as u64);
            let mut row = json!({
                "agents":manifest.get("agents"),
                "cost":manifest.get("cost"),
                "total_usd":usd,
                "usd_per_kept_finding":price,
                "kept":kept,
                "quality":{"confirmed":verdict("confirmed"),"refined":verdict("refined"),"unverified":unverified,
                    "recurring_in_report":recurring,"gone_from_report":prior.report.as_ref().map(|r|r["gone"].as_array().map_or(0,Vec::len))},
                "missing_agents":missing,
                "round": name,
                "profile": manifest.get("profile"),
                "duration_ms": manifest.get("duration_ms"),
                "tokens": manifest.get("tokens"),
                "stages": manifest.get("stages"),
                "degraded": manifest.get("degraded"),
                "retries": retries,
                "tokens_per_kept_finding": per_kept,
                "flow": {
                    "found": count(&found, "findings"),
                    "deduped": count(&synth, "findings"),
                    "verified": count(&verified, "findings"),
                    "rejected": count(&verified, "rejected"),
                    "immaterial": count(&verified, "immaterial"),
                },
            });
            if let Some(previous) = rounds.last() {
                row["change_from_previous"] = comparison(previous, &row);
            }
            rounds.push(row);
        }
        tasks.push(serde_json::json!({"id": id, "rounds": rounds}));
    }
    Ok(serde_json::json!({"tasks_dir": root, "tasks": tasks, "agents": agents, "skipped": skipped}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first success of `f` within two seconds. A sibling test that forks holds a copy of every
    /// descriptor until its child execs, a dropped claim's included, so a released lock can outlive its
    /// drop by a moment; a test that reclaims one waits that out rather than read it as a live run.
    fn eventually<T>(f: impl Fn() -> Result<T, String>) -> T {
        for _ in 0..200 {
            if let Ok(v) = f() {
                return v;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        f().unwrap()
    }

    #[test]
    fn short_write_keeps_the_claim_empty_and_publication_keeps_the_lock() {
        let tmp = std::env::temp_dir().join(format!("revrs-publish-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let paths = task::scaffold(&tmp, "t", "r").unwrap();
        let archive = Archive::new(&tmp, "t", "r").unwrap();
        let marker = paths.round_dir.join(task::MANIFEST_FILE);
        let pending = paths.round_dir.join(task::PENDING_MANIFEST);
        let err = archive
            .publish(|file| {
                file.write_all(b"{")?;
                assert_eq!(fs::metadata(&marker)?.len(), 0);
                Err(std::io::Error::from_raw_os_error(libc::ENOSPC))
            })
            .unwrap_err();
        assert!(err.contains(task::MANIFEST_FILE));
        assert_eq!(fs::metadata(&marker).unwrap().len(), 0);
        assert!(!pending.exists());
        assert!(task::rounds(&paths.task_dir).unwrap().is_empty());
        assert!(cleanup(&tmp, "t").is_err());

        fs::write(&pending, "existing").unwrap();
        assert!(archive.write(task::MANIFEST_FILE, b"{}").is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"existing");
        fs::remove_file(&pending).unwrap();
        let old_claim = OpenOptions::new().write(true).open(&marker).unwrap();
        archive.write(task::MANIFEST_FILE, b"{}").unwrap();
        assert!(!try_lock(&old_claim), "cleanup may have opened the claim before publication");
        assert!(archive.write(task::MANIFEST_FILE, b"wrong").is_err());
        assert_eq!(fs::read(marker).unwrap(), b"{}");
        assert!(!pending.exists());
        assert!(cleanup(&tmp, "t").is_err());
        drop(archive);
        eventually(|| if try_lock(&old_claim) { Ok(()) } else { Err("claim still locked".into()) });
        assert!(lock_claim(old_claim, &paths.round_dir).is_err());
        eventually(|| cleanup(&tmp, "t"));
        fs::remove_dir(tmp).unwrap();
    }

    #[test]
    fn claim_reclaim_and_refuse() {
        let tmp = std::env::temp_dir().join(format!("revrs-arc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        assert!(Archive::new(&tmp, "t", "r").is_err(), "a round nobody created is an error, never a mkdir");
        task::scaffold(&tmp, "t", "r").unwrap();
        {
            let a = Archive::new(&tmp, "t", "r").unwrap();
            assert!(Archive::new(&tmp, "t", "r").is_err(), "a live claim is refused");
            assert!(a.writer("../x").is_err());
            assert!(a.writer("/abs").is_err());
        }
        // the claim was dropped with nothing written: an otherwise empty round is re-claimable
        {
            let a = eventually(|| Archive::new(&tmp, "t", "r"));
            a.write("stages/1-found.json", b"{}").unwrap();
        }
        assert!(Archive::new(&tmp, "t", "r").is_err(), "leftovers under an empty marker refuse the round");
        fs::write(tmp.join("t/r").join(task::MANIFEST_FILE), "{}").unwrap();
        assert!(Archive::new(&tmp, "t", "r").err().unwrap().contains("already run"));
        let res = eventually(|| cleanup(&tmp, "t"));
        assert_eq!(res.removed[0].rounds, 1);
        assert!(!tmp.join("t").exists());
        let _ = fs::remove_dir_all(&tmp);
    }
}
