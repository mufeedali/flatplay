use std::env;
use std::fmt::Write;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::{Select, theme::SimpleTheme};
use nix::unistd::geteuid;

use crate::build_dirs::BuildDirs;
use crate::command::{
    RunPurpose, flatpak_builder, run_command, run_command_for_purpose, run_command_output,
};
use crate::manifest::{BuildOptions, Manifest, Module, find_manifests_in_path};
use crate::runtime_check::check_runtime_requirements;
use crate::state::State;
use crate::utils::{
    build_font_config, copy_dir_all, download_file, extract_archive, flatpak_arch,
    get_a11y_bus_args, get_fonts_args, get_host_env, guess_archive_type, path_to_str, status,
    status_info, status_success, status_warn, verbose, verify_sha256_hex, version_less_than,
};

use sha2::{Digest, Sha256};

const FLATPAK_DEST: &str = "/app";

struct ModuleRun<'a> {
    repo_dir: &'a str,
    source_dir: &'a Path,
    name: &'a str,
    extra_fs: Vec<String>,
    sandbox: BuildSandbox,
}

struct BuildSandbox {
    fs_ws: String,
    fs_repo: String,
    env_args: Vec<String>,
    path_overrides: Vec<String>,
}

pub struct FlatpakManager<'a> {
    state: &'a mut State,
    manifest: Option<Manifest>,
    build_dirs: BuildDirs,
    devel: bool,
}

impl<'a> FlatpakManager<'a> {
    fn application_module(&self) -> Result<Module> {
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let manifest_path = self
            .state
            .active_manifest
            .as_ref()
            .context("No active manifest")?;
        let module = manifest.application_module(manifest_path)?;
        if self.devel {
            force_local_app_sources(module, &self.state.base_dir)
        } else {
            Ok(module)
        }
    }

    fn last_module_name(&self) -> Result<String> {
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let manifest_path = self
            .state
            .active_manifest
            .as_ref()
            .context("No active manifest")?;
        manifest.last_module_name(manifest_path)
    }

    fn compute_manifest_hash(path: &Path) -> Result<String> {
        let mut hasher = Sha256::new();
        Self::hash_file_into(&mut hasher, path)?;
        if let Ok(manifest) = Manifest::from_file(path) {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            Self::hash_module_files(&mut hasher, &manifest.modules, parent)?;
        }
        let result = hasher.finalize();
        let mut hash = String::with_capacity(64);
        for b in result {
            write!(&mut hash, "{b:02x}")?;
        }
        Ok(hash)
    }

    /// Adds the contents of module files the manifest references, since editing those
    /// doesn't change the manifest file itself.
    fn hash_module_files(hasher: &mut Sha256, modules: &[Module], dir: &Path) -> Result<()> {
        for module in modules {
            match module {
                Module::Reference(name) => {
                    let path = dir.join(name);
                    if path.is_file() {
                        Self::hash_file_into(hasher, &path)?;
                    }
                }
                Module::Object { modules, .. } => Self::hash_module_files(hasher, modules, dir)?,
            }
        }
        Ok(())
    }

    fn hash_file_into(hasher: &mut Sha256, path: &Path) -> Result<()> {
        let content = fs::read(path)
            .with_context(|| format!("Failed to read {} for hashing", path.display()))?;
        hasher.update(content);
        Ok(())
    }

    fn find_manifests(&self) -> Result<Vec<PathBuf>> {
        let current_dir = env::current_dir()?;
        let current_dir_canon = current_dir.canonicalize()?;
        let base_dir_canon = self.state.base_dir.canonicalize()?;

        let mut manifests = find_manifests_in_path(&current_dir, None);
        if current_dir_canon != base_dir_canon {
            manifests.extend(find_manifests_in_path(
                &self.state.base_dir,
                Some(&current_dir),
            ));
        }
        manifests.dedup();
        Ok(manifests)
    }

