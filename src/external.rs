//! Only a repository-local opt-in may translate a historical .worktrees entry.
//! Git keeps its original registration. All commands use the physical path.
use crate::domain::{RepoRoot, Worktree};
use crate::error::{AppError, Result};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirectoryIdentity {
    alias: (u64, u64),
    root: (u64, u64),
    checkout: (u64, u64),
    registration: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    alias: PathBuf,
    root: PathBuf,
    alias_id: (u64, u64),
    root_id: (u64, u64),
}

fn invalid() -> AppError {
    AppError::conflict("unsafe .worktrees symlink or checkout: verify the owner and local wt.externalWorktrees setting")
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

// An isolated Linux build can have an unmapped owner on /. A direct
// child mount cannot be renamed or unlinked through that parent. Require
// distinct kernel mount IDs and still check the mounted directory itself.
#[cfg(target_os = "linux")]
fn root_child_is_mount(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    fn mount_id(dir: &Path) -> Option<u64> {
        let file = std::fs::File::open(dir).ok()?;
        let info =
            std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd())).ok()?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
    }
    let child = path
        .ancestors()
        .find(|p| p.parent() == Some(Path::new("/")));
    matches!((mount_id(Path::new("/")),child.and_then(mount_id)), (Some(a),Some(b)) if a != b)
}

// An owner-only leaf is insufficient if someone else can rename its parent.
// Allow sticky temporary directories containing our own entries.
#[cfg(unix)]
fn check_parents(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    for ancestor in path.ancestors().skip(1) {
        let m = ancestor.symlink_metadata().map_err(|_| invalid())?;
        #[cfg(target_os = "linux")]
        if ancestor == Path::new("/") && m.uid() != 0 && root_child_is_mount(path) {
            break;
        }
        if !m.is_dir()
            || (m.uid() != 0 && m.uid() != effective_uid())
            || (m.mode() & 0o022 != 0 && m.mode() & 0o1000 == 0)
        {
            return Err(invalid());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn owned(path: &Path, link: bool) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().map_err(|_| invalid())?;
    if m.uid() != effective_uid()
        || (link && !m.is_symlink())
        || (!link && (!m.is_dir() || m.mode() & 0o022 != 0))
    {
        return Err(invalid());
    }
    Ok((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn owned(_path: &Path, _link: bool) -> Result<(u64, u64)> {
    Err(invalid())
}

#[cfg(unix)]
fn trusted_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let m = path.symlink_metadata().map_err(|_| invalid())?;
    if !m.is_file() || m.uid() != effective_uid() || m.mode() & 0o022 != 0 {
        return Err(invalid());
    }
    Ok(())
}

impl Layout {
    pub fn read(repo: &RepoRoot) -> Result<Option<Self>> {
        let alias = repo.worktrees_dir();
        let mut cmd = std::process::Command::new("git");
        crate::git::sanitize_git_environment(&mut cmd);
        let output = cmd
            .current_dir(repo.as_ref())
            .args([
                "config",
                "--local",
                "--no-includes",
                "--null",
                "--get-all",
                "wt.externalWorktrees",
            ])
            .output()
            .map_err(|_| invalid())?;
        if output.status.code() == Some(1) && !alias.is_symlink() {
            return Ok(None);
        }
        if !output.status.success() {
            return Err(invalid());
        }
        let value = std::str::from_utf8(&output.stdout)
            .map_err(|_| invalid())?
            .strip_suffix('\0')
            .ok_or_else(invalid)?;
        let root = PathBuf::from(value);
        let alias_id = owned(&alias, true)?;
        if !root.is_absolute()
            || root.starts_with(repo.as_ref())
            || repo.starts_with(&root)
            || root.canonicalize().map_err(|_| invalid())?.as_os_str() != root.as_os_str()
            || alias.read_link().map_err(|_| invalid())?.as_os_str() != root.as_os_str()
        {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            check_parents(repo.as_ref())?;
            check_parents(&root)?;
        }
        owned(repo.as_ref(), false)?;
        let root_id = owned(&root, false)?;
        Ok(Some(Self {
            alias,
            root,
            alias_id,
            root_id,
        }))
    }

    pub fn dir(&self) -> &Path {
        &self.root
    }

    pub fn resolve(&self, entries: &mut [Worktree]) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            if entry.path.starts_with(&self.root) && entry.path.parent() != Some(&self.root) {
                return Err(invalid());
            }
            if entry.path.starts_with(&self.alias) && entry.path.parent() != Some(&self.alias) {
                return Err(invalid());
            }
            if entry.path.parent() == Some(&self.alias) {
                entry.path = self.root.join(entry.path.file_name().ok_or_else(invalid)?);
            }
            if entry.path.parent() == Some(&self.root) {
                owned(&entry.path, false)?;
                #[cfg(unix)]
                trusted_file(&entry.path.join(".git"))?;
            }
            if !seen.insert(entry.path.clone()) {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn identity(
        &self,
        path: &Path,
        link: &Path,
        admin: &Path,
    ) -> Result<Option<DirectoryIdentity>> {
        if path.parent() != Some(&self.root) {
            return Ok(None);
        }
        let original = self
            .alias
            .join(path.file_name().ok_or_else(invalid)?)
            .join(".git");
        if link != original && link != path.join(".git") {
            return Err(invalid());
        }
        #[cfg(unix)]
        {
            check_parents(admin)?;
            owned(admin, false)?;
            trusted_file(&path.join(".git"))?;
            for name in ["gitdir", "HEAD", "commondir"] {
                trusted_file(&admin.join(name))?;
            }
        }
        #[cfg(not(unix))]
        let _ = admin;
        Ok(Some(DirectoryIdentity {
            alias: self.alias_id,
            root: self.root_id,
            checkout: owned(path, false)?,
            registration: link.to_owned(),
        }))
    }
}
