//! Browsing a registry: a Git repository (or directory) of `.scrippo` files whose `@info`
//! names and versions them, resolved by exact path (`<name>/<name>.scrippo` or `<dir>/<name>.scrippo`).
use crate::source::{self, Entry, Revision};
use anyhow::Result;
use std::path::{Path, PathBuf};

pub struct Fetched {
    // Keeps the staged files alive.
    _temp: tempfile::TempDir,
    root: PathBuf,
    files: Vec<PathBuf>,
    pub commit: String,
}

/// Fetch the registry's default branch so exact package paths can be inspected.
pub fn fetch(registry: &str) -> Result<Fetched> {
    let temp = tempfile::Builder::new().prefix("bloat-registry-").tempdir()?;
    let root = temp.path().join("source");
    std::fs::create_dir_all(&root)?;
    let repository = source::normalize_repository(registry);
    let staged = source::stage(&repository, &Revision::Head, temp.path(), &root)?;
    Ok(Fetched {
        _temp: temp,
        root,
        files: staged.files,
        commit: staged.commit,
    })
}

impl Fetched {
    pub fn find_exact(&self, spec: &str) -> Result<Option<Entry>> {
        source::select_registry_entry(&self.root, &self.files, spec)
    }
}

pub fn relative_dir(entry: &Entry) -> &Path {
    entry.relative.parent().unwrap_or(Path::new(""))
}