    fn auto_select_manifest(&mut self) -> Result<bool> {
        let manifests = self.find_manifests()?;
        if let Some(manifest_path) = manifests.into_iter().next() {
            let display_path = manifest_path
                .strip_prefix(&self.state.base_dir)
                .unwrap_or(manifest_path.as_path());
            status_success(format!(
                "Auto-selected manifest: {}",
                display_path.display()
            ));
            let manifest = Manifest::from_file(&manifest_path)?;
            self.set_active_manifest(&manifest_path, Some(manifest))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn print_manifest_info(&self) {
        if let Some(manifest) = &self.manifest {
            status_info(format!(
                "Manifest: {} ({}//{})",
                manifest.id, manifest.runtime, manifest.runtime_version
            ));
            verbose("Manifest Info:");
            verbose(format!("  App ID: {}", manifest.id));
            verbose(format!("  SDK: {}", manifest.sdk));
            verbose(format!("  Runtime: {}", manifest.runtime));
            verbose(format!("  Runtime Version: {}", manifest.runtime_version));
        }
    }

    pub fn new(state: &'a mut State, devel: bool) -> Self {
        let manifest =
            state
                .active_manifest
                .as_ref()
                .and_then(|path| match Manifest::from_file(path) {
                    Ok(manifest) => Some(manifest),
                    Err(error) => {
                        verbose(format!(
                            "Failed to load active manifest {}: {error:#}",
                            path.display()
                        ));
                        None
                    }
                });
        let build_dirs = BuildDirs::new(state.base_dir.clone());
        Self {
            state,
            manifest,
            build_dirs,
            devel,
        }
    }

    fn check_required_version(manifest: &Manifest) -> Result<()> {
        let required = manifest.finish_args.iter().find_map(|arg| {
            let (key, value) = arg.split_once('=')?;
            (key == "--require-version").then_some(value)
        });
        let Some(required) = required else {
            return Ok(());
        };
        let output = run_command_output("flatpak", &["--version"])
            .context("Failed to get flatpak version")?;
        let version = String::from_utf8_lossy(&output.stdout)
            .replace("Flatpak ", "")
            .trim()
            .to_string();
        if version_less_than(&version, required) {
            return Err(anyhow::anyhow!(
                "Manifest requires flatpak >= {required} but {version} is installed"
            ));
        }
        Ok(())
    }

    pub fn validate_manifest(&self, allow_auto_select: bool) -> Result<()> {
        if let Some(manifest) = &self.manifest {
            Self::check_required_version(manifest)?;
            return Ok(());
        }

        if let Some(path) = &self.state.active_manifest {
            if Manifest::from_file(path).is_ok() {
                return Ok(());
            }

            if !allow_auto_select {
                return Err(anyhow::anyhow!(
                    "Active manifest is invalid. Run `flatplay select-manifest` to choose a different manifest."
                ));
            }

            let display_path = path.strip_prefix(&self.state.base_dir).unwrap_or(path);
            status_warn(format!(
                "Failed to load manifest at {}. Attempting to auto-select...",
                display_path.display()
            ));
        }

        if !allow_auto_select {
            return Err(anyhow::anyhow!(
                "No manifest selected. Run `flatplay select-manifest` to select a manifest."
            ));
        }

        let manifests = self.find_manifests()?;
        if manifests.is_empty() {
            return Err(anyhow::anyhow!(
                "No manifests found in project. Run `flatplay select-manifest <path>` to specify a manifest."
            ));
        }

        Ok(())
    }

    pub fn ensure_ready(&mut self, allow_auto_select: bool) -> Result<()> {
        if self.manifest.is_none() {
            if allow_auto_select {
                if !self.auto_select_manifest()? {
                    return Err(anyhow::anyhow!(
                        "No manifests found in project. Run `flatplay select-manifest <path>` to specify a manifest."
                    ));
                }
            } else {
                return Err(anyhow::anyhow!(
                    "No manifest selected. Run `flatplay select-manifest` to select a manifest."
                ));
            }
        }

        if self.manifest.is_some() {
            self.print_manifest_info();
            self.check_manifest_changed()?;
            let manifest = self.manifest.as_ref().context("No manifest available")?;
            check_runtime_requirements(manifest)?;
        }

        self.init()?;
        self.state.save()?;

        Ok(())
    }

    fn is_build_initialized(&self) -> bool {
        let metadata_file = self.build_dirs.metadata_file();
        let files_dir = self.build_dirs.files_dir();
        let var_dir = self.build_dirs.var_dir();

        // From gnome-builder: https://gitlab.gnome.org/GNOME/gnome-builder/-/blob/8579055f5047a0af5462e8a587b0742014d71d64/src/plugins/flatpak/gbp-flatpak-pipeline-addin.c#L220
        metadata_file.is_file() && files_dir.is_dir() && var_dir.is_dir()
    }

    fn init_build(&self) -> Result<()> {
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let repo_dir = self.build_dirs.repo_dir();

        status(format!("{}", "Initializing build environment...".bold()));
        let mut args: Vec<String> = vec![
            "build-init".into(),
            path_to_str(&repo_dir)?.to_string(),
            manifest.id.clone(),
            manifest.sdk.clone(),
            manifest.runtime.clone(),
            manifest.runtime_version.clone(),
        ];
        for ext in &manifest.sdk_extensions {
            args.push(format!("--sdk-extension={ext}"));
        }
        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
        run_command("flatpak", &args_ref, Some(self.state.base_dir.as_path())).with_context(|| {
            format!(
                "flatpak build-init failed; try: flatpak install {}//{}",
                manifest.sdk, manifest.runtime_version
            )
        })
    }

    fn init(&self) -> Result<()> {
        if self.is_build_initialized() {
            return Ok(());
        }

        self.init_build()?;
        Ok(())
    }

    fn build_application(&self, rebuild: bool) -> Result<()> {
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let repo_dir = self.build_dirs.repo_dir();
        let repo_dir_str = path_to_str(&repo_dir)?;

        let module = self.application_module()?;
        let source_root = self.prepare_application_sources(&module)?;

        let Module::Object {
            name,
            buildsystem,
            builddir,
            subdir,
            config_opts,
            build_commands,
            build_options: module_build_options,
            post_install,
            ..
        } = &module
        else {
            return Err(anyhow::anyhow!(
                "Application module is not a defined module"
            ));
        };

        if self.devel {
            status_info(format!(
                "Devel mode: building app module from local tree ({})",
                self.state.base_dir.display()
            ));
        }

        let source_dir = if let Some(subdir) = subdir {
            source_root.join(subdir)
        } else {
            source_root
        };
        let source_dir = source_dir
            .canonicalize()
            .with_context(|| format!("Source directory not found: {}", source_dir.display()))?;

        let merged_config = manifest.merged_config_opts(config_opts.as_deref());
        let module_bo = module_build_options.as_ref();
        let num_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);

        let sandbox = self.build_sandbox(module_bo, manifest);
        let ctx = ModuleRun {
            repo_dir: repo_dir_str,
            source_dir: &source_dir,
            name,
            extra_fs: self.module_build_fs(name, &source_dir)?,
            sandbox,
        };

        match buildsystem.as_deref() {
            Some("meson") => self.run_meson(&ctx, rebuild, &merged_config)?,
            Some("cmake" | "cmake-ninja") => self.run_cmake(&ctx, rebuild, &merged_config)?,
            Some("simple") => {
                self.run_simple(&ctx, manifest, build_commands.as_ref(), num_cpus)?;
            }
            Some("qmake") => {
                return Err(anyhow::anyhow!("qmake build system is not supported"));
            }
            _ => self.run_autotools(
                &ctx,
                rebuild,
                &merged_config,
                num_cpus,
                builddir.unwrap_or(false),
            )?,
        }
        if let Some(post_install) = post_install {
            for command in post_install {
                let processed = substitute_vars(command, &manifest.id, name, num_cpus);
                self.run_shell_in_sandbox(&ctx, &processed)?;
            }
        }

        Ok(())
    }

    fn prepare_application_sources(&self, module: &Module) -> Result<PathBuf> {
        let Module::Object { name, sources, .. } = module else {
            return Err(anyhow::anyhow!(
                "Application module is not a defined module"
            ));
        };
        let manifest_path = self
            .state
            .active_manifest
            .as_ref()
            .context("No active manifest")?;
        let manifest_dir = manifest_path
            .parent()
            .context("Manifest path has no parent directory")?;

        if let Some(dir_path) = dir_source_path(sources, manifest_dir)
            && !sources_need_work_copy(sources)
        {
            verbose(format!(
                "Using local directory source for {name}: {}",
                dir_path.display()
            ));
            return Ok(dir_path);
        }

        let source_dir = self.build_dirs.build_dir().join(name);
        if source_dir.exists() {
            fs::remove_dir_all(&source_dir)?;
        }

        for source in sources {
            let Some(source_type) = source.get("type").and_then(|v| v.as_str()) else {
                return Err(anyhow::anyhow!(
                    "Source in module '{name}' is missing a type field"
                ));
            };
            match source_type {
                "git" => self.handle_git_source(source, name, &source_dir)?,
                "dir" => {
                    let path = source.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                        anyhow::anyhow!("Dir source in module '{name}' must specify path")
                    })?;
                    let src = resolve_path(manifest_dir, path);
                    status(format!(
                        "Using directory source for {name}: {}",
                        src.display()
                    ));
                    copy_dir_all(&src, &source_dir)?;
                }
                "archive" => {
                    self.handle_archive_source(source, name, &source_dir, manifest_dir)?;
                }
                "file" => self.handle_file_source(source, name, &source_dir, manifest_dir)?,
                "patch" => {
                    let path = source.get("path").and_then(|v| v.as_str()).ok_or_else(|| {
                        anyhow::anyhow!("Patch source in module '{name}' must specify path")
                    })?;
                    let patch_path = resolve_path(manifest_dir, path);
                    apply_patch(&patch_path, &source_dir)?;
                }
                other => {
                    return Err(anyhow::anyhow!(
                        "Source type '{other}' in module '{name}' is not yet supported"
                    ));
                }
            }
        }
        Ok(source_dir)
    }

    fn handle_git_source(
        &self,
        source: &serde_json::Value,
        name: &str,
        source_dir: &Path,
    ) -> Result<()> {
        let url = source
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow::anyhow!("Git source in module '{name}' must specify url"))?;
        let tag = source.get("tag").and_then(|v| v.as_str());
        let commit = source.get("commit").and_then(|v| v.as_str());
        let branch = source.get("branch").and_then(|v| v.as_str());

        match (commit, tag, branch) {
            (Some(commit), _, _) => {
                status(format!("Cloning {name} from {url} (commit {commit})"));
                run_command(
                    "git",
                    &[
                        "clone",
                        "--recurse-submodules",
                        url,
                        path_to_str(source_dir)?,
                    ],
                    Some(self.state.base_dir.as_path()),
                )?;
                run_command(
                    "git",
                    &["-C", path_to_str(source_dir)?, "checkout", commit],
                    Some(self.state.base_dir.as_path()),
                )?;
            }
            (None, Some(tag), _) => {
                status(format!("Cloning {name} from {url} (tag {tag})"));
                run_command(
                    "git",
                    &[
                        "clone",
                        "--recurse-submodules",
                        "--branch",
                        tag,
                        "--depth",
                        "1",
                        url,
                        path_to_str(source_dir)?,
                    ],
                    Some(self.state.base_dir.as_path()),
                )?;
            }
            (None, None, Some(branch)) => {
                status(format!("Cloning {name} from {url} (branch {branch})"));
                run_command(
                    "git",
                    &[
                        "clone",
                        "--recurse-submodules",
                        "--branch",
                        branch,
                        "--depth",
                        "1",
                        url,
                        path_to_str(source_dir)?,
                    ],
                    Some(self.state.base_dir.as_path()),
                )?;
            }
            (None, None, None) => {
                return Err(anyhow::anyhow!(
                    "Git source in module '{name}' must specify one of: tag, commit, branch"
                ));
            }
        }
        Ok(())
    }

    fn handle_archive_source(
        &self,
        source: &serde_json::Value,
        name: &str,
        source_dir: &Path,
        manifest_dir: &Path,
    ) -> Result<()> {
        let is_url = source.get("url").and_then(|v| v.as_str()).is_some();
        let url = source
            .get("url")
            .and_then(|v| v.as_str())
            .or_else(|| source.get("path").and_then(|v| v.as_str()))
            .ok_or_else(|| {
                anyhow::anyhow!("Archive source in module '{name}' must specify url or path")
            })?;
        let sha256 = source
            .get("sha256")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                anyhow::anyhow!("Archive source in module '{name}' must specify sha256")
            })?;
        let strip = source
            .get("strip-components")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(1);
        let archive_type = source
            .get("archive-type")
            .and_then(|v| v.as_str())
            .map_or_else(|| guess_archive_type(url), ToString::to_string);
        let filename = source
            .get("dest-filename")
            .and_then(|v| v.as_str())
            .map_or_else(
                || {
                    Path::new(url)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("archive")
                        .to_string()
                },
                ToString::to_string,
            );
        fs::create_dir_all(self.build_dirs.build_dir())?;
        fs::create_dir_all(source_dir)?;
        let archive_path = self.build_dirs.build_dir().join(&filename);

        fetch_source(name, is_url, url, manifest_dir, &archive_path)?;
        verify_sha256_hex(&archive_path, sha256)?;
        extract_archive(&archive_path, &archive_type, source_dir, strip)?;
        fs::remove_file(&archive_path).ok();
        Ok(())
    }

    fn handle_file_source(
        &self,
        source: &serde_json::Value,
        name: &str,
        source_dir: &Path,
        manifest_dir: &Path,
    ) -> Result<()> {
        let url = source
            .get("url")
            .and_then(|v| v.as_str())
            .or_else(|| source.get("path").and_then(|v| v.as_str()))
            .ok_or_else(|| {
                anyhow::anyhow!("File source in module '{name}' must specify url or path")
            })?;
        let filename = source
            .get("dest-filename")
            .and_then(|v| v.as_str())
            .map_or_else(
                || {
                    Path::new(url)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                        .to_string()
                },
                ToString::to_string,
            );

        let is_url = source.get("url").and_then(|v| v.as_str()).is_some();
        let dest_path = source_dir.join(&filename);
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fetch_source(name, is_url, url, manifest_dir, &dest_path)?;
        if let Some(expected) = source.get("sha256").and_then(|v| v.as_str()) {
            verify_sha256_hex(&dest_path, expected)?;
        }
        Ok(())
    }

    fn build_sandbox(
        &self,
        module_build_options: Option<&BuildOptions>,
        manifest: &Manifest,
    ) -> BuildSandbox {
        BuildSandbox {
            fs_ws: format!("--filesystem={}", self.state.base_dir.display()),
            fs_repo: format!("--filesystem={}", self.build_dirs.repo_dir().display()),
            env_args: manifest
                .merged_env(module_build_options)
                .iter()
                .map(|(k, v)| format!("--env={k}={v}"))
                .collect(),
            path_overrides: manifest.path_overrides(module_build_options),
        }
    }

    fn module_build_fs(&self, module_name: &str, source_dir: &Path) -> Result<Vec<String>> {
        let src = path_to_str(source_dir)?;
        let run_build = format!("/run/build/{module_name}");
        Ok(vec![
            format!("--filesystem={src}"),
            format!("--bind-mount={run_build}={src}"),
            format!("--bind-mount=/run/active-build={src}"),
            format!("--env=FLATPAK_BUILDER_BUILDDIR={run_build}"),
            format!("--build-dir={run_build}"),
        ])
    }

    fn run_argv_in_sandbox(
        &self,
        ctx: &ModuleRun<'_>,
        extra_fs: &[String],
        argv: &[String],
    ) -> Result<()> {
        let mut args = vec![
            "build".into(),
            "--share=network".into(),
            ctx.sandbox.fs_ws.clone(),
            ctx.sandbox.fs_repo.clone(),
        ];
        args.extend(ctx.extra_fs.iter().cloned());
        args.extend(extra_fs.iter().cloned());
        args.extend(ctx.sandbox.env_args.iter().cloned());
        args.extend(ctx.sandbox.path_overrides.iter().cloned());
        args.push(ctx.repo_dir.to_string());
        args.extend(argv.iter().cloned());
        let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
        run_command_for_purpose(
            "flatpak",
            &args_ref,
            Some(self.state.base_dir.as_path()),
            RunPurpose::Build,
            &argv.join(" "),
        )
    }

    fn run_shell_in_sandbox(&self, ctx: &ModuleRun<'_>, script: &str) -> Result<()> {
        let argv = vec!["/bin/sh".into(), "-c".into(), script.to_string()];
        self.run_argv_in_sandbox(ctx, &[], &argv)
    }

    fn build_system_dir_str(&self) -> Result<String> {
        let build_dir = self.build_dirs.build_system_dir();
        fs::create_dir_all(&build_dir)?;
        path_to_str(&build_dir).map(str::to_string)
    }

    fn ninja_build_and_install(
        &self,
        ctx: &ModuleRun<'_>,
        extra_fs: &[String],
        build_dir_str: &str,
        install_argv: &[&str],
    ) -> Result<()> {
        self.run_argv_in_sandbox(
            ctx,
            extra_fs,
            &["ninja".into(), "-C".into(), build_dir_str.to_string()],
        )?;
        let install: Vec<String> = install_argv.iter().map(|s| (*s).to_string()).collect();
        self.run_argv_in_sandbox(ctx, extra_fs, &install)
    }

    fn run_meson(&self, ctx: &ModuleRun<'_>, rebuild: bool, config_opts: &[&str]) -> Result<()> {
        let source_dir_str = path_to_str(ctx.source_dir)?;
        let build_dir_str = self.build_system_dir_str()?;
        let build_fs = [format!("--filesystem={build_dir_str}")];

        if !rebuild {
            // Install libraries to /app/lib, where the app looks for them at runtime.
            let mut argv: Vec<String> = vec![
                "meson".into(),
                "setup".into(),
                format!("--prefix={FLATPAK_DEST}"),
                format!("--libdir={FLATPAK_DEST}/lib"),
            ];
            argv.extend(config_opts.iter().map(|s| (*s).to_string()));
            argv.extend([source_dir_str.to_string(), build_dir_str.clone()]);
            self.run_argv_in_sandbox(ctx, &build_fs, &argv)?;
        }

        self.ninja_build_and_install(
            ctx,
            &build_fs,
            &build_dir_str,
            &["meson", "install", "-C", build_dir_str.as_str()],
        )
    }

    fn run_cmake(&self, ctx: &ModuleRun<'_>, rebuild: bool, config_opts: &[&str]) -> Result<()> {
        let source_dir_str = path_to_str(ctx.source_dir)?;
        let build_dir_str = self.build_system_dir_str()?;
        let build_fs = [format!("--filesystem={build_dir_str}")];

        if !rebuild {
            // Install libraries to /app/lib, where the app looks for them at runtime.
            let mut argv: Vec<String> = vec![
                "cmake".into(),
                "-G".into(),
                "Ninja".into(),
                format!("-B{build_dir_str}"),
                "-DCMAKE_EXPORT_COMPILE_COMMANDS=1".into(),
                "-DCMAKE_BUILD_TYPE=RelWithDebInfo".into(),
                format!("-DCMAKE_INSTALL_PREFIX={FLATPAK_DEST}"),
                "-DCMAKE_INSTALL_LIBDIR:PATH=lib".into(),
            ];
            argv.extend(config_opts.iter().map(|s| (*s).to_string()));
            argv.push(source_dir_str.to_string());
            self.run_argv_in_sandbox(ctx, &build_fs, &argv)?;
        }

        self.ninja_build_and_install(
            ctx,
            &build_fs,
            &build_dir_str,
            &["ninja", "-C", build_dir_str.as_str(), "install"],
        )
    }

    fn run_simple(
        &self,
        ctx: &ModuleRun<'_>,
        manifest: &Manifest,
        build_commands: Option<&Vec<String>>,
        num_cpus: usize,
    ) -> Result<()> {
        let Some(commands) = build_commands else {
            return Ok(());
        };
        for command in commands {
            let processed = substitute_vars(command, &manifest.id, ctx.name, num_cpus);
            self.run_shell_in_sandbox(ctx, &processed)?;
        }
        Ok(())
    }

    fn run_autotools(
        &self,
        ctx: &ModuleRun<'_>,
        rebuild: bool,
        config_opts: &[&str],
        num_cpus: usize,
        use_builddir: bool,
    ) -> Result<()> {
        let source_dir_str = path_to_str(ctx.source_dir)?;
        let jobs_flag = format!("-j{num_cpus}");

        if !rebuild {
            let mut argv = vec![
                format!("{source_dir_str}/configure"),
                format!("--prefix={FLATPAK_DEST}"),
            ];
            argv.extend(config_opts.iter().map(|s| (*s).to_string()));
            self.run_argv_in_sandbox(ctx, &[], &argv)?;
        }

        let make = ["make".into(), "V=0".into(), jobs_flag, "install".into()];
        if use_builddir {
            let build_dir_str = self.build_system_dir_str()?;
            let build_fs = [format!("--filesystem={build_dir_str}")];
            self.run_argv_in_sandbox(ctx, &build_fs, &make)
        } else {
            self.run_argv_in_sandbox(ctx, &[], &make)
        }
    }

    fn build_dependencies(&mut self) -> Result<()> {
        status(format!("{}", "Building dependencies...".bold()));
        let manifest_path = self
            .state
            .active_manifest
            .as_ref()
            .context("No active manifest")?;
        let repo_dir = self.build_dirs.repo_dir();
        let state_dir = self.build_dirs.flatpak_builder_dir();
        let stop_at = self.last_module_name()?;
        flatpak_builder(
            &[
                "--ccache",
                "--force-clean",
                "--disable-updates",
                "--disable-download",
                "--build-only",
                "--keep-build-dirs",
                &format!("--state-dir={}", path_to_str(&state_dir)?),
                &format!("--stop-at={stop_at}"),
                path_to_str(&repo_dir)?,
                path_to_str(manifest_path)?,
            ],
            Some(self.state.base_dir.as_path()),
        )?;
        self.state.dependencies_built = true;
        self.state.save()
    }

    pub fn update_dependencies(&mut self) -> Result<()> {
        status(format!("{}", "Updating dependencies...".bold()));

        let manifest_path = self
            .state
            .active_manifest
            .as_ref()
            .context("No active manifest")?;
        let repo_dir = self.build_dirs.repo_dir();
        let state_dir = self.build_dirs.flatpak_builder_dir();
        let stop_at = self.last_module_name()?;
        flatpak_builder(
            &[
                "--ccache",
                "--force-clean",
                "--disable-updates",
                "--download-only",
                &format!("--state-dir={}", path_to_str(&state_dir)?),
                &format!("--stop-at={stop_at}"),
                path_to_str(&repo_dir)?,
                path_to_str(manifest_path)?,
            ],
            Some(self.state.base_dir.as_path()),
        )?;
        self.state.dependencies_updated = true;
        self.state.save()
    }

    fn check_manifest_changed(&mut self) -> Result<()> {
        if let Some(manifest_path) = &self.state.active_manifest {
            let hash = Self::compute_manifest_hash(manifest_path)?;

            if let Some(stored_hash) = &self.state.manifest_hash {
                if *stored_hash != hash {
                    status_warn("Manifest changed, resetting build state...");
                    self.state.reset();
                    self.state.manifest_hash = Some(hash);
                    self.state.save()?;
                }
            } else {
                status_warn("Manifest hash missing, resetting build state...");
                self.state.reset();
                self.state.manifest_hash = Some(hash);
                self.state.save()?;
            }
        }
        Ok(())
    }

    pub fn build(&mut self) -> Result<()> {
        if !self.state.dependencies_updated {
            self.update_dependencies()?;
        }
        if !self.state.dependencies_built {
            self.build_dependencies()?;
        }
        self.build_application(false)?;
        self.state.application_built = true;
        self.state.save()
    }

    pub fn rebuild(&mut self) -> Result<()> {
        status(format!("{}", "Rebuilding application...".bold()));
        self.build_application(true)?;
        self.state.application_built = true;
        self.state.save()
    }

    pub fn build_and_run(&mut self) -> Result<()> {
        self.build()?;
        self.run()
    }

    fn doc_portal_bind_mount_arg(uid: nix::unistd::Uid, app_id: &str) -> Option<String> {
        let runtime_dir = env::var("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(format!("/run/user/{uid}")));
        let doc_dir = runtime_dir.join("doc");
        if !doc_dir.is_dir() {
            verbose("Document portal not running; skipping doc bind-mount");
            return None;
        }
        let by_app_dir = doc_dir.join("by-app").join(app_id);
        if let Err(error) = fs::create_dir_all(&by_app_dir) {
            status_warn(format!(
                "Cannot create doc portal by-app dir {}: {error}; skipping doc bind-mount",
                by_app_dir.display()
            ));
            return None;
        }
        Some(format!(
            "--bind-mount={}=/run/user/{uid}/doc/by-app/{app_id}",
            path_to_str(&doc_dir).ok()?
        ))
    }

    fn sandbox_run_args(
        manifest: &Manifest,
        repo_dir: &Path,
        sandbox: &BuildSandbox,
        with_dev_paths: bool,
    ) -> Result<Vec<String>> {
        let uid = geteuid();

        let mut args: Vec<String> = vec![
            "build".to_string(),
            "--with-appdir".to_string(),
            "--allow=devel".to_string(),
            sandbox.fs_ws.clone(),
            sandbox.fs_repo.clone(),
            "--talk-name=org.freedesktop.portal.*".to_string(),
            "--talk-name=org.a11y.Bus".to_string(),
        ];

        if let Some(bind_mount_arg) = Self::doc_portal_bind_mount_arg(uid, &manifest.id) {
            args.push(bind_mount_arg);
        }

        let host_env = get_host_env();
        verbose(format!(
            "Forwarding host env vars: {:?}",
            host_env.keys().collect::<Vec<_>>()
        ));
        args.extend(
            host_env
                .into_iter()
                .map(|(key, value)| format!("--env={key}={value}")),
        );

        match get_a11y_bus_args() {
            Ok(a11y_args) => args.extend(a11y_args),
            Err(error) => verbose(format!("a11y bus not available: {error:#}")),
        }

        if with_dev_paths {
            args.push("--share=network".to_string());
            args.extend(sandbox.path_overrides.clone());
        }

        match build_font_config().and_then(|config_path| get_fonts_args(&config_path)) {
            Ok(fonts_args) => args.extend(fonts_args),
            Err(error) => verbose(format!("fonts not available: {error:#}")),
        }

        args.extend(manifest.finish_args_filtered());
        args.push(path_to_str(repo_dir)?.to_string());

        Ok(args)
    }

    pub fn run(&self) -> Result<()> {
        if !self.state.application_built {
            return Err(anyhow::anyhow!(
                "Application not built. Please run `build` first."
            ));
        }
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let repo_dir = self.build_dirs.repo_dir();
        let sandbox = self.build_sandbox(None, manifest);

        let mut args = Self::sandbox_run_args(manifest, &repo_dir, &sandbox, false)?;
        args.push(manifest.command.clone());
        if let Some(x_run_args) = &manifest.x_run_args {
            args.extend(x_run_args.clone());
        }

        let args_str: Vec<&str> = args.iter().map(String::as_str).collect();
        run_command_for_purpose(
            "flatpak",
            &args_str,
            Some(self.state.base_dir.as_path()),
            RunPurpose::App,
            &manifest.command,
        )
    }

    pub fn export_bundle(&self) -> Result<()> {
        if !self.state.application_built {
            return Err(anyhow::anyhow!(
                "Application not built. Please run `build` first."
            ));
        }
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let repo_dir = self.build_dirs.repo_dir();
        let finalized_repo_dir = self.build_dirs.finalized_repo_dir();
        let ostree_dir = self.build_dirs.ostree_dir();

        // Remove finalized repo
        if finalized_repo_dir.is_dir() {
            fs::remove_dir_all(&finalized_repo_dir)?;
        }

        run_command(
            "cp",
            &[
                "-r",
                path_to_str(&repo_dir)?,
                path_to_str(&finalized_repo_dir)?,
            ],
            Some(self.state.base_dir.as_path()),
        )?;

        // Finalize build
        let mut args: Vec<String> = vec!["build-finish".to_string()];

        args.extend(manifest.finish_args_filtered());
        args.push(format!("--command={}", manifest.command));
        args.push(path_to_str(&finalized_repo_dir)?.to_string());

        let args_str: Vec<&str> = args.iter().map(String::as_str).collect();

        run_command("flatpak", &args_str, Some(self.state.base_dir.as_path()))?;

        // Export build
        run_command(
            "flatpak",
            &[
                "build-export",
                path_to_str(&ostree_dir)?,
                path_to_str(&finalized_repo_dir)?,
            ],
            Some(self.state.base_dir.as_path()),
        )?;

        // Bundle build
        let bundle_name = format!("{}.flatpak", manifest.id);
        run_command(
            "flatpak",
            &[
                "build-bundle",
                path_to_str(&ostree_dir)?,
                &bundle_name,
                manifest.id.as_str(),
            ],
            Some(self.state.base_dir.as_path()),
        )?;

        status_success(format!("Exported {bundle_name}"));
        Ok(())
    }

    pub fn clean(&mut self) -> Result<()> {
        let build_dir = self.build_dirs.build_dir();
        if fs::metadata(&build_dir).is_ok() {
            fs::remove_dir_all(&build_dir)?;
            status_success("Cleaned .flatplay directory.");
            self.state.reset();
        }
        Ok(())
    }

    pub fn runtime_terminal(&self) -> Result<()> {
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let sdk_id = format!("{}//{}", manifest.sdk, manifest.runtime_version);
        run_command_for_purpose(
            "flatpak",
            &["run", "--command=bash", &sdk_id],
            Some(self.state.base_dir.as_path()),
            RunPurpose::Shell,
            "bash",
        )
    }

    pub fn build_terminal(&self) -> Result<()> {
        let manifest = self.manifest.as_ref().context("No manifest available")?;
        let repo_dir = self.build_dirs.repo_dir();
        let sandbox = self.build_sandbox(None, manifest);

        let mut args = Self::sandbox_run_args(manifest, &repo_dir, &sandbox, true)?;
        args.push("bash".to_string());

        let args_str: Vec<&str> = args.iter().map(String::as_str).collect();
        run_command_for_purpose(
            "flatpak",
            &args_str,
            Some(self.state.base_dir.as_path()),
            RunPurpose::Shell,
            "bash",
        )
    }

    pub fn select_manifest(&mut self, path: Option<PathBuf>) -> Result<()> {
        if let Some(path) = path {
            let manifest_path = {
                let p = if path.is_absolute() {
                    path
                } else {
                    self.state.base_dir.join(&path)
                };
                p.canonicalize()?
            };
            if !manifest_path.exists() {
                return Err(anyhow::anyhow!(
                    "Manifest file not found at {}",
                    manifest_path.display()
                ));
            }
            let manifest = Manifest::from_file(&manifest_path)?;
            self.set_active_manifest(&manifest_path, Some(manifest))?;
            self.print_manifest_info();
            self.print_selection_message(true);
            return Ok(());
        }

        verbose("Searching for manifest files...");
        let manifests = self.find_manifests()?;

        if manifests.is_empty() {
            status_warn("No manifest files found.");
            return Ok(());
        }

        let manifest_strings: Vec<String> = manifests
            .iter()
            .filter_map(|p| {
                let display_path = p.strip_prefix(&self.state.base_dir).unwrap_or(p.as_path());
                let path_str = display_path.to_str()?.to_string();
                Some(if self.state.active_manifest.as_ref() == Some(p) {
                    format!("* {path_str}")
                } else {
                    format!("  {path_str}")
                })
            })
            .collect();

        let default_selection = manifests
            .iter()
            .position(|p| self.state.active_manifest.as_ref() == Some(p))
            .unwrap_or(0);

        let theme = SimpleTheme;
        let prompt = format!("{} {}", "│".blue(), "Select a manifest".blue());
        let selection = Select::with_theme(&theme)
            .with_prompt(&prompt)
            .items(&manifest_strings)
            .default(default_selection)
            .interact()?;

        self.set_active_manifest(&manifests[selection], None)?;
        self.print_manifest_info();
        self.print_selection_message(false);
        Ok(())
    }

    fn set_active_manifest(
        &mut self,
        manifest_path: &Path,
        manifest: Option<Manifest>,
    ) -> Result<()> {
        let should_clean = self
            .state
            .active_manifest
            .as_ref()
            .is_none_or(|active| active != manifest_path);
        if should_clean {
            self.clean()?;

            self.state.active_manifest = Some(manifest_path.to_path_buf());

            self.state.manifest_hash = Some(Self::compute_manifest_hash(manifest_path)?);

            self.state.save()?;
        }

        self.manifest = if let Some(manifest) = manifest {
            Some(manifest)
        } else {
            Some(Manifest::from_file(manifest_path)?)
        };

        Ok(())
    }

    fn print_selection_message(&self, show_path: bool) {
        if show_path {
            if let Some(manifest_path) = &self.state.active_manifest {
                let display_path = manifest_path
                    .strip_prefix(&self.state.base_dir)
                    .unwrap_or(manifest_path.as_path());

                status_success(format!(
                    "Selected manifest: {}. You can now run `flatplay`.",
                    display_path.display(),
                ));
            }
        } else {
            status_success("Ready. Run `flatplay` to build.");
        }
    }
}

