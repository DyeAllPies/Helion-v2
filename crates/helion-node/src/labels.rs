// Node label auto-detection reported on Register, mirrors
// `cmd/helion-node/labels.go`'s `gatherNodeLabels`: an `os`/`arch`
// baseline, a best-effort `gpu=<model>` probe via `nvidia-smi`, then
// operator overrides from every `HELION_LABEL_<KEY>` env var (later wins,
// so `HELION_LABEL_GPU=none` can hide a detected GPU from the scheduler).
// The coordinator re-sanitises whatever lands here, so this stays
// generous rather than validating shapes itself.

use std::collections::HashMap;
use std::process::Command;

pub fn gather_node_labels() -> HashMap<String, String> {
    let mut labels = HashMap::new();

    labels.insert("os".to_string(), go_os(std::env::consts::OS).to_string());
    labels.insert(
        "arch".to_string(),
        go_arch(std::env::consts::ARCH).to_string(),
    );
    if let Some(gpu) = probe_gpu_model() {
        labels.insert("gpu".to_string(), gpu);
    }

    const PREFIX: &str = "HELION_LABEL_";
    for (key, value) in std::env::vars() {
        let Some(suffix) = key.strip_prefix(PREFIX) else {
            continue;
        };
        let key = suffix.to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        labels.insert(key, value);
    }

    labels
}

/// The Go name (`GOARCH`) of a Rust `ARCH` value, so a `node_selector` such as
/// `arch: amd64` matches both node agents.
fn go_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        other => other,
    }
}

/// The Go name (`GOOS`) of a Rust `OS` value.
fn go_os(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        other => other,
    }
}

/// Best-effort GPU model probe via `nvidia-smi`. Any failure (command
/// missing, no device, permission denied) means the label is simply
/// omitted — mirrors `runNvidiaSmi`'s error handling.
fn probe_gpu_model() -> Option<String> {
    let text = query_gpu_names()?;
    let line = text.lines().next()?.trim();
    if line.is_empty() {
        None
    } else {
        Some(line.to_string())
    }
}

/// What `nvidia-smi` prints when asked for GPU names, one line per device.
fn query_gpu_names() -> Option<String> {
    let output = Command::new("nvidia-smi")
        .args(["--query-gpu=name", "--format=csv,noheader"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gather_node_labels_includes_os_and_arch() {
        let labels = gather_node_labels();
        assert_eq!(
            labels.get("os").map(String::as_str),
            Some(go_os(std::env::consts::OS))
        );
        assert_eq!(
            labels.get("arch").map(String::as_str),
            Some(go_arch(std::env::consts::ARCH))
        );
    }

    #[test]
    fn go_arch_uses_the_go_names() {
        assert_eq!(go_arch("x86_64"), "amd64");
        assert_eq!(go_arch("aarch64"), "arm64");
        assert_eq!(go_arch("x86"), "386");
        assert_eq!(go_arch("riscv64"), "riscv64");
        assert_eq!(go_os("macos"), "darwin");
        assert_eq!(go_os("linux"), "linux");
    }

    #[test]
    fn gather_node_labels_applies_helion_label_overrides() {
        std::env::set_var("HELION_LABEL_ZONE", "us-east");
        let labels = gather_node_labels();
        std::env::remove_var("HELION_LABEL_ZONE");
        assert_eq!(labels.get("zone").map(String::as_str), Some("us-east"));
    }

    #[test]
    fn gather_node_labels_override_can_hide_gpu() {
        std::env::set_var("HELION_LABEL_GPU", "none");
        let labels = gather_node_labels();
        std::env::remove_var("HELION_LABEL_GPU");
        assert_eq!(labels.get("gpu").map(String::as_str), Some("none"));
    }

    #[test]
    #[ignore = "needs an NVIDIA GPU"]
    fn real_gpu_model_name_has_no_control_bytes() {
        let text = query_gpu_names().expect("nvidia-smi failed");
        assert!(!text.trim().is_empty(), "nvidia-smi reported no GPU model");
        for name in text.trim().lines().map(str::trim) {
            assert!(!name.is_empty(), "blank model line in {text:?}");
            assert!(
                !name.chars().any(char::is_control),
                "control byte in model name {name:?}"
            );
        }
    }
}
