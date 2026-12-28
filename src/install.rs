//! Install and update: stage a source, validate it, then publish it atomically.
use crate::source::{self, Entry, Revision, Target};
use crate::store::{self, Group, Manifest, ManifestEntry};
use anyhow::{Context, Result, bail};
use scriptopotamus::ast::{Program, Stmt};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Request {
    pub target: Target,
    pub tag: Option<String>,
    /// Optional custom name (`--as`) when installing a single entry.
    pub alias: Option<String>,
    pub global: bool,
    /// The configured registry, used for [`Target::Registry`].
    pub registry: String,
}

/// What one install (or update) of a group did.
#[derive(Debug)]
pub struct Installed {
    pub tag: String,
    pub commit: String,
    /// `(name, version)` of each entry.
    pub entries: Vec<(String, String)>,
    pub files: Vec<PathBuf>,
    /// The previously installed tag, for updates.
    pub replaced: Option<String>,
}

#[derive(Debug)]
pub enum Outcome {
    Installed(Installed),
    UpToDate { names: Vec<String>, version: String },
}

struct ExistingEntry {
    installed_name: String,
    original_name: String,
    source: String,
}

enum Selection {
    /// Install all installable entries from a Git repository or plain directory.
    All,
    /// Install one entry from a registry using exact path resolution.
    RegistryPath(String),
    /// Update previously installed entries, preserving aliases and exact source paths.
    Existing(Vec<ExistingEntry>),
}

struct PlannedEntry {
    installed_name: String,
    original_name: Option<String>,
    entry: Entry,
}

/// Where an install comes from and which of its entries to take.
struct Origin {
    repository: String,
    revision: Revision,
    registry: Option<String>,
    selection: Selection,
    alias: Option<String>,
    id: Option<String>,
}

pub fn install(request: &Request) -> Result<Installed> {
    if let Some(tag) = &request.tag {
        source::version_tag(tag).context("--tag must be a stable version such as 1.2.3 or v1.2.3")?;
    }
    let alias = match &request.alias {
        Some(alias) => Some(crate::create::validate_target_name(alias)?),
        None => None,
    };
    let origin = match &request.target {
        Target::Registry(spec) => {
            if request.tag.is_some() {
                bail!("--tag applies to Git repositories, not registry names");
            }
            Origin {
                repository: source::normalize_repository(&request.registry),
                revision: Revision::Head,
                registry: Some(request.registry.clone()),
                selection: Selection::RegistryPath(spec.clone()),
                alias,
                id: None,
            }
        }
        Target::Source(source) => Origin {
            repository: source::normalize_repository(source),
            revision: request
                .tag
                .clone()
                .map_or(Revision::LatestTag, Revision::Tag),
            registry: None,
            selection: Selection::All,
            alias,
            id: None,
        },
    };
    match execute(&origin, request.global, None)? {
        Outcome::Installed(installed) => Ok(installed),
        Outcome::UpToDate { .. } => unreachable!("a new install replaces nothing"),
    }
}

pub const DEFAULT_INSTALL_URL: &str =
    "https://raw.githubusercontent.com/michaelmunson/scrippo/main/install.sh";

