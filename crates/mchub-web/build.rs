use std::env;
use std::process::Command;

fn main() {
    for var in [
        "MCHUB_RELEASE_VERSION",
        "MCHUB_GIT_SHA",
        "MCHUB_BUILD_CHANNEL",
    ] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let raw_version = env_non_empty("MCHUB_RELEASE_VERSION").unwrap_or(pkg_version);
    let version = raw_version
        .strip_prefix('v')
        .unwrap_or(&raw_version)
        .to_string();

    let git_sha = env_non_empty("MCHUB_GIT_SHA")
        .or_else(read_git_sha)
        .unwrap_or_else(|| "unknown".to_string());

    let short_sha: String = git_sha.chars().take(8).collect();
    let build_id = if git_sha != "unknown" && !short_sha.is_empty() {
        format!("{version}+{short_sha}")
    } else {
        version.clone()
    };

    println!("cargo:rustc-env=MCHUB_WEB_VERSION={version}");
    println!("cargo:rustc-env=MCHUB_WEB_BUILD_ID={build_id}");
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn read_git_sha() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(sha)
    } else {
        None
    }
}
