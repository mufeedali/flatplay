use anyhow::{Context, Result};
use colored::Colorize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::env;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

static VERBOSE: OnceLock<bool> = OnceLock::new();

pub fn set_verbose(enabled: bool) {
    VERBOSE.set(enabled).ok();
}

pub fn is_verbose() -> bool {
    VERBOSE.get().copied().unwrap_or(false)
}

pub fn verbose(message: impl std::fmt::Display) {
    if is_verbose() {
        eprintln!("{} {}", "│".dimmed(), message.to_string().dimmed());
    }
}

pub fn status(message: impl std::fmt::Display) {
    eprintln!("│ {message}");
}

pub fn status_info(message: impl std::fmt::Display) {
    eprintln!("{} {}", "│".blue(), message.to_string().blue());
}

pub fn status_success(message: impl std::fmt::Display) {
    eprintln!("{} {}", "│".green(), message.to_string().green());
}

pub fn status_warn(message: impl std::fmt::Display) {
    eprintln!(
        "{} {}",
        "│".bright_yellow(),
        message.to_string().bright_yellow()
    );
}

pub fn status_error(message: impl std::fmt::Display) {
    eprintln!("{} {}", "│".red(), message.to_string().red());
}

pub fn command_header(program: &str, args: &[impl std::fmt::Display]) {
    let args_str: Vec<String> = args.iter().map(ToString::to_string).collect();
    eprintln!(
        "\n{} {} {}",
        ">".bold(),
        program.italic(),
        args_str.join(" ").italic()
    );
    let width = console::Term::stderr().size().1 as usize;
    eprintln!("{}", "─".repeat(width).dimmed());
}

pub fn get_host_env() -> HashMap<String, String> {
    let forwarded_env_keys = [
        "COLORTERM",
        "DESKTOP_SESSION",
        "WAYLAND_DISPLAY",
        "XDG_CURRENT_DESKTOP",
        "XDG_SEAT",
        "XDG_SESSION_DESKTOP",
        "XDG_SESSION_ID",
        "XDG_SESSION_TYPE",
        "XDG_VTNR",
        "AT_SPI_BUS_ADDRESS",
        "LANG",
        "LANGUAGE",
        "LC_ALL",
        "LC_CTYPE",
        "LC_MESSAGES",
        "http_proxy",
        "HTTP_PROXY",
        "https_proxy",
        "HTTPS_PROXY",
        "ftp_proxy",
        "FTP_PROXY",
        "no_proxy",
        "NO_PROXY",
    ];

    let mut env_vars = HashMap::new();

    for key in forwarded_env_keys {
        if let Ok(value) = env::var(key) {
            env_vars.insert(key.to_string(), value);
        }
    }

    env_vars
}

fn parse_a11y_address(address: &str) -> Result<(String, String)> {
    let mut s = address.trim().replace("('", "").replace("',)", "");
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        s = s[1..s.len() - 1].to_string();
    }

    let prefix = "unix:path=";
    if let Some(pos) = s.find(prefix) {
        let rest = &s[pos + prefix.len()..];
        match rest.split_once(',') {
            Some((p, sfx)) if !p.is_empty() => Ok((p.to_string(), format!(",{sfx}"))),
            Some((_p, _sfx)) => anyhow::bail!("Failed to parse a11y bus address"),
            None if !rest.is_empty() => Ok((rest.to_string(), String::new())),
            None => anyhow::bail!("Failed to parse a11y bus address"),
        }
    } else {
        anyhow::bail!("Failed to parse a11y bus address");
    }
}

pub fn get_a11y_bus_args() -> Result<Vec<String>> {
    let output = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest=org.a11y.Bus",
            "--object-path=/org/a11y/bus",
            "--method=org.a11y.Bus.GetAddress",
        ])
        .output()
        .context("Failed to execute gdbus")?;

    if !output.status.success() {
        anyhow::bail!("gdbus a11y bus query failed with status: {}", output.status);
    }

    let address = String::from_utf8_lossy(&output.stdout);
    let (unix_path, suffix) = parse_a11y_address(&address)?;

    Ok(vec![
        format!("--bind-mount=/run/flatpak/at-spi-bus={}", unix_path),
        if suffix.is_empty() {
            "--env=AT_SPI_BUS_ADDRESS=unix:path=/run/flatpak/at-spi-bus".to_string()
        } else {
            format!("--env=AT_SPI_BUS_ADDRESS=unix:path=/run/flatpak/at-spi-bus{suffix}")
        },
    ])
}

fn path_exists(path: &str) -> bool {
    Path::new(path).exists()
}