/// Run the official `scrippo` installer script to install the latest `scrippo` and `bloat`.
pub fn update_scrippo() -> Result<()> {
    let url = std::env::var("SCRIPPO_INSTALL_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_INSTALL_URL.to_string());

    let tmp = tempfile::Builder::new()
        .prefix("scrippo-update-")
        .suffix(".sh")
        .tempfile()
        .context("failed to create temporary installer file")?;

    let local_path = url.strip_prefix("file://").unwrap_or(&url);
    if !url.contains("://") || url.starts_with("file://") {
        let script = fs::read(local_path)
            .with_context(|| format!("failed to read installer script {local_path}"))?;
        fs::write(tmp.path(), script)?;
    } else {
        let status = Command::new("curl")
            .args(["-fsSL", &url, "-o"])
            .arg(tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status()
            .context("failed to run curl to download the scrippo installer")?;
        if !status.success() {
            bail!("failed to download scrippo installer from {url}");
        }
    }

    let status = Command::new("bash")
        .arg(tmp.path())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("failed to run scrippo installer")?;
    if !status.success() {
        bail!(
            "scrippo installer failed{}",
            status
                .code()
                .map(|code| format!(" (exit {code})"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

pub struct GroupUpdate {
    pub label: String,
    pub result: Result<Outcome>,
}

/// Update `group` to the newest version of the source it was installed from.
pub fn update_group(group: &Group, global: bool) -> GroupUpdate {
    let label = group
        .manifest
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let origin = Origin {
        repository: group
            .manifest
            .registry
            .as_deref()
            .map(source::normalize_repository)
            .unwrap_or_else(|| group.manifest.repository.clone()),
        revision: if group.manifest.registry.is_some() {
            Revision::Head
        } else {
            Revision::LatestTag
        },
        registry: group.manifest.registry.clone(),
        selection: Selection::Existing(
            group
                .manifest
                .entries
                .iter()
                .map(|entry| ExistingEntry {
                    installed_name: entry.name.clone(),
                    original_name: entry.source_name().to_string(),
                    source: entry.source.clone(),
                })
                .collect(),
        ),
        alias: None,
        id: Some(group.id.clone()),
    };
    let result = execute(&origin, global, Some(group));
    GroupUpdate { label, result }
}

/// Update `name` (or everything installed in the scope when `None`) to the newest version
/// of the source it was installed from.
pub fn update(name: Option<&str>, global: bool) -> Result<Vec<GroupUpdate>> {
    let groups = match name {
        Some(name) => {
            let found = store::find(global, name)?;
            if found.is_empty() {
                let scope = if global { "globally" } else { "here" };
                bail!("not installed {scope}: {name}");
            }
            found
        }
        None => store::groups(global)?,
    };
    Ok(groups
        .iter()
        .map(|group| update_group(group, global))
        .collect())
}

fn select_planned(
    origin: &Origin,
    source: &Path,
    files: &[PathBuf],
) -> Result<Vec<PlannedEntry>> {
    match &origin.selection {
        Selection::RegistryPath(spec) => {
            let registry = origin.registry.as_deref().unwrap_or(&origin.repository);
            let Some(entry) = source::select_registry_entry(source, files, spec)? else {
                bail!("'{spec}' was not found in registry {registry}");
            };
            Ok(vec![plan_entry(entry, origin.alias.as_deref())])
        }
        Selection::All => {
            let entries = source::select_entries(source, files, Path::new(""), None)?;
            if entries.is_empty() {
                bail!(
                    "no installable files found (expected .scrippo files declaring @info with --name and --version)"
                );
            }
            if origin.alias.is_some() && entries.len() != 1 {
                bail!(
                    "--as requires a source with a single installable file (found {})",
                    entries.len()
                );
            }
            Ok(entries
                .into_iter()
                .map(|entry| plan_entry(entry, origin.alias.as_deref()))
                .collect())
        }
        Selection::Existing(existing_entries) => {
            let mut planned = Vec::new();
            for existing in existing_entries {
                let found = if origin.registry.is_some() {
                    if !existing.source.is_empty() {
                        source::select_entry_at(source, files, Path::new(&existing.source))?
                    } else {
                        source::select_registry_entry(source, files, &existing.original_name)?
                    }
                } else {
                    let exact = if !existing.source.is_empty() {
                        source::select_entry_at(source, files, Path::new(&existing.source))?
                    } else {
                        None
                    };
                    match exact {
                        Some(entry) if entry.info.name == existing.original_name => Some(entry),
                        _ => {
                            let names = [existing.original_name.clone()];
                            source::select_entries(source, files, Path::new(""), Some(&names))?
                                .into_iter()
                                .find(|entry| entry.info.name == existing.original_name)
                        }
                    }
                };
                let Some(entry) = found.filter(|entry| entry.info.name == existing.original_name)
                else {
                    match &origin.registry {
                        Some(registry) => {
                            bail!("'{}' was not found in registry {registry}", existing.original_name)
                        }
                        None => bail!(
                            "'{}' is no longer provided by {}",
                            existing.original_name,
                            origin.repository
                        ),
                    }
                };
                let original_name = if existing.installed_name != entry.info.name {
                    Some(entry.info.name.clone())
                } else {
                    None
                };
                planned.push(PlannedEntry {
                    installed_name: existing.installed_name.clone(),
                    original_name,
                    entry,
                });
            }
            if planned.is_empty() {
                bail!(
                    "no installable files found (expected .scrippo files declaring @info with --name and --version)"
                );
            }
            Ok(planned)
        }
    }
}

fn plan_entry(entry: Entry, alias: Option<&str>) -> PlannedEntry {
    match alias {
        Some(alias) if alias != entry.info.name => PlannedEntry {
            installed_name: alias.to_string(),
            original_name: Some(entry.info.name.clone()),
            entry,
        },
        _ => PlannedEntry {
            installed_name: entry.info.name.clone(),
            original_name: None,
            entry,
        },
    }
}

fn execute(origin: &Origin, global: bool, replacing: Option<&Group>) -> Result<Outcome> {
    let temp = tempfile::Builder::new()
        .prefix("bloat-")
        .tempdir()
        .context("failed to create a temporary directory")?;
    let source = temp.path().canonicalize()?.join("source");
    fs::create_dir_all(&source)?;
    let staged = source::stage(&origin.repository, &origin.revision, temp.path(), &source)?;
    let selected = select_planned(origin, &source, &staged.files)?;

    let repo_id = match &origin.id {
        Some(id) => id.clone(),
        None => match &origin.alias {
            Some(alias) => alias.clone(),
            None if origin.registry.is_some() => selected[0].installed_name.clone(),
            None => source::repository_name(&origin.repository)?.to_string(),
        },
    };

    // Everything is validated before anything is published.
    let tag = match &staged.tag {
        Some(tag) => tag.clone(),
        None => directory_tag(&selected)?,
    };
    let version = source::version_tag(&tag).unwrap();
    let mut names = BTreeSet::new();
    for item in &selected {
        if item.entry.info.version != version {
            bail!(
                "{}: @info version must match the selected tag",
                item.entry.relative.display()
            );
        }
        if !names.insert(&item.installed_name) {
            bail!("duplicate entry name: {}", item.installed_name);
        }
    }

    if let Some(group) = replacing {
        let old = source::version_tag(&group.manifest.tag);
        let newer = match old {
            Some(old) => version > old,
            None => tag != group.manifest.tag,
        };
        if !newer {
            return Ok(Outcome::UpToDate {
                names: selected.iter().map(|e| e.installed_name.clone()).collect(),
                version: group.manifest.tag.clone(),
            });
        }
    }

    let (root, destination) = match replacing {
        Some(group) => (group.root.clone(), group.destination.clone()),
        None => {
            let location = store::location(global)?;
            (location.root, location.destination)
        }
    };

    // Prepare the bundle beside its destination before publishing it.
    fs::create_dir_all(&destination)?;
    let destination = destination.canonicalize()?;
    fs::create_dir_all(&root)?;
    let root = root.canonicalize()?;
    let scratch = tempfile::Builder::new()
        .prefix(".scrippo-install-")
        .tempdir_in(&destination)?;
    let content = scratch.path().join("content");
    let content_source = content.join("source");
    let hooks = prepare_bundle(&source, &root, &content, &selected)?;
    run_install_hooks(&content_source, &hooks, "pre-install")?;

    let manifest = Manifest {
        repository: origin.repository.clone(),
        tag: tag.clone(),
        commit: staged.commit.clone(),
        entries: selected
            .iter()
            .map(|item| ManifestEntry {
                name: item.installed_name.clone(),
                original_name: item.original_name.clone(),
                version: source::version_string(&item.entry.info.version),
                description: item.entry.info.description.clone(),
                author: item.entry.info.metadata.author.clone(),
                license: item.entry.info.metadata.license.clone(),
                repository: item.entry.info.metadata.repository.clone(),
                autoload: item.entry.info.metadata.autoload,
                source: item.entry.relative.to_string_lossy().into_owned(),
            })
            .collect(),
        registry: origin.registry.clone(),
        destination: store::relative_path(&root, &destination)
            .to_string_lossy()
            .into_owned(),
    };
    store::write_manifest_at(&content, &manifest)?;

    // Publish. Cooperating installers serialize on a lock directory per destination, and each
    // public link is created with no-clobber semantics. A failure rolls back everything this
    // run created and restores whatever it replaced.
    let lock = destination.join(".scrippo-install.lock");
    fs::create_dir(&lock).context("another install is publishing here (or .scrippo-install.lock remains from an interrupted process)")?;
    let _lock = LockDir(lock);

    let mut publication = Publication {
        files: Vec::new(),
        repository: None,
        backups: Vec::new(),
        committed: false,
    };
    if let Some(group) = replacing {
        let backup = scratch.path().join("previous");
        fs::create_dir_all(&backup)?;
        let old_dir = group.dir.clone();
        let moved = backup.join("group");
        fs::rename(&old_dir, &moved)
            .with_context(|| format!("failed to move aside {}", old_dir.display()))?;
        publication.backups.push((old_dir, moved));
        for entry in &group.manifest.entries {
            let public = group.public_file(&entry.name);
            if fs::symlink_metadata(&public).is_ok() {
                let moved = backup.join(format!("link-{}", entry.name));
                fs::rename(&public, &moved)?;
                publication.backups.push((public, moved));
            }
        }
    }

    for item in &selected {
        for ext in ["scrippo", "bash"] {
            let path = destination.join(format!("{}.{ext}", item.installed_name));
            if fs::symlink_metadata(&path).is_ok() {
                bail!(
                    "destination already exists: {} (use `bloat update {}` to upgrade)",
                    path.display(),
                    item.installed_name
                );
            }
        }
    }

    // An older package group and script group may share an id; updating moves both here.
    let mut repo_dir = store::group_dir(&root, &repo_id);
    if replacing.is_some() {
        let mut number = 2;
        while repo_dir.exists() {
            repo_dir = store::group_dir(&root, &format!("{repo_id}-{number}"));
            number += 1;
        }
    }
    fs::create_dir_all(repo_dir.parent().unwrap())?;
    fs::create_dir(&repo_dir).context("already installed at this destination")?;
    publication.repository = Some(repo_dir.clone());
    fs::rename(&content, repo_dir.join("content"))?;
    for item in &selected {
        let stored = repo_dir.join("content/source").join(&item.entry.relative);
        let public = destination.join(format!("{}.scrippo", item.installed_name));
        file_link(&store::relative_path(&destination, &stored), &public)?;
        publication.files.push(public);
    }

    run_install_hooks(&repo_dir.join("content/source"), &hooks, "post-install")?;

    publication.committed = true;
    Ok(Outcome::Installed(Installed {
        tag,
        commit: staged.commit,
        entries: selected
            .iter()
            .map(|item| {
                (
                    item.installed_name.clone(),
                    source::version_string(&item.entry.info.version),
                )
            })
            .collect(),
        files: publication.files.clone(),
        replaced: replacing.map(|group| group.manifest.tag.clone()),
    }))
}

fn directory_tag(entries: &[PlannedEntry]) -> Result<String> {
    let version = &entries[0].entry.info.version;
    if entries
        .iter()
        .any(|item| &item.entry.info.version != version)
    {
        bail!("directory entries must share one @info version when --tag is omitted");
    }
    Ok(source::version_string(version))
}

struct InstallHook {
    entry: PathBuf,
    phase: String,
    bash: String,
}

fn prepare_bundle(
    source: &Path,
    root: &Path,
    content: &Path,
    entries: &[PlannedEntry],
) -> Result<Vec<InstallHook>> {
    let compiled = content.join("compiled");
    fs::create_dir_all(&compiled)?;
    let mut files = BTreeSet::new();
    let mut hooks = Vec::new();
    for item in entries {
        let entry = &item.entry;
        let file = source.join(&entry.relative);
        let program = scriptopotamus::parse::parse_file(&file)?;
        for stmt in &program.body {
            let Stmt::Hook { name, body, .. } = stmt else {
                continue;
            };
            if !scriptopotamus::parse::is_install_hook(name) {
                continue;
            }
            // Hooks inherit the entry's top-level imports and may import their own files.
            let mut script: Vec<_> = program
                .body
                .iter()
                .filter(|stmt| matches!(stmt, Stmt::MacroCall { name, .. } if name == "import"))
                .cloned()
                .collect();
            script.extend(body.iter().cloned());
            let hook =
                scriptopotamus::compile_for_install(&file, Program { body: script }, source, root)
                    .with_context(|| {
                        format!(
                            "failed to compile @hook {name} in {}",
                            entry.relative.display()
                        )
                    })?;
            files.extend(hook.imports);
            hooks.push(InstallHook {
                entry: entry.relative.clone(),
                phase: name.clone(),
                bash: hook.bash,
            });
        }
        let program = scriptopotamus::compile_for_install(&file, program, source, root)
            .with_context(|| format!("failed to compile {}", entry.relative.display()))?;
        write_compiled(
            &compiled.join(format!("{}.bash", item.installed_name)),
            &entry.relative,
            &program.bash,
        )?;
        files.extend(program.imports);
        files.insert(entry.relative.clone());
    }
    for relative in files {
        let target = content.join("source").join(&relative);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::copy(source.join(&relative), &target)
            .with_context(|| format!("failed to copy {}", relative.display()))?;
    }
    Ok(hooks)
}

fn write_compiled(path: &Path, entry: &Path, bash: &str) -> Result<()> {
    let shebang = "#!/usr/bin/env bash\n";
    let body = bash.strip_prefix(shebang).unwrap_or(bash);
    // Set the original file for here and config, even when the bundle has moved.
    let mut output = shebang.as_bytes().to_vec();
    output.extend_from_slice(
        br#"_SCRIPPO_FILE=$(CDPATH='' cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../source" && pwd -P)/'"#,
    );
    for (index, part) in entry.iter().enumerate() {
        if index > 0 {
            output.push(b'/');
        }
        for &byte in part.as_encoded_bytes() {
            if byte == b'\'' {
                output.extend_from_slice(br"'\''");
            } else {
                output.push(byte);
            }
        }
    }
    output.extend_from_slice(b"' || exit 1\nexport _SCRIPPO_FILE\n");
    output.extend_from_slice(body.as_bytes());
    fs::write(path, output)?;
    source::checked(Command::new("bash").arg("-n").arg(path))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn run_install_hooks(source: &Path, hooks: &[InstallHook], phase: &str) -> Result<()> {
    for hook in hooks.iter().filter(|hook| hook.phase == phase) {
        run_hook_script(
            &source.join(&hook.entry),
            &hook.entry,
            source,
            phase,
            &hook.bash,
        )?;
    }
    Ok(())
}

fn run_hook_script(
    file: &Path,
    relative: &Path,
    source: &Path,
    phase: &str,
    bash: &str,
) -> Result<()> {
    let tmp = tempfile::Builder::new()
        .prefix(&format!("scrippo-{phase}-"))
        .suffix(".bash")
        .tempfile()
        .context("failed to create install hook temp file")?;
    fs::write(tmp.path(), bash.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o755))?;
    }
    let status = Command::new("bash")
        .env("_SCRIPPO_FILE", file)
        .current_dir(source)
        .arg(tmp.path())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("failed to run @hook {phase} in {}", relative.display()))?;
    if !status.success() {
        bail!(
            "@hook {phase} in {} failed{}",
            relative.display(),
            status
                .code()
                .map(|code| format!(" (exit {code})"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn file_link(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, destination)
}

#[cfg(windows)]
fn file_link(source: &Path, destination: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(source, destination)
}

struct LockDir(PathBuf);
impl Drop for LockDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

struct Publication {
    files: Vec<PathBuf>,
    /// Set once this run has created the directory, so rollback never removes someone else's.
    repository: Option<PathBuf>,
    /// `(original, moved-aside)` paths of what an update replaced.
    backups: Vec<(PathBuf, PathBuf)>,
    committed: bool,
}

impl Drop for Publication {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for file in &self.files {
            let _ = fs::remove_file(file);
        }
        if let Some(repository) = &self.repository {
            let _ = fs::remove_dir_all(repository);
        }
        for (original, moved) in self.backups.iter().rev() {
            let _ = fs::rename(moved, original);
        }
    }
}