pub fn substitute_vars(
    command: &str,
    flatpak_id: &str,
    module_name: &str,
    num_cpus: usize,
) -> String {
    command
        .replace("${FLATPAK_ID}", flatpak_id)
        .replace("${FLATPAK_ARCH}", flatpak_arch())
        .replace("${FLATPAK_DEST}", FLATPAK_DEST)
        .replace("${FLATPAK_BUILDER_N_JOBS}", &num_cpus.to_string())
        .replace(
            "${FLATPAK_BUILDER_BUILDDIR}",
            &format!("/run/build/{module_name}"),
        )
}

fn source_type(value: &serde_json::Value) -> Option<&str> {
    value.get("type").and_then(|t| t.as_str())
}

fn sources_need_work_copy(sources: &[serde_json::Value]) -> bool {
    sources
        .iter()
        .any(|s| matches!(source_type(s), Some("file" | "patch" | "archive" | "git")))
}

fn dir_source_path(sources: &[serde_json::Value], manifest_dir: &Path) -> Option<PathBuf> {
    sources.iter().find_map(|s| {
        if source_type(s) == Some("dir") {
            s.get("path")
                .and_then(|p| p.as_str())
                .map(|p| resolve_path(manifest_dir, p))
        } else {
            None
        }
    })
}

/// Downloads `location` if it's a URL, otherwise copies it from a path relative to the manifest.
fn fetch_source(
    name: &str,
    is_url: bool,
    location: &str,
    manifest_dir: &Path,
    dest: &Path,
) -> Result<()> {
    if is_url {
        status(format!("Downloading {name} from {location}"));
        return download_file(location, dest);
    }
    let src = resolve_path(manifest_dir, location);
    status(format!("Copying {name} from {}", src.display()));
    fs::copy(&src, dest).with_context(|| format!("Failed to copy {}", src.display()))?;
    Ok(())
}