pub fn build_font_config() -> Result<PathBuf> {
    let home = env::var("HOME").unwrap_or_default();
    let cache = env::var("XDG_CACHE_HOME").unwrap_or_else(|_| format!("{home}/.cache"));
    let data = env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));
    let mapped_font_file = format!("{cache}/font-dirs.xml");
    let config_path = PathBuf::from(&mapped_font_file);

    let mut font_dir_content = String::from(
        "<?xml version=\"1.0\"?>\n\
         <!DOCTYPE fontconfig SYSTEM \"urn:fontconfig:fonts.dtd\">\n\
         <fontconfig>\n",
    );

    if path_exists("/usr/share/fonts") {
        font_dir_content
            .push_str("\t<remap-dir as-path=\"/usr/share/fonts\">/run/host/fonts</remap-dir>\n");
    }

    if path_exists("/usr/local/share/fonts") {
        font_dir_content.push_str(
            "\t<remap-dir as-path=\"/usr/local/share/fonts\">/run/host/local-fonts</remap-dir>\n",
        );
    }

    for user_font_dir in [format!("{data}/fonts"), format!("{home}/.fonts")] {
        if path_exists(&user_font_dir) {
            writeln!(
                font_dir_content,
                "\t<remap-dir as-path=\"{user_font_dir}\">/run/host/user-fonts</remap-dir>"
            )
            .ok();
        }
    }

    font_dir_content.push_str("</fontconfig>\n");
    std::fs::write(&mapped_font_file, font_dir_content).context("Failed to write font-dirs.xml")?;

    Ok(config_path)
}

pub fn get_fonts_args(font_config_path: &Path) -> Result<Vec<String>> {
    let mut args: Vec<String> = Vec::new();
    let home = env::var("HOME").unwrap_or_default();
    let cache = env::var("XDG_CACHE_HOME").unwrap_or_else(|_| format!("{home}/.cache"));
    let data = env::var("XDG_DATA_HOME").unwrap_or_else(|_| format!("{home}/.local/share"));

    if path_exists("/usr/share/fonts") {
        args.push("--bind-mount=/run/host/fonts=/usr/share/fonts".to_string());
    }

    if path_exists("/usr/local/share/fonts") {
        args.push("--bind-mount=/run/host/local-fonts=/usr/local/share/fonts".to_string());
    }

    for cache_dir in ["/usr/lib/fontconfig/cache", "/var/cache/fontconfig"] {
        if path_exists(cache_dir) {
            args.push(format!("--bind-mount=/run/host/fonts-cache={cache_dir}"));
            break;
        }
    }

    for user_font_dir in [format!("{data}/fonts"), format!("{home}/.fonts")] {
        if path_exists(&user_font_dir) {
            args.push(format!("--filesystem={user_font_dir}:ro"));
        }
    }

    let user_cache_dir = format!("{cache}/fontconfig");
    if path_exists(&user_cache_dir) {
        args.push(format!("--filesystem={user_cache_dir}:ro"));
        args.push(format!(
            "--bind-mount=/run/host/user-fonts-cache={user_cache_dir}"
        ));
    }

    let font_config_path = font_config_path
        .to_str()
        .context("Font config path contains invalid UTF-8")?;
    args.push(format!(
        "--bind-mount=/run/host/font-dirs.xml={font_config_path}"
    ));

    Ok(args)
}

pub fn path_to_str(path: &Path) -> Result<&str> {
    path.to_str()
        .context("Path contains invalid UTF-8 characters")
}

/// The current architecture as Flatpak names it, which differs from Rust's for a few.
pub fn flatpak_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "i386",
        "powerpc64" if cfg!(target_endian = "little") => "ppc64le",
        "powerpc64" => "ppc64",
        other => other,
    }
}

/// Copies the project at `src` into `dest`. Inside a git repository only files that git
/// tracks or doesn't ignore are copied, so build output and caches stay behind; tracked
/// files that were deleted from disk are skipped. Outside a repository everything is copied.
/// Flatplay's own `.flatplay` directory is never copied.
pub fn copy_dir_all(src: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)
        .with_context(|| format!("Failed to create directory {}", dest.display()))?;
    let Some(files) = git_listed_files(src) else {
        return copy_tree(src, dest);
    };
    for rel in files {
        if rel.starts_with(".flatplay") {
            continue;
        }
        let src_path = src.join(&rel);
        let dest_path = dest.join(&rel);
        let Ok(metadata) = src_path.symlink_metadata() else {
            continue; // Tracked but deleted from disk.
        };
        if metadata.is_dir() {
            // Submodules and untracked nested repositories are listed as a single directory.
            copy_dir_all(&src_path, &dest_path)?;
            continue;
        }
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        copy_entry(
            &src_path,
            &dest_path,
            metadata.is_dir(),
            metadata.is_symlink(),
        )?;
    }
    Ok(())
}

