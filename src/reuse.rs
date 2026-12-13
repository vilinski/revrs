//! The caller hashes input contents. Check its inventory against filesystem metadata and
//! bind the find snapshot to the original configuration before accepting a quota retry.
use crate::{
    cli::{Cli, Knobs, ReviewContext},
    finding::Report,
    prompt::Set,
    task,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt, path::Path};

#[derive(Deserialize)]
struct Key {
    revision: String,
    files: BTreeMap<String, Entry>,
}
#[derive(Deserialize)]
struct Entry {
    sha256: String,
    stamp: [u64; 4],
}

fn inventory(root: &Path, dir: &Path, files: &mut BTreeMap<String, [u64; 4]>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let m = fs::symlink_metadata(&path)?;
        if m.is_dir() {
            inventory(root, &path, files)?;
        } else if m.is_file() {
            let name = path.strip_prefix(root).unwrap().to_str().ok_or(std::io::ErrorKind::InvalidData)?;
            files.insert(
                name.into(),
                [m.dev(), m.ino(), m.size(), (m.ctime() as u64).wrapping_mul(1_000_000_000).wrapping_add(m.ctime_nsec() as u64)],
            );
        } else {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

pub fn digest(data: &[u8]) -> String {
    Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

/// Include the resolved file identity so a PATH change or a replacement at the
/// same path invalidates the key. Wrappers and their dependencies remain trusted.
fn executable_identity(name: &str, workdir: &Path) -> Value {
    use std::os::unix::ffi::OsStrExt;
    let command = crate::exec::proc::binary(name);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let candidates = std::env::split_paths(&path).map(|dir| workdir.join(dir).join(&command));
    let direct = command.contains('/');
    let resolved = std::iter::once(workdir.join(&command)).filter(|_| direct).chain(candidates.filter(|_| !direct)).find_map(|file| {
        let meta = fs::metadata(&file).ok()?;
        if !meta.is_file() || meta.mode() & 0o111 == 0 {
            return None;
        }
        Some(json!([digest(file.as_os_str().as_bytes()), meta.dev(), meta.ino(), meta.size(), meta.ctime(), meta.ctime_nsec()]))
    });
    json!({"command":command,"file":resolved})
}

pub fn successful<'a>(rep: &'a Report, name: &str) -> Option<&'a crate::finding::SourceStat> {
    rep.sources.agents.iter().find(|a| a.name == name && !a.degraded)
}

pub fn identity(cli: &Cli, rc: &ReviewContext, knobs: &Knobs, set: &Set, narrate: bool) -> Result<Option<Value>, String> {
    let Some(path) = &cli.review_key else { return Ok(None) };
    if rc.profile_source.is_some() {
        return Err("copy the project profile into input/profile.md before generating the review key".into());
    }
    let key: Key = serde_json::from_slice(&fs::read(path).map_err(|e| format!("read review key: {e}"))?)
        .map_err(|e| format!("invalid review key: {e}"))?;
    let hex = |s: &str| s.bytes().all(|c| c.is_ascii_hexdigit());
    if !matches!(key.revision.len(), 40 | 64) || !hex(&key.revision) {
        return Err("review key requires a full commit ID".into());
    }
    let input = rc.scope.parent().unwrap();
    task::check_real_dir(input)?;
    let mut stamps = BTreeMap::new();
    inventory(input, input, &mut stamps).map_err(|e| format!("review input inventory: {e}"))?;
    if stamps.len() != key.files.len()
        || key.files.iter().any(|(name, e)| stamps.get(name) != Some(&e.stamp) || e.sha256.len() != 64 || !hex(&e.sha256))
    {
        return Err("stale or invalid review key".into());
    }
    let hashes: BTreeMap<_, _> = key.files.into_iter().map(|(name, e)| (name, e.sha256)).collect();
    let workdir = rc.workdir.to_str().ok_or("a keyed review requires a UTF-8 work directory")?;
    let binaries: BTreeMap<_, _> =
        crate::prompt::EXECUTORS.into_iter().map(|name| (name, executable_identity(name, &rc.workdir))).collect();
    Ok(Some(json!({
        "executors":binaries,
        "revision":key.revision,"inputs":hashes,"version":env!("CARGO_PKG_VERSION"),
        "workdir":workdir,"has_context":rc.context.is_some(),"prompts":set.provenance(),"knobs":knobs.report(),
        "lenses":cli.lenses,"narrate":narrate,"preserve_api_key":cli.preserve_api_key,
        "retry_delay":cli.retry_delay,"min_confidence":cli.min_confidence,
        "no_verify":cli.no_verify,"no_dedupe":cli.no_dedupe,
    })))
}

pub fn load(cli: &Cli, rc: &ReviewContext, key: &Option<Value>) -> Result<Option<Report>, String> {
    let Some(name) = &cli.reuse_find else { return Ok(None) };
    task::check_round_name("--reuse-find", name)?;
    if cli.only.iter().all(|s| s.trim().is_empty()) || cli.no_verify || cli.no_dedupe {
        return Err("--reuse-find requires --only and enabled dedupe and verify".into());
    }
    let dir = rc.task_dir.join(name);
    task::check_real_dir(&dir)?;
    let read = |file: &str| {
        let path = dir.join(file);
        task::check_contained(&dir, &path)?;
        fs::read(path).map_err(|e| format!("read {file}: {e}"))
    };
    let manifest: Value = serde_json::from_slice(&read(task::MANIFEST_FILE)?).map_err(|e| format!("unfinished source round: {e}"))?;
    if manifest["task"] != cli.task.as_deref().unwrap_or_default()
        || manifest["round"] != *name
        || key.as_ref() != manifest.get("review_key")
        || key.is_none()
    {
        return Err("reuse refused: different task, revision, inputs or settings".into());
    }
    let bytes = read(task::FOUND_FILE)?;
    if manifest["find_sha256"] != digest(&bytes) {
        return Err("invalid find snapshot".into());
    }
    let mut rep: Report = serde_json::from_slice(&bytes).map_err(|e| format!("decode find snapshot: {e}"))?;
    if rep.sources.degraded.is_empty()
        || rep.sources.agents.iter().filter(|a| a.degraded).any(|a| !a.reason.starts_with(&format!("agent {} rate limited:", a.name)))
    {
        return Err("reuse requires a round degraded only by quota limits".into());
    }
    for a in &mut rep.sources.agents {
        if !a.degraded {
            if a.reused_from.is_empty() {
                a.reused_from = name.clone()
            }
            a.cost = crate::finding::Cost { known_usd: Some(0.0), unknown: 0 };
            a.duration_ms = 0;
            a.tokens = 0;
            a.usage = Default::default();
        }
    }
    Ok(Some(rep))
}
