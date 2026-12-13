//! Run a trusted, immutable offline reviewer. The patch is data on stdin.
//! No path from the patch becomes a host argument or a filesystem lookup.
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Deserialize, Serialize)]
pub struct Finding {
    patch_line: std::num::NonZeroUsize,
    description: String,
}

fn docker() -> Command {
    let mut docker = Command::new("docker");
    docker.current_dir("/").env_clear().env("PATH", "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin").env("HOME", "/nonexistent").args([
        "--config",
        "/nonexistent",
        "--host",
        "unix:///var/run/docker.sock",
    ]);
    docker
}

// Bound the host client too. The in-container timer cannot cover a stalled daemon.
fn invoke(command: &mut Command, input: &[u8], limit: Duration) -> Result<Vec<u8>, String> {
    const MAX: u64 = 4 * 1024 * 1024;
    let mut child = command
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start offline client: {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let reader = scope.spawn(move || {
            let mut data = Vec::new();
            stdout.by_ref().take(MAX + 1).read_to_end(&mut data)?;
            std::io::copy(&mut stdout, &mut std::io::sink())?;
            Ok::<_, std::io::Error>(data)
        });
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(25)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("offline client timed out or failed to wait".into());
                }
            }
        };
        let data = reader.join().unwrap().map_err(|_| "cannot read offline response")?;
        if !status.success() || writer.join().unwrap().is_err() || data.len() as u64 > MAX {
            return Err(format!("offline client failed or exceeded its output limit ({status})"));
        }
        Ok(data)
    })
}

fn check_image(image: &str) -> Result<(), String> {
    let hex = image.strip_prefix("sha256:").unwrap_or_default();
    if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        return Err("offline review requires a full local sha256: image ID".into());
    }
    // VOLUME creates mounts even without a single -v flag. Check the exact ID before sending data.
    let info = invoke(docker().args(["image", "inspect", image]), &[], Duration::from_secs(15))?;
    let [metadata]: [serde_json::Value; 1] = serde_json::from_slice(&info).map_err(|_| "cannot inspect local reviewer image")?;
    let config = &metadata["Config"];
    if metadata["Id"] != image || !config.is_object() || !config["Volumes"].is_null() {
        return Err("cannot verify local image ID and absence of volumes".into());
    }
    if !config["Env"].is_null()
        && !config["Env"].as_array().is_some_and(|vars| vars.iter().all(|v| v.as_str().is_some_and(|s| s.starts_with("PATH="))))
    {
        return Err("offline images may set only PATH".into());
    }
    Ok(())
}

pub fn run(image: &str) -> Result<Vec<Finding>, String> {
    check_image(image)?;
    const MAX_PATCH: u64 = 16 * 1024 * 1024;
    let mut patch = Vec::new();
    std::io::stdin().take(MAX_PATCH + 1).read_to_end(&mut patch).map_err(|e| format!("read patch: {e}"))?;
    if patch.is_empty() || patch.len() as u64 > MAX_PATCH {
        return Err("expected a nonempty patch up to 16 MiB".into());
    }
    let report = invoke(
        docker()
            .args(["run", "--rm", "--interactive", "--pull=never", "--log-driver=none", "--no-healthcheck"])
            .args(["--network=none", "--ipc=none", "--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges"])
            .args(["--user=65534:65534", "--pids-limit=128", "--memory=8g", "--workdir=/"])
            .args(["--entrypoint=/bin/sh", image, "-ec", include_str!("../assets/offline.sh")]),
        &patch,
        Duration::from_secs(630),
    )?;
    decode(&report, &patch)
}

#[derive(Deserialize)]
struct Report {
    patch_sha256: String,
    findings: Vec<Finding>,
}

fn decode(report: &[u8], patch: &[u8]) -> Result<Vec<Finding>, String> {
    let report: Report = serde_json::from_slice(report).map_err(|_| "invalid offline findings")?;
    if report.patch_sha256 != crate::reuse::digest(patch) {
        return Err("reviewer did not acknowledge the complete patch".into());
    }
    let lines = patch.split_inclusive(|&b| b == b'\n').count();
    if report.findings.iter().any(|f| f.patch_line.get() > lines || f.description.trim().is_empty()) {
        return Err("invalid offline line or description".into());
    }
    Ok(report.findings)
}

#[test]
fn rejects_mutable_images_and_invalid_reports() {
    for image in ["alpine:3", "sha256:0123", "--privileged"] {
        assert!(check_image(image).is_err());
    }
    let patch = b"one\ntwo";
    let report = |line, text: &str| {
        serde_json::to_vec(&serde_json::json!({
            "patch_sha256": crate::reuse::digest(patch),
            "findings": [{"patch_line":line,"description":text}]
        }))
        .unwrap()
    };
    for invalid in [b"[]".to_vec(), report(0, "bug"), report(3, "bug"), report(1, " ")] {
        assert!(decode(&invalid, patch).is_err());
    }
    assert!(decode(&report(2, "bug"), patch).is_ok());
    assert!(decode(&report(1, "bug"), b"one\ntwo\n").is_err());
}

#[test]
fn host_deadline_covers_blocked_io() {
    let result = invoke(Command::new("/bin/sleep").arg("30"), &vec![0; 1_000_000], Duration::from_millis(100));
    assert!(result.unwrap_err().contains("timed out"));
}