/// Files in `dir` that git tracks or doesn't ignore, or `None` if `dir` isn't in a repository.
fn git_listed_files(dir: &Path) -> Option<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStrExt;

    let args = [
        "-C",
        dir.to_str()?,
        "ls-files",
        "-z",
        "--cached",
        "--others",
        "--exclude-standard",
    ];
    let output = crate::command::run_command_output("git", &args).ok()?;
    if !output.status.success() {
        return None;
    }
    let files = output
        .stdout
        .split(|&b| b == 0)
        .filter(|path| !path.is_empty())
        .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
        .collect();
    Some(files)
}

fn copy_tree(src: &Path, dest: &Path) -> Result<()> {
    let walker = walkdir::WalkDir::new(src)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| entry.file_name() != ".flatplay");
    // WalkDir visits parents before children, so each destination directory already exists.
    for entry in walker {
        let entry = entry?;
        let dest_path = dest.join(entry.path().strip_prefix(src)?);
        let file_type = entry.file_type();
        copy_entry(
            entry.path(),
            &dest_path,
            file_type.is_dir(),
            file_type.is_symlink(),
        )?;
    }
    Ok(())
}

fn copy_entry(src: &Path, dest: &Path, is_dir: bool, is_symlink: bool) -> Result<()> {
    let result = if is_dir {
        std::fs::create_dir(dest)
    } else if is_symlink {
        std::fs::read_link(src).and_then(|target| std::os::unix::fs::symlink(target, dest))
    } else {
        std::fs::copy(src, dest).map(drop)
    };
    result.with_context(|| format!("Failed to copy {} to {}", src.display(), dest.display()))
}

pub fn download_file(url: &str, dest: &Path) -> Result<()> {
    let response = ureq::get(url)
        .call()
        .map_err(|error| anyhow::anyhow!("Failed to download {url}: {error}"))?;
    let mut file = std::fs::File::create(dest)?;
    std::io::copy(&mut response.into_body().into_reader(), &mut file)?;
    Ok(())
}

pub fn verify_sha256_hex(path: &Path, expected: &str) -> Result<()> {
    let content = std::fs::read(path)?;
    let mut hasher = Sha256::new();
    hasher.update(&content);
    let result = hasher.finalize();
    let mut hash = String::with_capacity(64);
    for byte in result {
        write!(&mut hash, "{byte:02x}")?;
    }
    if hash != expected {
        return Err(anyhow::anyhow!(
            "SHA256 mismatch for {}: expected {expected}, got {hash}",
            path.display()
        ));
    }
    Ok(())
}

pub fn extract_archive(
    path: &Path,
    archive_type: &str,
    dest: &Path,
    strip_components: usize,
) -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let file = std::fs::File::open(path)?;

    match archive_type {
        "tar" => tar::Archive::new(file).unpack(&temp_dir)?,
        "tar-gzip" => {
            let decoder = flate2::read::GzDecoder::new(file);
            tar::Archive::new(decoder).unpack(&temp_dir)?;
        }
        "tar-xz" => {
            let decoder = xz2::read::XzDecoder::new(file);
            tar::Archive::new(decoder).unpack(&temp_dir)?;
        }
        "zip" => {
            let mut archive = zip::ZipArchive::new(file)?;
            archive.extract(&temp_dir)?;
        }
        other => {
            return Err(anyhow::anyhow!("Unsupported archive type: {other}"));
        }
    }

    std::fs::create_dir_all(dest)?;
    for entry in walkdir::WalkDir::new(&temp_dir).min_depth(1) {
        let entry = entry?;
        let rel = entry.path().strip_prefix(&temp_dir)?;
        let components: Vec<_> = rel.components().collect();
        if components.len() <= strip_components {
            continue;
        }
        let stripped: PathBuf = components[strip_components..].iter().collect();
        let dest_path = dest.join(&stripped);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&dest_path)?;
        } else {
            if let Some(parent) = dest_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::rename(entry.path(), &dest_path)?;
        }
    }

    Ok(())
}

fn ends_with_ignore_case(filename: &str, suffix: &str) -> bool {
    let f_len = filename.len();
    let s_len = suffix.len();
    f_len >= s_len && filename[f_len - s_len..].eq_ignore_ascii_case(suffix)
}

