use anyhow::{Context, Result};

use crate::command::{host_command_exists, run_command_output};
use crate::manifest::Manifest;

fn is_ref_installed(rref: &str) -> bool {
    host_command_exists("flatpak", &["info", rref])
}

/// Reads the `[Extension …]` groups from `flatpak info --show-metadata` output and returns
/// each extension point with its branch (`version`, or else the first of `versions`).
pub fn parse_extension_points(metadata: &str) -> Vec<(String, String)> {
    // (name, version, first of versions) for each extension group seen so far.
    let mut groups: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    let mut in_extension = false;

    for line in metadata.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            in_extension = match section.strip_prefix("Extension ") {
                Some(name) => {
                    groups.push((name.trim().to_string(), None, None));
                    true
                }
                None => false,
            };
            continue;
        }
        let (Some((_, version, versions)), Some((key, value))) = (
            groups.last_mut().filter(|_| in_extension),
            line.split_once('='),
        ) else {
            continue;
        };
        match key.trim() {
            "version" => *version = Some(value.trim().to_string()),
            "versions" => {
                *versions = value
                    .split(';')
                    .map(str::trim)
                    .find(|v| !v.is_empty())
                    .map(str::to_string);
            }
            _ => {}
        }
    }

    groups
        .into_iter()
        .filter_map(|(name, version, versions)| Some((name, version.or(versions)?)))
        .collect()
}

/// Picks the branch of the longest extension point that `extension_id` falls under,
/// or `fallback_branch` if none match.
pub fn resolve_extension_branch(
    extension_id: &str,
    extension_points: &[(String, String)],
    fallback_branch: &str,
) -> String {
    extension_points
        .iter()
        .filter(|(name, _)| {
            extension_id
                .strip_prefix(name.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
        })
        .max_by_key(|(name, _)| name.len())
        .map_or(fallback_branch, |(_, branch)| branch.as_str())
        .to_string()
}

fn sdk_metadata(sdk_ref: &str) -> Result<String> {
    let output = run_command_output("flatpak", &["info", "--show-metadata", sdk_ref])
        .with_context(|| format!("Failed to read metadata for {sdk_ref}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "Failed to read metadata for {sdk_ref}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Fails with an install hint if the manifest's runtime, SDK or SDK extensions aren't installed.
pub fn check_runtime_requirements(manifest: &Manifest) -> Result<()> {
    let branch = &manifest.runtime_version;
    let runtime_ref = format!("{}//{branch}", manifest.runtime);
    let sdk_ref = format!("{}//{branch}", manifest.sdk);

    let mut missing: Vec<String> = [&runtime_ref, &sdk_ref]
        .into_iter()
        .filter(|rref| !is_ref_installed(rref))
        .cloned()
        .collect();
    let sdk_installed = !missing.contains(&sdk_ref);

    // Extension branches come from the SDK's metadata, so they can only be checked once
    // the SDK is installed.
    if sdk_installed && !manifest.sdk_extensions.is_empty() {
        let points = parse_extension_points(&sdk_metadata(&sdk_ref)?);
        for ext in &manifest.sdk_extensions {
            let ext_ref = format!("{ext}//{}", resolve_extension_branch(ext, &points, branch));
            if !is_ref_installed(&ext_ref) {
                missing.push(ext_ref);
            }
        }
    }

    if missing.is_empty() {
        return Ok(());
    }
    let mut msg = String::from("Missing Flatpak runtimes or SDK extensions:\n");
    for rref in &missing {
        msg.push_str(&format!("  - {rref}\n"));
    }
    msg.push_str(&format!(
        "\nInstall them with:\n  flatpak install {}\n",
        missing.join(" ")
    ));
    if !sdk_installed && !manifest.sdk_extensions.is_empty() {
        msg.push_str(&format!(
            "\nThe SDK extensions ({}) will be checked once the SDK is installed.\n",
            manifest.sdk_extensions.join(", ")
        ));
    }
    anyhow::bail!(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_gnome_sdk_extension_points() {
        let metadata = r#"
[Runtime]
name = org.gnome.Sdk

[Extension org.gnome.Sdk.Debug]
directory = lib/debug

[Extension org.freedesktop.Platform.GL]
versions = 25.08;25.08-extra;1.4
version = 1.4
directory = lib/x86_64-linux-gnu/GL
subdirectories = true

[Extension org.freedesktop.Sdk.Extension]
subdirectories = true
directory = lib/sdk
no-autodownload = true
add-ld-path = lib
version = 25.08
"#;
        let points = parse_extension_points(metadata);
        assert!(!points.iter().any(|(n, _)| n == "org.gnome.Sdk.Debug"));
        assert_eq!(
            points
                .iter()
                .find(|(n, _)| n == "org.freedesktop.Platform.GL")
                .map(|(_, v)| v.as_str()),
            Some("1.4")
        );
        assert_eq!(
            points
                .iter()
                .find(|(n, _)| n == "org.freedesktop.Sdk.Extension")
                .map(|(_, v)| v.as_str()),
            Some("25.08")
        );
    }

    #[test]
    fn resolve_rust_stable_branch_from_fd_extension_point() {
        let points = vec![
            ("org.freedesktop.Sdk.Extension".into(), "25.08".into()),
            ("org.gnome.Sdk.Locale".into(), "50".into()),
        ];
        assert_eq!(
            resolve_extension_branch("org.freedesktop.Sdk.Extension.rust-stable", &points, "50"),
            "25.08"
        );
        assert_eq!(
            resolve_extension_branch("org.gnome.Sdk.Locale", &points, "50"),
            "50"
        );
        assert_eq!(
            resolve_extension_branch("org.example.Unknown", &points, "50"),
            "50"
        );
    }

    #[test]
    fn resolve_prefers_longest_extension_point_match() {
        let points = vec![
            ("org.freedesktop.Sdk".into(), "1".into()),
            ("org.freedesktop.Sdk.Extension".into(), "25.08".into()),
            ("org.freedesktop.Sdk.Extension.llvm18".into(), "18".into()),
        ];
        assert_eq!(
            resolve_extension_branch("org.freedesktop.Sdk.Extension.llvm18", &points, "50"),
            "18"
        );
        assert_eq!(
            resolve_extension_branch("org.freedesktop.Sdk.Extension.rust-stable", &points, "50"),
            "25.08"
        );
    }
}