fn resolve_path(manifest_dir: &Path, path: &str) -> PathBuf {
    let p = Path::new(path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        manifest_dir.join(p)
    }
}

fn apply_patch(patch_path: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target)?;
    let data = fs::read(patch_path)
        .with_context(|| format!("Failed to read patch {}", patch_path.display()))?;
    let status = std::process::Command::new("patch")
        .args(["-p1", "--forward", "--batch"])
        .current_dir(target)
        .stdin(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            if let Some(stdin) = child.stdin.as_mut() {
                stdin.write_all(&data)?;
            }
            child.wait()
        });
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => anyhow::bail!(
            "Failed to apply patch {} (exit {:?})",
            patch_path.display(),
            s.code()
        ),
        Err(error) => Err(error).context(format!(
            "Failed to apply patch {} (is `patch` available?)",
            patch_path.display()
        )),
    }
}

/// Points the app module at `local_root` instead of its git, archive or dir sources,
/// keeping any file and patch sources on top.
pub(crate) fn force_local_app_sources(module: Module, local_root: &Path) -> Result<Module> {
    let Module::Object {
        name,
        buildsystem,
        builddir,
        subdir,
        config_opts,
        build_commands,
        build_options,
        post_install,
        sources,
        modules,
    } = module
    else {
        return Err(anyhow::anyhow!(
            "Cannot use --devel with a non-object application module"
        ));
    };

    let local_path = path_to_str(local_root)?.to_string();
    let mut new_sources = vec![serde_json::json!({
        "type": "dir",
        "path": local_path,
    })];

    for source in sources {
        match source_type(&source) {
            Some("file" | "patch") => new_sources.push(source),
            Some("git" | "archive" | "dir") | None => {}
            Some(other) => {
                return Err(anyhow::anyhow!(
                    "Unsupported source type '{other}' in application module '{name}'"
                ));
            }
        }
    }

    Ok(Module::Object {
        name,
        buildsystem,
        builddir,
        subdir,
        config_opts,
        build_commands,
        build_options,
        post_install,
        sources: new_sources,
        modules,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_local_replaces_git_with_dir() {
        let module = Module::Object {
            name: "app".into(),
            buildsystem: Some("meson".into()),
            builddir: Some(true),
            subdir: None,
            config_opts: None,
            build_commands: None,
            build_options: None,
            post_install: None,
            sources: vec![serde_json::json!({
                "type": "git",
                "url": "https://example.com/app.git",
                "branch": "main"
            })],
            modules: vec![],
        };
        let local = PathBuf::from("/home/dev/app");
        let out = force_local_app_sources(module, &local).unwrap();
        match out {
            Module::Object { sources, name, .. } => {
                assert_eq!(name, "app");
                assert_eq!(sources.len(), 1);
                assert_eq!(sources[0]["type"], "dir");
                assert_eq!(sources[0]["path"], "/home/dev/app");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn force_local_keeps_file_and_patch_overlays() {
        let module = Module::Object {
            name: "app".into(),
            buildsystem: Some("meson".into()),
            builddir: None,
            subdir: None,
            config_opts: None,
            build_commands: None,
            build_options: None,
            post_install: None,
            sources: vec![
                serde_json::json!({
                    "type": "git",
                    "url": "https://example.com/app.git"
                }),
                serde_json::json!({
                    "type": "file",
                    "path": "extra.conf"
                }),
                serde_json::json!({
                    "type": "patch",
                    "path": "fix.patch"
                }),
            ],
            modules: vec![],
        };
        let out = force_local_app_sources(module, Path::new("/proj")).unwrap();
        match out {
            Module::Object { sources, .. } => {
                assert_eq!(sources.len(), 3);
                assert_eq!(sources[0]["type"], "dir");
                assert_eq!(sources[0]["path"], "/proj");
                assert_eq!(sources[1]["type"], "file");
                assert_eq!(sources[1]["path"], "extra.conf");
                assert_eq!(sources[2]["type"], "patch");
                assert_eq!(sources[2]["path"], "fix.patch");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn sources_need_work_copy_detects_overlays() {
        let dir_only = vec![serde_json::json!({"type": "dir", "path": "."})];
        assert!(!sources_need_work_copy(&dir_only));
        let with_patch = vec![
            serde_json::json!({"type": "dir", "path": "."}),
            serde_json::json!({"type": "patch", "path": "fix.patch"}),
        ];
        assert!(sources_need_work_copy(&with_patch));
    }
}