pub fn guess_archive_type(url_or_path: &str) -> String {
    if ends_with_ignore_case(url_or_path, ".tar.gz") || ends_with_ignore_case(url_or_path, ".tgz") {
        "tar-gzip".into()
    } else if ends_with_ignore_case(url_or_path, ".tar.xz")
        || ends_with_ignore_case(url_or_path, ".txz")
    {
        "tar-xz".into()
    } else if ends_with_ignore_case(url_or_path, ".zip") {
        "zip".into()
    } else if ends_with_ignore_case(url_or_path, ".tar") {
        "tar".into()
    } else {
        "tar-gzip".into()
    }
}

pub fn version_less_than(left: &str, right: &str) -> bool {
    let mut left_parts = left.split('.');
    let mut right_parts = right.split('.');
    loop {
        match (left_parts.next(), right_parts.next()) {
            (Some(left_part), Some(right_part)) => {
                let left_num: u32 = left_part.parse().unwrap_or(0);
                let right_num: u32 = right_part.parse().unwrap_or(0);
                match left_num.cmp(&right_num) {
                    std::cmp::Ordering::Less => return true,
                    std::cmp::Ordering::Greater => return false,
                    std::cmp::Ordering::Equal => {}
                }
            }
            (Some(_) | None, None) => return false,
            (None, Some(_)) => return true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::Server;

    #[test]
    fn parse_ok() {
        let cases = [
            (
                "('unix:path=/run/user/1000/bus',)",
                "/run/user/1000/bus",
                "",
            ),
            (
                "('unix:path=/run/user/1000/bus,unix:abstract=/tmp/abc',)",
                "/run/user/1000/bus",
                ",unix:abstract=/tmp/abc",
            ),
            (
                "unix:path=/run/user/1000/bus,foo=bar",
                "/run/user/1000/bus",
                ",foo=bar",
            ),
        ];

        for (input, exp_path, exp_suffix) in cases {
            let (path, suffix) = parse_a11y_address(input).unwrap();
            assert_eq!(path, exp_path);
            assert_eq!(suffix, exp_suffix);
        }
    }

    #[test]
    fn parse_err() {
        assert!(parse_a11y_address("no unix path here").is_err());
        assert!(parse_a11y_address("unix:path=,foo=bar").is_err());
    }

    #[test]
    fn test_ends_with_ignore_case() {
        assert!(ends_with_ignore_case("archive.tar.gz", ".tar.gz"));
        assert!(ends_with_ignore_case("archive.TAR.GZ", ".tar.gz"));
        assert!(ends_with_ignore_case("archive.Tar.Gz", ".tar.gz"));
        assert!(!ends_with_ignore_case("archive.tar.gz", ".zip"));
        assert!(!ends_with_ignore_case("archive", ".tar.gz"));
        assert!(!ends_with_ignore_case("", ".tar.gz"));
        assert!(!ends_with_ignore_case("a.tar.gz", "extra_long_suffix"));
        assert!(ends_with_ignore_case("file.txz", ".txz"));
    }

    #[test]
    fn test_guess_archive_type() {
        assert_eq!(
            guess_archive_type("https://example.com/pkg.tar.gz"),
            "tar-gzip"
        );
        assert_eq!(guess_archive_type("pkg.tgz"), "tar-gzip");
        assert_eq!(guess_archive_type("pkg.TGZ"), "tar-gzip");
        assert_eq!(guess_archive_type("pkg.tar.xz"), "tar-xz");
        assert_eq!(guess_archive_type("pkg.txz"), "tar-xz");
        assert_eq!(guess_archive_type("pkg.zip"), "zip");
        assert_eq!(guess_archive_type("pkg.tar"), "tar");
        assert_eq!(guess_archive_type("pkg.unknown"), "tar-gzip");
        assert_eq!(guess_archive_type("noextension"), "tar-gzip");
    }

    #[test]
    fn test_version_less_than() {
        assert!(version_less_than("1.0", "2.0"));
        assert!(version_less_than("1.0.0", "1.0.1"));
        assert!(!version_less_than("2.0", "1.0"));
        assert!(!version_less_than("1.0.0", "1.0.0"));
        assert!(!version_less_than("1.0.0", "1.0"));
        assert!(version_less_than("0.9", "1.0"));
        assert!(!version_less_than("10.0", "2.0"));
        assert!(!version_less_than("1.0", "foo"));
        assert!(version_less_than("foo", "1.0"));
        assert!(version_less_than("1", "1.0"));
        assert!(version_less_than("1.0", "1.0.0"));
    }

    #[test]
    fn test_verify_sha256_hex_valid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.bin");
        std::fs::write(&path, b"hello world").unwrap();
        let expected = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
        assert!(verify_sha256_hex(&path, expected).is_ok());
    }

    #[test]
    fn test_verify_sha256_hex_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.bin");
        std::fs::write(&path, b"hello world").unwrap();
        assert!(
            verify_sha256_hex(
                &path,
                "0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err()
        );
    }

    #[test]
    fn test_path_to_str() {
        let dir = tempfile::tempdir().unwrap();
        let result = path_to_str(dir.path());
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), dir.path().to_str().unwrap());
    }

    #[test]
    fn test_download_and_extract_pipeline() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("test.zip");
        let extract_dir = dir.path().join("extracted");

        let empty_zip: &[u8] = &[
            0x50, 0x4B, 0x05, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];

        let mut server = Server::new();
        let mock = server
            .mock("GET", "/test.zip")
            .with_status(200)
            .with_body(empty_zip)
            .create();

        let url = format!("{}/test.zip", server.url());

        download_file(&url, &archive_path).expect("Download failed");
        assert!(archive_path.exists());

        verify_sha256_hex(
            &archive_path,
            "8739c76e681f900923b900c9df0ef75cf421d39cabb54650c4b9ad19b6a76d85",
        )
        .expect("SHA256 mismatch");

        extract_archive(&archive_path, "zip", &extract_dir, 0).expect("Extraction failed");
        assert!(extract_dir.exists());

        mock.assert();
    }

    #[test]
    fn test_download_file_http_error() {
        let dir = tempfile::tempdir().unwrap();
        let archive_path = dir.path().join("missing.zip");

        let mut server = Server::new();
        let mock = server.mock("GET", "/missing.zip").with_status(404).create();

        let url = format!("{}/missing.zip", server.url());

        assert!(download_file(&url, &archive_path).is_err());
        mock.assert();
    }

    #[test]
    fn test_copy_dir_all_skips_flatplay() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("file.txt"), b"hi").unwrap();
        std::fs::create_dir_all(src.path().join(".flatplay")).unwrap();
        std::fs::write(src.path().join(".flatplay/state.json"), b"{}").unwrap();

        let dest = tempfile::tempdir().unwrap();
        let dest_root = dest.path().join("out");
        copy_dir_all(src.path(), &dest_root).unwrap();

        assert_eq!(std::fs::read(dest_root.join("file.txt")).unwrap(), b"hi");
        assert!(!dest_root.join(".flatplay").exists());
    }

    #[test]
    fn test_copy_dir_all_in_git_repo_skips_ignored_and_deleted_files() {
        let src = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(src.path())
                .args(args)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(src.path().join(".gitignore"), "target/\n").unwrap();
        std::fs::write(src.path().join("tracked.txt"), b"tracked").unwrap();
        std::fs::write(src.path().join("deleted.txt"), b"gone").unwrap();
        git(&["add", "."]);
        std::fs::remove_file(src.path().join("deleted.txt")).unwrap();
        std::fs::write(src.path().join("tracked.txt"), b"edited").unwrap();
        std::fs::write(src.path().join("untracked.txt"), b"new").unwrap();
        std::fs::create_dir_all(src.path().join("target")).unwrap();
        std::fs::write(src.path().join("target/output"), b"build").unwrap();
        std::fs::create_dir_all(src.path().join(".flatplay")).unwrap();
        std::fs::write(src.path().join(".flatplay/state.json"), b"{}").unwrap();

        let dest = tempfile::tempdir().unwrap();
        copy_dir_all(src.path(), dest.path()).unwrap();

        assert_eq!(
            std::fs::read(dest.path().join("tracked.txt")).unwrap(),
            b"edited"
        );
        assert_eq!(
            std::fs::read(dest.path().join("untracked.txt")).unwrap(),
            b"new"
        );
        assert!(!dest.path().join("deleted.txt").exists());
        assert!(!dest.path().join("target").exists());
        assert!(!dest.path().join(".flatplay").exists());
        assert!(!dest.path().join(".git").exists());
    }

    #[test]
    fn test_copy_dir_all_preserves_symlinks() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("real.txt"), b"hi").unwrap();
        std::os::unix::fs::symlink("real.txt", src.path().join("link.txt")).unwrap();

        let dest = tempfile::tempdir().unwrap();
        let dest_root = dest.path().join("out");
        copy_dir_all(src.path(), &dest_root).unwrap();

        let link = dest_root.join("link.txt");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("real.txt"));
        assert_eq!(std::fs::read(&link).unwrap(), b"hi");
    }
}
