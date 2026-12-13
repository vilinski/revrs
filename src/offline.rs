//! Run a trusted, immutable offline reviewer. The patch is data on stdin.
//! No path from the patch becomes a host argument or a filesystem lookup.
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::process::{Command, Stdio};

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

fn check_image(image: &str) -> Result<(), String> {
    let hex = image.strip_prefix("sha256:").unwrap_or_default();
    if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()) {
        return Err("offline review requires a full local sha256: image ID".into());
    }
    // VOLUME creates mounts even without a single -v flag. Check the exact ID before sending data.
    let info =
        docker().args(["image", "inspect", image]).stderr(Stdio::null()).output().map_err(|e| format!("inspect offline image: {e}"))?;
    let [metadata]: [serde_json::Value; 1] = serde_json::from_slice(&info.stdout).map_err(|_| "cannot inspect local reviewer image")?;
    let config = &metadata["Config"];
    if !info.status.success() || metadata["Id"] != image || !config.is_object() || !config["Volumes"].is_null() {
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
    let mut child = docker()
        .args(["run", "--rm", "--interactive", "--pull=never", "--log-driver=none", "--no-healthcheck"])
        .args(["--network=none", "--ipc=none", "--read-only", "--cap-drop=ALL", "--security-opt=no-new-privileges"])
        .args(["--user=65534:65534", "--pids-limit=128", "--memory=8g", "--workdir=/"])
        .args(["--entrypoint=/bin/sh", image, "-ec", include_str!("../assets/offline.sh")])
        .stdin(Stdio::inherit())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start offline Docker reviewer: {e}"))?;
    const MAX: u64 = 4 * 1024 * 1024;
    let mut report = Vec::new();
    let mut stdout = child.stdout.take().unwrap();
    let read = stdout.by_ref().take(MAX + 1).read_to_end(&mut report);
    // Drain excess output without retaining it or detaching a running container.
    let drained = std::io::copy(&mut stdout, &mut std::io::sink());
    let status = child.wait().map_err(|e| format!("wait for offline reviewer: {e}"))?;
    if !status.success() || read.is_err() || drained.is_err() || report.len() as u64 > MAX {
        return Err(format!("offline review failed or exceeded the output limit ({status})"));
    }
    decode(&report)
}

fn decode(report: &[u8]) -> Result<Vec<Finding>, String> {
    let findings: Vec<Finding> = serde_json::from_slice(report).map_err(|_| "invalid offline findings")?;
    if findings.iter().any(|f| f.description.trim().is_empty()) {
        return Err("empty offline finding".into());
    }
    Ok(findings)
}

#[test]
fn rejects_mutable_images_and_invalid_reports() {
    for image in ["alpine:3", "sha256:0123", "--privileged"] {
        assert!(check_image(image).is_err());
    }
    for report in ["", "{}", "[{}]", r#"[{"patch_line":0,"description":"bug"}]"#, r#"[{"patch_line":1,"description":" "}]"#] {
        assert!(decode(report.as_bytes()).is_err());
    }
    assert!(decode(b"[]").unwrap().is_empty());
}
