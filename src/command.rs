use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use crate::utils::{command_header, verbose};
use anyhow::Result;

#[derive(Debug)]
pub struct InterruptedError;

impl std::fmt::Display for InterruptedError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Command interrupted")
    }
}

impl std::error::Error for InterruptedError {}

pub fn is_interrupted_error(error: &anyhow::Error) -> bool {
    error.is::<InterruptedError>()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPurpose {
    Build,
    App,
    Shell,
}

#[derive(Debug)]
pub struct ProcessFailed {
    pub purpose: RunPurpose,
    pub command: String,
    pub status: ExitStatus,
}

impl ProcessFailed {
    pub fn suggested_exit_code(&self) -> u8 {
        let code = self
            .status
            .code()
            .or_else(|| self.status.signal().map(|sig| 128 + sig));
        code.and_then(|c| u8::try_from(c).ok()).unwrap_or(1)
    }
}

impl std::fmt::Display for ProcessFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let summary = format_exit_status(&self.status);
        match self.purpose {
            RunPurpose::Build => {
                write!(f, "Build command failed ({summary}): {}", self.command)
            }
            RunPurpose::App => {
                write!(f, "Application `{}` exited ({summary})", self.command)
            }
            RunPurpose::Shell => write!(f, "Shell exited ({summary})"),
        }
    }
}

impl std::error::Error for ProcessFailed {}

fn is_flatpak() -> bool {
    Path::new("/.flatpak-info").exists()
}

fn is_inside_container() -> bool {
    Path::new("/run/.containerenv").exists()
}

/// When flatplay itself runs inside a Flatpak, wraps the command so it runs on the host.
fn wrap_host_argv(
    command: &str,
    args: &[&str],
    in_flatpak: bool,
    term: Option<&str>,
) -> (String, Vec<String>) {
    if !in_flatpak {
        return (
            command.to_string(),
            args.iter().map(|s| (*s).to_string()).collect(),
        );
    }
    let mut argv = vec!["--host".into(), "--watch-bus".into()];
    if let Some(term) = term.filter(|t| !t.is_empty()) {
        argv.push(format!("--env=TERM={term}"));
    }
    argv.push(command.to_string());
    argv.extend(args.iter().map(|s| (*s).to_string()));
    ("flatpak-spawn".into(), argv)
}

fn host_argv(command: &str, args: &[&str]) -> (String, Vec<String>) {
    wrap_host_argv(
        command,
        args,
        is_flatpak(),
        std::env::var("TERM").ok().as_deref(),
    )
}

pub fn format_exit_status(status: &ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => format!("signal {}", status.signal().unwrap_or(0)),
    }
}

pub fn run_command_status(
    command: &str,
    args: &[&str],
    working_dir: Option<&Path>,
) -> Result<ExitStatus> {
    let mut args: Vec<&str> = args.to_vec();
    if command == "flatpak-builder"
        && is_inside_container()
        && !args.contains(&"--disable-rofiles-fuse")
    {
        verbose("Detected container, adding --disable-rofiles-fuse");
        args.push("--disable-rofiles-fuse");
    }
    let (program, final_args) = host_argv(command, &args);

    command_header(&program, &final_args);
    let mut cmd = Command::new(program);
    cmd.args(&final_args)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    let mut command_process = cmd.spawn()?;
    let status = command_process.wait()?;

    if status.code() == Some(130) || crate::is_interrupted() {
        return Err(InterruptedError.into());
    }
    Ok(status)
}

pub fn run_command(command: &str, args: &[&str], working_dir: Option<&Path>) -> Result<()> {
    let status = run_command_status(command, args, working_dir)?;
    if !status.success() {
        return Err(anyhow::anyhow!(
            "Command failed with {}",
            format_exit_status(&status)
        ));
    }
    Ok(())
}

pub fn run_command_for_purpose(
    command: &str,
    args: &[&str],
    working_dir: Option<&Path>,
    purpose: RunPurpose,
    label: &str,
) -> Result<()> {
    let status = run_command_status(command, args, working_dir)?;
    if status.success() {
        return Ok(());
    }
    Err(ProcessFailed {
        purpose,
        command: label.to_string(),
        status,
    }
    .into())
}

/// Runs a command on the host and captures its output, without printing it.
pub fn run_command_output(command: &str, args: &[&str]) -> Result<std::process::Output> {
    let (program, final_args) = host_argv(command, args);
    Ok(Command::new(program).args(&final_args).output()?)
}

pub fn host_command_exists(command: &str, probe_args: &[&str]) -> bool {
    let (program, final_args) = host_argv(command, probe_args);
    Command::new(program)
        .args(&final_args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

// Runs flatpak-builder, preferring the native binary, then the Flatpak app.
pub fn flatpak_builder(args: &[&str], working_dir: Option<&Path>) -> Result<()> {
    if host_command_exists("flatpak-builder", &["--version"]) {
        verbose("Using native flatpak-builder");
        run_command("flatpak-builder", args, working_dir)
    } else if host_command_exists("flatpak", &["run", "org.flatpak.Builder", "--version"]) {
        verbose("Using org.flatpak.Builder via flatpak run");
        let mut new_args = vec!["run", "org.flatpak.Builder"];
        new_args.extend_from_slice(args);
        run_command("flatpak", &new_args, working_dir)
    } else {
        Err(anyhow::anyhow!(
            "Flatpak builder not found. Please install either `flatpak-builder` from your distro repositories or `org.flatpak.Builder` through `flatpak install`."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_host_argv_passthrough_outside_flatpak() {
        let (prog, argv) = wrap_host_argv("flatpak", &["--version"], false, None);
        assert_eq!(prog, "flatpak");
        assert_eq!(argv, ["--version"]);
    }

    #[test]
    fn wrap_host_argv_uses_flatpak_spawn_on_host() {
        let (prog, argv) = wrap_host_argv("flatpak", &["--version"], true, Some("xterm-256color"));
        assert_eq!(prog, "flatpak-spawn");
        assert_eq!(
            argv,
            [
                "--host",
                "--watch-bus",
                "--env=TERM=xterm-256color",
                "flatpak",
                "--version",
            ]
        );
    }

    #[test]
    fn wrap_host_argv_skips_empty_term() {
        let (prog, argv) = wrap_host_argv("git", &["--version"], true, Some(""));
        assert_eq!(prog, "flatpak-spawn");
        assert_eq!(argv, ["--host", "--watch-bus", "git", "--version"]);
    }
}
