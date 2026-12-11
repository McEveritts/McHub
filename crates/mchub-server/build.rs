use std::env;
use std::process::Command;

fn main() {
    for var in [
        "MCHUB_RELEASE_VERSION",
        "MCHUB_GIT_SHA",
        "MCHUB_BUILD_CHANNEL",
        "MCHUB_BUILD_DATE",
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

    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());
    let build_channel = match env_non_empty("MCHUB_BUILD_CHANNEL")
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("stable") => "stable",
        Some("nightly") => "nightly",
        Some("dev") => "dev",
        _ if version.contains("-nightly.") => "nightly",
        _ if profile == "release" => "stable",
        _ => "dev",
    };

    let build_date = env_non_empty("MCHUB_BUILD_DATE").unwrap_or_default();
    let short_sha: String = git_sha.chars().take(8).collect();
    let build_id = if git_sha != "unknown" && !short_sha.is_empty() {
        format!("{version}+{short_sha}")
    } else {
        version.clone()
    };
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "unknown".to_string());

    println!("cargo:rustc-env=MCHUB_EFFECTIVE_VERSION={version}");
    println!("cargo:rustc-env=MCHUB_EFFECTIVE_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=MCHUB_EFFECTIVE_BUILD_CHANNEL={build_channel}");
    println!("cargo:rustc-env=MCHUB_EFFECTIVE_BUILD_DATE={build_date}");
    println!("cargo:rustc-env=MCHUB_EFFECTIVE_BUILD_ID={build_id}");
    println!("cargo:rustc-env=MCHUB_EFFECTIVE_TARGET_ARCH={target_arch}");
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
