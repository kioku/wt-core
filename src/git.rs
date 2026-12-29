use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command as Cmd;
use std::process::Stdio;

use crate::domain::{BranchName, RepoRoot, Worktree, WorktreeStats};
use crate::error::{AppError, Result};
use crate::external::{DirectoryIdentity, Layout};
use crate::operation_state;

/// Environment variables that can leak from parent git processes (e.g. hooks)
/// and interfere with our subprocess calls.
const GIT_ENV_OVERRIDES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    // Git also accepts the exact spelling without a suffix for a config file.
    "GIT_CONFIG",
];

static POLICY: std::sync::OnceLock<(bool, Option<std::time::Duration>)> =
    std::sync::OnceLock::new();

pub fn configure(non_interactive: bool, timeout_ms: Option<u64>) {
    let _ = POLICY.set((
        non_interactive,
        timeout_ms.map(std::time::Duration::from_millis),
    ));
}

pub fn non_interactive() -> bool {
    POLICY.get().is_some_and(|p| p.0)
}

pub(crate) fn sanitize_git_environment(cmd: &mut Cmd) {
    clear_git_context(cmd);
    if non_interactive() {
        cmd.env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .env("GCM_INTERACTIVE", "never");
    }
}

/// Remove inherited Git context and configuration injection from a child.
///
/// Git hooks and wrapper callers can set `GIT_CONFIG_COUNT` together with
/// `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`, or `GIT_CONFIG_PARAMETERS`, to
/// inject arbitrary configuration into a child. Remove the complete dynamic
/// family rather than guessing which numbered variables are present.
pub(crate) fn clear_git_context(cmd: &mut Cmd) {
    for var in GIT_ENV_OVERRIDES {
        cmd.env_remove(var);
    }
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        #[cfg(windows)]
        let is_config_override = name
            .get(.."GIT_CONFIG_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_CONFIG_"));
        #[cfg(not(windows))]
        let is_config_override = name.starts_with("GIT_CONFIG_");
        if is_config_override {
            cmd.env_remove(key);
        }
    }
}

/// Run a git command and return stdout on success.
///
/// Clears inherited `GIT_*` environment variables that could redirect
/// operations to the wrong repository (common when invoked from git hooks).
fn git(args: &[&str], cwd: &Path) -> Result<String> {
    git_command(args, cwd, None)
}

/// Run a lifecycle Git command whose hooks must retain the lifecycle lock if
/// `wt-core` is terminated while Git is still running.
fn git_with_lifecycle_lock(
    args: &[&str],
    cwd: &Path,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<String> {
    git_command(args, cwd, Some(lifecycle_lock))
}

fn lifecycle_output_with_stdin(
    command: &mut Cmd,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
    input: &[u8],
) -> io::Result<std::process::Output> {
    #[cfg(unix)]
    {
        command.stdin(Stdio::piped());
        let mut child = lifecycle_lock.spawn_child(command)?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input)?;
        }
        child.wait_with_output()
    }

    #[cfg(not(unix))]
    {
        let _ = lifecycle_lock;
        command.stdin(Stdio::piped());
        let mut child = command.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input)?;
        }
        child.wait_with_output()
    }
}

fn git_command(
    args: &[&str],
    cwd: &Path,
    lifecycle_lock: Option<&operation_state::MergeLifecycleLock>,
) -> Result<String> {
    let mut cmd = Cmd::new("git");
    cmd.args(args).current_dir(cwd);
    sanitize_git_environment(&mut cmd);

    let output = match (args.first(), lifecycle_lock, POLICY.get().and_then(|p| p.1)) {
        (Some(&"ls-remote"), None, Some(timeout)) => probe_output(&mut cmd, timeout),
        _ => lifecycle_output(&mut cmd, lifecycle_lock),
    }
    .map_err(|e| AppError::git(format!("failed to run git: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = stderr.trim().to_string();
        return Err(classify_git_error(msg));
    }

    if args == ["worktree", "list", "--porcelain", "-z"] || args.contains(&"--path-format=absolute")
    {
        return String::from_utf8(output.stdout)
            .map_err(|_| AppError::conflict("cannot represent non-UTF-8 Git registration"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

// Keep pipes held by a slow transport from blocking the deadline. The
// publication check only consumes stdout and never exposes transport errors.
fn probe_output(
    command: &mut Cmd,
    timeout: std::time::Duration,
) -> io::Result<std::process::Output> {
    let mut file = tempfile::tempfile()?;
    command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    let start = std::time::Instant::now();
    let mut child = command.spawn()?;
    loop {
        if let Some(status) = child.try_wait()? {
            file.rewind()?;
            let mut stdout = Vec::new();
            file.read_to_end(&mut stdout)?;
            return Ok(std::process::Output {
                status,
                stdout,
                stderr: Vec::new(),
            });
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            #[cfg(unix)]
            {
                use rustix::process::{kill_process_group, Pid, Signal};
                // This unreaped child leads the group created for this probe.
                let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
            }
            let _ = child.kill();
            child.wait()?;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "remote probe timed out",
            ));
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(10)));
    }
}

fn lifecycle_output(
    command: &mut Cmd,
    lifecycle_lock: Option<&operation_state::MergeLifecycleLock>,
) -> io::Result<std::process::Output> {
    #[cfg(unix)]
    {
        match lifecycle_lock {
            Some(lock) => lock.output(command),
            None => command.output(),
        }
    }

    #[cfg(not(unix))]
    {
        let _ = lifecycle_lock;
        command.output()
    }
}

/// Inspect git stderr to map known error patterns to the correct exit code.
fn classify_git_error(msg: String) -> AppError {
    let lower = msg.to_lowercase();

    if lower.contains("not a git repository") {
        return AppError::not_a_repo(msg);
    }

    if lower.contains("modified or untracked files") {
        return AppError::conflict(msg).with_reason("dirty");
    }

    if lower.contains("unmerged")
        || lower.contains("modified")
        || lower.contains("dirty")
        || lower.contains("already exists")
        || lower.contains("already checked out")
        || lower.contains("is not fully merged")
        || lower.contains("merge conflict")
        || lower.contains("automatic merge failed")
    {
        return AppError::conflict(msg);
    }

    AppError::git(msg)
}

/// Resolve the main repository root from a starting path.
///
/// Uses `--git-common-dir` so this returns the main worktree root even
/// when invoked from inside a linked worktree.
pub fn repo_root(start: &Path) -> Result<RepoRoot> {
    // The first field is fixed, so the common directory may contain newlines.
    let invalid = || AppError::not_a_repo(format!("not a git repository: {}", start.display()));
    let output = git(
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--path-format=absolute",
            "--git-common-dir",
        ],
        start,
    )
    .map_err(|_| invalid())?;
    let (inside, common) = output.split_once('\n').ok_or_else(invalid)?;
    if inside.trim_end() != "true" {
        return Err(invalid());
    }
    let common = common.trim_end_matches(['\r', '\n']);
    let path = dunce::canonicalize(common).map_err(|_| invalid())?;
    // Submodules and separate Git directories can store metadata inside
    // another repository. Running Git from its parent could select that repository.
    if path.file_name() != Some(std::ffi::OsStr::new(".git")) {
        return Err(AppError::not_a_repo(
            "cannot infer the main worktree from a separate Git directory or submodule".to_string(),
        ));
    }
    path.parent()
        .map(|root| RepoRoot(root.to_owned()))
        .ok_or_else(invalid)
}

/// List all worktrees via `git worktree list --porcelain` without mutation.
pub fn list_worktrees(repo: &RepoRoot) -> Result<Vec<Worktree>> {
    list_worktrees_readonly(repo)
}

/// List worktrees without pruning Git's worktree metadata.
///
/// Merge preflight and `--inspect` use this variant so inspection never
/// changes repository state, including stale-worktree administrative files.
pub fn list_worktrees_readonly(repo: &RepoRoot) -> Result<Vec<Worktree>> {
    let raw = git(&["worktree", "list", "--porcelain", "-z"], repo.as_ref())?;
    let mut entries = parse_worktree_porcelain(&raw, repo)?;
    if let Some(layout) = Layout::read(repo)? {
        layout.resolve(&mut entries)?;
        for entry in entries
            .iter()
            .filter(|wt| wt.path.parent() == Some(layout.dir()))
        {
            capture_worktree_identity(repo, entry)?;
        }
    }
    Ok(entries)
}

/// Read-only consumers share a single pass over external registrations.
/// Operations that use a checkout still verify the selected entry separately.
pub fn registration_snapshot(repo: &RepoRoot) -> Result<Vec<Worktree>> {
    navigation_entries(repo, false).map(|(entries, _)| entries)
}

// Keep small reads serial. For larger sets, check independent filesystem
// entries with the same worker limit as list stats. Join in registration
// order so callers see a deterministic failure.
fn check_entries<T: Sync>(entries: &[T], check: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    if entries.len() < 64 {
        return entries.iter().try_for_each(check);
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        for group in entries.chunks(entries.len().div_ceil(workers)) {
            let check = &check;
            jobs.push(scope.spawn(move || group.iter().try_for_each(check)));
        }
        for job in jobs {
            job.join()
                .map_err(|_| AppError::conflict("registration check failed"))??;
        }
        Ok(())
    })
}

/// Check reciprocal links in one pass. A directory can exist but contain
/// a different checkout. Missing ordinary paths remain doctor diagnostics.
pub fn navigation_entries(
    repo: &RepoRoot,
    doctor: bool,
) -> Result<(Vec<Worktree>, Option<Layout>)> {
    let raw = git(&["worktree", "list", "--porcelain", "-z"], repo.as_ref())?;
    let mut entries = parse_worktree_porcelain(&raw, repo)?;
    // The display parser deduplicates paths. Never authorize a checkout
    // using an ambiguous registration, even when both branches agree.
    if raw
        .split("\0\0")
        .filter(|block| block.starts_with("worktree "))
        .count()
        != entries.len()
    {
        return Err(AppError::conflict(
            "duplicate or unsupported worktree registration",
        ));
    }
    let layout = Layout::read(repo)?;
    if let Some(layout) = &layout {
        layout.resolve(&mut entries)?;
    }
    let linked = entries
        .iter()
        .filter(|w| {
            !w.is_main
                && ((doctor && w.path.is_dir())
                    || layout
                        .as_ref()
                        .is_some_and(|l| w.path.parent() == Some(l.dir())))
        })
        .collect::<Vec<_>>();
    if linked.is_empty() {
        return Ok((entries, layout));
    }
    let common = canonical_git_path(repo.as_ref(), "--git-common-dir")?;
    let index = registration_index(&common)?;
    check_entries(&linked, |entry| {
        let file = entry.path.join(".git");
        let invalid = || {
            AppError::conflict(format!(
                "checkout '{}' does not match its Git registration; inspect the worktree and its admin link",
                entry.path.display()
            ))
        };
        let Some([admin]) = index
            .get(&file.canonicalize().map_err(|_| invalid())?)
            .map(Vec::as_slice)
        else {
            return Err(invalid());
        };
        if !matches_registration(entry, admin, &common, layout.as_ref())? {
            return Err(invalid());
        }
        Ok(())
    })?;
    Ok((entries, layout))
}

fn matches_registration(
    entry: &Worktree,
    admin: &Path,
    common: &Path,
    layout: Option<&Layout>,
) -> Result<bool> {
    let file = entry.path.join(".git");
    if has_symlink_component(&file)
        || !file.is_file()
        || admin.parent() != Some(common.join("worktrees").as_path())
    {
        return Ok(false);
    }
    let read = |p: &Path| {
        fs::read_to_string(p).map_err(|_| {
            AppError::conflict(format!("cannot verify Git metadata '{}'", p.display()))
        })
    };
    let link = read(&file)?;
    let Some(value) = link.strip_prefix("gitdir:") else {
        return Ok(false);
    };
    let dest = resolve_admin_link(&entry.path, value.trim());
    if has_symlink_component(&dest) || dest.canonicalize().ok().as_deref() != Some(admin) {
        return Ok(false);
    }
    let back = resolve_admin_link(admin, read(&admin.join("gitdir"))?.trim());
    if let Some(layout) = layout {
        layout.identity(&entry.path, &back, admin)?;
    }
    let owner = resolve_admin_link(admin, read(&admin.join("commondir"))?.trim());
    let head = read(&admin.join("HEAD"))?;
    Ok(owner.canonicalize().ok().as_deref() == Some(common)
        && back
            .canonicalize()
            .is_ok_and(|p| file.canonicalize().is_ok_and(|f| f == p))
        && match &entry.branch {
            Some(b) => head.trim() == format!("ref: refs/heads/{b}"),
            None => head.trim() == entry.commit,
        })
}

/// Prune stale Git worktree metadata while retaining the lifecycle child lease.
/// Callers must already own the repository lifecycle lock before invoking this
/// mutating operation.
pub fn prune_worktree_metadata_with_lifecycle_lock(
    repo: &RepoRoot,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    // A missing external directory is not evidence that a checkout was retired.
    if Layout::read(repo)?.is_some() {
        return Ok(());
    }
    git_with_lifecycle_lock(&["worktree", "prune"], repo.as_ref(), lifecycle_lock).map(|_| ())
}

/// A raw worktree entry parsed from porcelain lines.
struct RawEntry {
    path: PathBuf,
    commit: String,
    branch: Option<String>,
    is_bare: bool,
    locked: bool,
    git_prunable: bool,
}

/// Parse a single porcelain block (lines between blank separators).
fn parse_porcelain_block(block: &str) -> Option<RawEntry> {
    let mut path: Option<PathBuf> = None;
    let mut commit = String::new();
    let mut branch = None;
    let mut is_bare = false;
    let mut locked = false;
    let mut git_prunable = false;

    for line in block.split('\0') {
        locked |= line == "locked" || line.starts_with("locked ");
        git_prunable |= line == "prunable" || line.starts_with("prunable ");
        apply_porcelain_line(line, &mut path, &mut commit, &mut branch, &mut is_bare);
    }

    path.map(|p| RawEntry {
        path: p,
        commit,
        branch,
        is_bare,
        locked,
        git_prunable,
    })
}

fn apply_porcelain_line(
    line: &str,
    path: &mut Option<PathBuf>,
    commit: &mut String,
    branch: &mut Option<String>,
    is_bare: &mut bool,
) {
    if let Some(p) = line.strip_prefix("worktree ") {
        *path = Some(PathBuf::from(p));
        return;
    }
    if let Some(h) = line.strip_prefix("HEAD ") {
        *commit = h.to_string();
        return;
    }
    if let Some(b) = line.strip_prefix("branch ") {
        *branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        return;
    }
    if line == "bare" {
        *is_bare = true;
    }
}

/// Parse porcelain output from `git worktree list --porcelain`.
///
/// The first entry in `git worktree list` is always the main worktree
/// (per Git spec), so we use index position rather than path comparison
/// to set `is_main`.  This avoids mismatches when paths differ in
/// canonicalization (e.g. symlinks).
fn parse_worktree_porcelain(raw: &str, _repo: &RepoRoot) -> Result<Vec<Worktree>> {
    let blocks: Vec<&str> = raw.split("\0\0").collect();
    let mut seen_paths = HashSet::new();

    let worktrees = blocks
        .iter()
        .filter_map(|block| parse_porcelain_block(block))
        .filter(|entry| !entry.is_bare)
        .filter(|entry| seen_paths.insert(entry.path.clone()))
        .enumerate()
        .map(|(idx, entry)| Worktree {
            path: entry.path,
            branch: entry.branch,
            commit: entry.commit,
            is_main: idx == 0,
            locked: entry.locked,
            git_prunable: entry.git_prunable,
        })
        .collect();

    Ok(worktrees)
}

/// Add a new worktree while retaining the lifecycle child lease.
pub fn add_worktree(
    repo: &RepoRoot,
    dir: &Path,
    branch: &BranchName,
    base: Option<&str>,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let base_rev = base.unwrap_or("HEAD");
    let branch_str = branch.as_str();
    let mut args = vec!["worktree", "add", "-b", branch_str];
    let dir_str = dir.display().to_string();
    args.push(&dir_str);
    args.push(base_rev);

    git_with_lifecycle_lock(&args, repo.as_ref(), lifecycle_lock)?;
    Ok(())
}

/// Remove a worktree directory while retaining the lifecycle child lease.
pub fn remove_worktree(
    repo: &RepoRoot,
    dir: &Path,
    force: bool,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    // Windows holds a non-deletable handle to the process working directory.
    // Selection/identity checks are complete before reaching this boundary;
    // leave the source so Git can remove it when invoked from inside it.
    #[cfg(windows)]
    std::env::set_current_dir(repo.as_ref())
        .map_err(|error| AppError::git(format!("cannot leave worktree before removal: {error}")))?;
    let dir_str = dir.display().to_string();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&dir_str);

    git_with_lifecycle_lock(&args, repo.as_ref(), lifecycle_lock)?;
    Ok(())
}

/// Delete a branch only if its ref still has the planned object ID.
///
/// Git's porcelain branch deletion refuses a branch checked out in any
/// worktree, while a raw `update-ref -d` does not. Reproduce that protection
/// at the same boundary as the explicit ref transaction: first reject a
/// registered checkout, then ask `update-ref --stdin` to verify and delete
/// the exact planned OID in one transaction. The transaction is still a CAS
/// if a writer moves the branch after the worktree listing.
pub fn delete_branch_at_cas(
    path: &Path,
    branch: &BranchName,
    force: bool,
    expected_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    if !force && !git_success(&["merge-base", "--is-ancestor", expected_oid, "HEAD"], path) {
        return Err(AppError::conflict(format!(
            "branch '{}' is not fully merged into the current destination",
            branch.as_str()
        )));
    }

    let worktrees = git(&["worktree", "list", "--porcelain", "-z"], path)
        .and_then(|raw| parse_worktree_porcelain(&raw, &RepoRoot(path.to_path_buf())))?;
    if let Some(worktree) = worktrees
        .iter()
        .find(|worktree| worktree.branch.as_deref() == Some(branch.as_str()))
    {
        return Err(AppError::conflict(format!(
            "cannot delete branch '{}' checked out at '{}'",
            branch.as_str(),
            worktree.path.display()
        )));
    }

    let reference = format!("refs/heads/{}", branch.as_str());
    run_update_ref_transaction(
        path,
        &format!("start\ndelete {reference} {expected_oid}\ncommit\n"),
        lifecycle_lock,
    )?;

    // A raw Git worktree add can register a checkout without changing the
    // branch ref after the preflight listing. Recheck after the CAS and repair
    // the only unsafe outcome (the deleted ref) before reporting success.
    let worktrees = git(&["worktree", "list", "--porcelain", "-z"], path)
        .and_then(|raw| parse_worktree_porcelain(&raw, &RepoRoot(path.to_path_buf())))?;
    if worktrees
        .iter()
        .any(|worktree| worktree.branch.as_deref() == Some(branch.as_str()))
    {
        restore_deleted_branch_if_missing(path, &reference, expected_oid, lifecycle_lock)?;
        return Err(AppError::conflict(format!(
            "cannot delete branch '{}' because it became checked out in another worktree",
            branch.as_str(),
        )));
    }
    Ok(())
}

fn restore_deleted_branch_if_missing(
    path: &Path,
    reference: &str,
    expected_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    if branch_oid_from_path(
        path,
        &BranchName::new(reference.trim_start_matches("refs/heads/")),
    )
    .is_none()
    {
        run_update_ref_transaction(
            path,
            &format!(
                "start\nupdate {reference} {expected_oid} 0000000000000000000000000000000000000000\ncommit\n"
            ),
            lifecycle_lock,
        )?;
    }
    Ok(())
}

/// Run a ref transaction while keeping all ref comparisons inside Git's
/// transaction protocol. This is used for both branch deletion and private
/// lifecycle markers; individual `update-ref` invocations would leave a
/// check/delete race.
fn run_update_ref_transaction(
    path: &Path,
    input: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let mut cmd = Cmd::new("git");
    cmd.args(["update-ref", "--stdin"])
        .current_dir(path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    sanitize_git_environment(&mut cmd);
    let output = lifecycle_output_with_stdin(&mut cmd, lifecycle_lock, input.as_bytes())
        .map_err(|error| AppError::git(format!("failed to run git update-ref: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(classify_git_error(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

/// Atomically verify that a local branch still has `expected_oid`.
/// Updating a ref to its current value still takes Git's ref transaction and
/// gives removal callers an immediate CAS boundary before path cleanup.
pub fn verify_branch_ref_cas(
    path: &Path,
    branch: &BranchName,
    expected_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    update_branch_ref_cas(path, branch, expected_oid, expected_oid, lifecycle_lock)
}

/// Update a local branch ref with an atomic old-value check.
pub fn update_branch_ref_cas(
    path: &Path,
    branch: &BranchName,
    new_oid: &str,
    expected_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let reference = format!("refs/heads/{}", branch.as_str());
    let mut cmd = Cmd::new("git");
    cmd.args(["update-ref", &reference, new_oid, expected_oid])
        .current_dir(path);
    sanitize_git_environment(&mut cmd);
    let output = lifecycle_output(&mut cmd, Some(lifecycle_lock))
        .map_err(|error| AppError::git(format!("failed to run git update-ref: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(classify_git_error(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ))
    }
}

/// An exclusive Git ref lock held while a continuation commits on a detached
/// worktree HEAD. Git treats the path as a ref lock, while the OS lock makes a
/// stale file recoverable after SIGKILL or Windows process termination: the
/// next owner can take the unlocked file, verify its private owner format, and
/// reuse it instead of requiring manual `.lock` removal.
pub struct BranchRefLock {
    path: PathBuf,
    file: Option<fs::File>,
}

impl BranchRefLock {
    fn release(&mut self) {
        if let Some(file) = self.file.take() {
            // Keep the handle alive while removing the path. A new wt-core
            // owner cannot observe an unlocked gap and Git never sees a stale
            // lock after a normal completion.
            let _ = fs::remove_file(&self.path);
            drop(file);
        }
    }
}

impl Drop for BranchRefLock {
    fn drop(&mut self) {
        self.release();
    }
}

const BRANCH_LOCK_HEADER: &str = "wt-core-branch-lock\n";

fn valid_branch_lock_owner(contents: &str) -> bool {
    let mut lines = contents.split('\n');
    let header = lines.next() == Some(BRANCH_LOCK_HEADER.trim_end_matches('\n'));
    let pid = lines
        .next()
        .and_then(|line| line.strip_prefix("pid="))
        .and_then(|pid| pid.parse::<u32>().ok())
        .is_some_and(|pid| pid > 0);
    header && pid && lines.next() == Some("") && lines.next().is_none()
}

pub fn acquire_branch_ref_lock(
    path: &Path,
    branch: &BranchName,
    expected_oid: &str,
) -> Result<BranchRefLock> {
    let lock_name = format!("refs/heads/{}.lock", branch.as_str());
    let lock_path = git_path(path, &lock_name)?;
    let file = open_recoverable_branch_lock(&lock_path)?;

    if branch_oid_from_path(path, branch).as_deref() != Some(expected_oid) {
        drop(file);
        let _ = fs::remove_file(&lock_path);
        return Err(AppError::conflict(
            "destination HEAD changed before continuation; managed state was preserved".to_string(),
        ));
    }

    Ok(BranchRefLock {
        path: lock_path,
        file: Some(file),
    })
}

fn open_recoverable_branch_lock(path: &Path) -> Result<fs::File> {
    let mut create = fs::OpenOptions::new();
    create.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        create.mode(0o600);
    }
    match create.open(path) {
        Ok(file) => {
            operation_state::try_lock_exclusive(&file).map_err(|error| {
                AppError::git(format!(
                    "cannot lock destination ref '{}': {error}",
                    path.display()
                ))
            })?;
            write_branch_lock_owner(&file)?;
            Ok(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path).map_err(|inspect| {
                AppError::conflict(format!(
                    "cannot inspect destination branch lock '{}': {inspect}",
                    path.display()
                ))
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(AppError::conflict(format!(
                    "destination branch lock '{}' is not a regular file",
                    path.display()
                )));
            }
            let mut open = fs::OpenOptions::new();
            open.read(true).write(true);
            let file = open.open(path).map_err(|inspect| {
                AppError::conflict(format!(
                    "cannot inspect destination branch lock '{}': {inspect}",
                    path.display()
                ))
            })?;
            if !operation_state::try_lock_exclusive(&file).map_err(|lock_error| {
                AppError::git(format!(
                    "cannot inspect destination branch lock '{}': {lock_error}",
                    path.display()
                ))
            })? {
                return Err(AppError::conflict(format!(
                    "destination branch ref is busy; retry after the Git writer finishes ({})",
                    path.display()
                )));
            }
            // Windows byte-range locks deny reads through separately opened
            // handles. Inspect the file through the handle holding our lock.
            let mut contents = String::new();
            let mut reader = &file;
            reader.read_to_string(&mut contents).map_err(|inspect| {
                AppError::conflict(format!(
                    "cannot inspect destination branch lock '{}': {inspect}",
                    path.display()
                ))
            })?;
            if !valid_branch_lock_owner(&contents) {
                return Err(AppError::conflict(format!(
                    "destination branch lock '{}' is not a valid wt-core lock; refusing to remove a native Git lock",
                    path.display()
                )));
            }
            write_branch_lock_owner(&file)?;
            Ok(file)
        }
        Err(error) => Err(AppError::conflict(format!(
            "cannot reserve destination branch '{}': {error}",
            path.display()
        ))),
    }
}

fn write_branch_lock_owner(file: &fs::File) -> Result<()> {
    let owner = format!("{BRANCH_LOCK_HEADER}pid={}\n", std::process::id());
    let mut writer = file.try_clone().map_err(|error| {
        AppError::git(format!("cannot duplicate destination ref lock: {error}"))
    })?;
    writer
        .set_len(0)
        .and_then(|_| writer.seek(SeekFrom::Start(0)))
        .and_then(|_| writer.write_all(owner.as_bytes()))
        .and_then(|_| writer.sync_all())
        .map_err(|error| {
            AppError::git(format!("cannot record destination ref lock owner: {error}"))
        })
}

/// Recover a stale wt-core ref lock left by an abruptly terminated
/// continuation. A live Git lock or another wt-core owner remains a hard
/// refusal; only the private OS-unlocked lock format is reusable.
pub fn recover_branch_ref_lock(path: &Path, branch: &BranchName, expected_oid: &str) -> Result<()> {
    let lock_name = format!("refs/heads/{}.lock", branch.as_str());
    let lock_path = git_path(path, &lock_name)?;
    if !lock_path.exists() {
        return Ok(());
    }
    let lock = acquire_branch_ref_lock(path, branch, expected_oid)?;
    drop(lock);
    Ok(())
}

fn branch_oid_from_path(path: &Path, branch: &BranchName) -> Option<String> {
    let reference = format!("refs/heads/{}^{{commit}}", branch.as_str());
    git(&["rev-parse", "--verify", &reference], path).ok()
}

/// Temporarily detach a worktree HEAD without changing its index or files.
/// `symbolic-ref --delete HEAD` intentionally rejects deleting the current
/// HEAD, so update the per-worktree HEAD file without dereferencing it.
pub fn detach_head(
    path: &Path,
    expected_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    git_with_lifecycle_lock(
        &["update-ref", "--no-deref", "HEAD", expected_oid],
        path,
        lifecycle_lock,
    )
    .map(|_| ())
}

/// Restore a worktree's symbolic HEAD after a detached continuation.
pub fn restore_head(
    path: &Path,
    branch: &BranchName,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let reference = format!("refs/heads/{}", branch.as_str());
    git_with_lifecycle_lock(&["symbolic-ref", "HEAD", &reference], path, lifecycle_lock).map(|_| ())
}

/// Install a preservation marker only if the branch still has `expected_oid`.
/// The branch verification and marker update share one Git ref transaction, so
/// a concurrent branch move can never make the marker authorize its newer tip.
pub fn mark_preserved_branch_at_cas(
    repo: &RepoRoot,
    branch: &BranchName,
    expected_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let marker = format!("refs/wt-core/preserved/{}", branch.as_str());
    let branch_ref = format!("refs/heads/{}", branch.as_str());
    run_update_ref_transaction(
        repo.as_ref(),
        &format!(
            "start\nverify {branch_ref} {expected_oid}\nupdate {marker} {expected_oid}\ncommit\n"
        ),
        lifecycle_lock,
    )
}

/// A branch preserved by `remove --keep-branch`, including its exact marker
/// object ID. The ID is intentionally retained through prune planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreservedBranch {
    pub name: String,
    pub oid: String,
}

/// List branches explicitly preserved by `remove --keep-branch`.
pub fn list_preserved_branches(repo: &RepoRoot) -> Result<Vec<PreservedBranch>> {
    let output = git(
        &[
            "for-each-ref",
            "--format=%(refname:strip=3)%09%(objectname)",
            "refs/wt-core/preserved/",
        ],
        repo.as_ref(),
    )?;

    Ok(output
        .lines()
        .filter_map(|line| {
            let (name, oid) = line.split_once('\t')?;
            Some(PreservedBranch {
                name: name.to_string(),
                oid: oid.to_string(),
            })
        })
        .collect())
}

/// Return the marker object ID for a preserved branch, if one exists.
pub fn preserved_branch_oid(repo: &RepoRoot, branch: &BranchName) -> Result<Option<String>> {
    Ok(list_preserved_branches(repo)?
        .into_iter()
        .find(|preserved| preserved.name == branch.as_str())
        .map(|preserved| preserved.oid))
}

/// Restore a marker only if it still contains the marker installed by this
/// operation. A failed cleanup must not overwrite a marker another lifecycle
/// owner created while the operation was unwinding.
pub fn restore_preserved_branch_at_cas(
    repo: &RepoRoot,
    branch: &BranchName,
    replacement_oid: &str,
    expected_marker_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let marker = format!("refs/wt-core/preserved/{}", branch.as_str());
    let input = format!("start\nupdate {marker} {replacement_oid} {expected_marker_oid}\ncommit\n");
    run_update_ref_transaction(repo.as_ref(), &input, lifecycle_lock)
}

/// Clear a lifecycle marker only if it still contains `expected_marker_oid`.
pub fn clear_preserved_branch_at_cas(
    repo: &RepoRoot,
    branch: &BranchName,
    expected_marker_oid: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let current = preserved_branch_oid(repo, branch)?;
    if current.is_none() {
        return Ok(());
    }
    if current.as_deref() != Some(expected_marker_oid) {
        return Err(AppError::conflict(format!(
            "preservation marker for branch '{}' changed before cleanup",
            branch.as_str()
        )));
    }
    let marker = format!("refs/wt-core/preserved/{}", branch.as_str());
    let input = format!("start\ndelete {marker} {expected_marker_oid}\ncommit\n");
    run_update_ref_transaction(repo.as_ref(), &input, lifecycle_lock)
}

/// Resolve the current object ID of a local branch.
pub fn branch_oid(repo: &RepoRoot, branch: &BranchName) -> Option<String> {
    let branch_ref = format!("refs/heads/{}^{{commit}}", branch.as_str());
    git(&["rev-parse", "--verify", &branch_ref], repo.as_ref()).ok()
}

/// Capture all local branch names pointing at an exact commit. Commit-only
/// prune targets use this snapshot so a branch that later moves is still
/// protected by name rather than being reclassified as a new candidate.
pub fn local_branches_at_oid(repo: &RepoRoot, oid: &str) -> Result<HashSet<String>> {
    let output = git(
        &[
            "for-each-ref",
            "--format=%(refname:strip=2)\t%(objectname)",
            "refs/heads/",
        ],
        repo.as_ref(),
    )?;
    Ok(output
        .lines()
        .filter_map(|line| {
            let (name, tip) = line.split_once('\t')?;
            (tip == oid).then_some(name.to_string())
        })
        .collect())
}

/// Resolve a revision to its peeled commit object ID.
pub fn resolve_commit(repo: &RepoRoot, revision: &str) -> Result<String> {
    let peeled = format!("{revision}^{{commit}}");
    git(&["rev-parse", "--verify", &peeled], repo.as_ref())
}

/// Return a canonical short remote-tracking ref (`origin/topic`) when the
/// supplied revision names one directly or through its full ref name.
pub fn remote_branch_revision(repo: &RepoRoot, revision: &str) -> Option<String> {
    let short = revision.strip_prefix("refs/remotes/").unwrap_or(revision);
    let reference = format!("refs/remotes/{short}^{{commit}}");
    git(&["rev-parse", "--verify", &reference], repo.as_ref())
        .ok()
        .map(|_| short.to_string())
}

/// Return the local branch corresponding to a canonical remote ref, if one
/// exists. A remote ref itself is not a local worktree target.
pub fn local_branch_for_remote(repo: &RepoRoot, remote_revision: &str) -> Option<String> {
    let (_, branch) = remote_revision.split_once('/')?;
    let branch_name = BranchName::new(branch);
    branch_exists(repo, &branch_name).then_some(branch.to_string())
}

/// Resolve `HEAD` to its checked-out local branch when it is symbolic.
pub fn current_branch(repo: &RepoRoot) -> Option<String> {
    current_branch_at_path(repo.as_ref())
}

pub fn current_branch_at_path(path: &Path) -> Option<String> {
    git(&["symbolic-ref", "--quiet", "HEAD"], path)
        .ok()?
        .strip_prefix("refs/heads/")
        .map(str::to_owned)
}

/// Run a git command and return true if it exits successfully.
///
/// Used for commands like `merge-base --is-ancestor` that communicate
/// their result via exit code rather than stdout.
fn git_success(args: &[&str], cwd: &Path) -> bool {
    let mut cmd = Cmd::new("git");
    cmd.args(args).current_dir(cwd);
    sanitize_git_environment(&mut cmd);

    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

/// Check whether `branch` is an ancestor of `mainline`.
///
/// Uses `git merge-base --is-ancestor <branch> <mainline>`.
/// Returns `true` if all commits on `branch` are reachable from `mainline`.
pub fn is_ancestor(repo: &RepoRoot, branch: &str, mainline: &str) -> bool {
    git_success(
        &["merge-base", "--is-ancestor", branch, mainline],
        repo.as_ref(),
    )
}

/// Run `git cherry <mainline> <branch>` and return true if every commit
/// is prefixed with `-`, meaning every patch has an equivalent in mainline
/// (covers rebase/cherry-pick merges).
///
/// Returns `false` if cherry produces no output or any line starts with `+`.
pub fn cherry(repo: &RepoRoot, mainline: &str, branch: &str) -> bool {
    match git(&["cherry", mainline, branch], repo.as_ref()) {
        Ok(output) => {
            let lines: Vec<&str> = output.lines().collect();
            !lines.is_empty() && lines.iter().all(|l| l.starts_with('-'))
        }
        Err(_) => false,
    }
}

/// Return whether the source and destination have equivalent content.
///
/// `git cherry` detects rebased and cherry-picked integrations, while an
/// exact tree comparison covers a squash merge whose combined commit is not
/// equivalent to any one source commit. This is deliberately conservative:
/// it never treats a branch as integrated merely because a commit message or
/// object name appears in the destination log.
pub fn patch_equivalent(repo: &RepoRoot, destination: &str, source: &str) -> bool {
    cherry(repo, destination, source)
        || git_success(
            &["diff", "--quiet", destination, source, "--"],
            repo.as_ref(),
        )
}

/// Try to resolve `refs/remotes/origin/HEAD` to a usable branch name.
///
/// Returns the local branch name if it exists, otherwise the full remote
/// ref (e.g. `origin/main`) so git commands can still resolve it.
fn resolve_origin_head(repo: &RepoRoot) -> Option<String> {
    let symref = git(&["symbolic-ref", "refs/remotes/origin/HEAD"], repo.as_ref()).ok()?;

    let symref = symref.strip_prefix("refs/remotes/")?.to_owned();
    let local = symref
        .strip_prefix("origin/")
        .unwrap_or(&symref)
        .to_string();
    let local_bn = BranchName::new(&local);

    if branch_exists(repo, &local_bn) {
        return Some(local);
    }
    Some(symref)
}

/// Auto-detect the mainline branch.
///
/// Resolution order:
/// 1. `refs/remotes/origin/HEAD` → resolve symbolic ref
/// 2. Local branch named `main`
/// 3. Local branch named `master`
/// 4. The main worktree's branch (first entry from `git worktree list`)
pub fn resolve_mainline(repo: &RepoRoot) -> Result<String> {
    resolve_mainline_with_worktree_listing(repo, true)
}

/// Resolve the mainline without pruning worktree metadata.
///
/// This is used by merge preflight because inspection must be read-only.
pub fn resolve_mainline_readonly(repo: &RepoRoot) -> Result<String> {
    resolve_mainline_with_worktree_listing(repo, false)
}

fn resolve_mainline_with_worktree_listing(repo: &RepoRoot, prune: bool) -> Result<String> {
    // 1. Try origin/HEAD — prefer the local branch name if it exists,
    //    otherwise use the full remote ref so git commands can resolve it
    //    even when there is no local tracking branch.
    if let Some(name) = resolve_origin_head(repo) {
        return Ok(name);
    }

    // 2. Check for local 'main'
    let main_name = BranchName::new("main");
    if branch_exists(repo, &main_name) {
        return Ok("main".to_string());
    }

    // 3. Check for local 'master'
    let master_name = BranchName::new("master");
    if branch_exists(repo, &master_name) {
        return Ok("master".to_string());
    }

    // 4. Fall back to main worktree's branch
    let worktrees = if prune {
        list_worktrees(repo)?
    } else {
        list_worktrees_readonly(repo)?
    };
    worktrees
        .iter()
        .find(|wt| wt.is_main)
        .and_then(|wt| wt.branch.clone())
        .ok_or_else(|| {
            AppError::git(
                "could not determine mainline branch; use --mainline to specify".to_string(),
            )
        })
}

/// Return the configured upstream ref for a checked-out branch.
///
/// `for-each-ref` reads branch configuration without requiring the upstream
/// object to exist. This keeps a configured-but-stale remote visible to
/// callers instead of misreporting it as a branch with no upstream.
pub fn branch_upstream(path: &Path, branch: &str) -> Result<Option<String>> {
    let branch_ref = format!("refs/heads/{branch}");
    let output = git(
        &["for-each-ref", "--format=%(upstream:short)", &branch_ref],
        path,
    )?;
    Ok((!output.is_empty()).then_some(output))
}

/// Return ahead and behind commit counts for a branch and its upstream.
///
/// The first value is commits the branch is behind; the second is commits it
/// is ahead, matching Git's `--left-right --count` ordering. `None` means the
/// configured upstream ref is unavailable locally; this is distinct from a
/// branch with no configured upstream.
pub fn upstream_counts(path: &Path, upstream: &str, branch: &str) -> Result<Option<(u32, u32)>> {
    if !git_success(&["rev-parse", "--verify", upstream], path) {
        return Ok(None);
    }

    let range = format!("{upstream}...refs/heads/{branch}");
    let output = git(&["rev-list", "--left-right", "--count", &range], path)?;
    let mut fields = output.split_whitespace();
    let behind = fields
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| AppError::git("failed to parse upstream behind count".to_string()))?;
    let ahead = fields
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| AppError::git("failed to parse upstream ahead count".to_string()))?;
    Ok(Some((ahead, behind)))
}

/// Compute a stable patch id for a revision range.
///
/// The caller can reverse the range endpoints when it needs to compare an
/// inverse patch. An empty diff has no patch id because it cannot prove that
/// any content was reverted.
fn diff_patch_id(path: &Path, from: &str, to: &str) -> Option<String> {
    let mut diff = Cmd::new("git");
    diff.args(["diff", "--binary", "--no-ext-diff", from, to, "--"])
        .current_dir(path)
        .stdout(Stdio::piped());
    sanitize_git_environment(&mut diff);
    let diff_output = diff.output().ok()?;
    if !diff_output.status.success() || diff_output.stdout.is_empty() {
        return None;
    }

    let mut patch_id = Cmd::new("git");
    patch_id.args(["patch-id", "--stable"]).current_dir(path);
    sanitize_git_environment(&mut patch_id);
    let mut child = patch_id
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(&diff_output.stdout).ok()?;
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }

    output
        .stdout
        .split(|byte| byte.is_ascii_whitespace())
        .find(|field| !field.is_empty())
        .map(|field| String::from_utf8_lossy(field).into_owned())
}

/// Confirm that a revert commit actually reverses the referenced commit.
///
/// Git's standard revert message is user-controlled, so the message alone is
/// not evidence. Compare the referenced commit's forward patch with the
/// revert commit's reverse patch; an empty or unrelated commit is rejected.
fn revert_reverses_commit(path: &Path, revert_commit: &str, reverted: &str) -> bool {
    let reverted_parent = format!("{reverted}^1");
    let revert_parent = format!("{revert_commit}^1");
    diff_patch_id(path, &reverted_parent, reverted).is_some_and(|original| {
        diff_patch_id(path, revert_commit, &revert_parent)
            .is_some_and(|inverse| original == inverse)
    })
}

/// Find a standard Git revert commit that refers to source history.
///
/// Git records the reverted object in the body as `This reverts commit ...`.
/// A marker alone is not enough: the reverted object must be in the
/// destination history, the revert commit must actually reverse the object's
/// tree diff, and either the object itself or (for a reverted merge) its second
/// parent must be reachable from `source`. This avoids warning for a revert
/// message that merely names an unrelated object.
pub fn reverted_source_commit(
    path: &Path,
    source: &str,
    destination: &str,
    source_was_merged: bool,
) -> Result<Option<String>> {
    // NUL separates both fields and records. Line separators can otherwise
    // become part of the next object ID, and messages may span many lines.
    let log = git(
        &[
            "log",
            "-z",
            "--format=%H%x00%B",
            "--fixed-strings",
            "--grep=This reverts commit ",
            destination,
        ],
        path,
    )?;
    if log.is_empty() {
        return Ok(None);
    }
    let common_base = if source_was_merged {
        None
    } else {
        git(&["merge-base", source, destination], path).ok()
    };
    let mut fields = log.split_terminator('\0');
    while let (Some(revert_commit), Some(message)) = (fields.next(), fields.next()) {
        let Some((_, tail)) = message.split_once("This reverts commit ") else {
            continue;
        };
        let reverted = tail
            .split(|c: char| !c.is_ascii_hexdigit())
            .next()
            .unwrap_or_default();
        if !full_oid(revert_commit) || !full_oid(reverted) || reverted.len() != revert_commit.len()
        {
            continue;
        }

        let reverted_parents = match git(&["show", "-s", "--format=%P", reverted], path) {
            Ok(parents) => parents,
            Err(_) => continue,
        };
        let parents: Vec<&str> = reverted_parents.split_whitespace().collect();
        let source_history_commit = parents
            .get(1)
            .copied()
            .filter(|second_parent| {
                git_success(
                    &["merge-base", "--is-ancestor", second_parent, source],
                    path,
                )
            })
            .unwrap_or(reverted);
        // Discard unrelated history before spawning diff and patch-id.
        if !git_success(
            &["merge-base", "--is-ancestor", source_history_commit, source],
            path,
        ) {
            continue;
        }
        if common_base.as_deref().is_some_and(|base| {
            git_success(
                &["merge-base", "--is-ancestor", source_history_commit, base],
                path,
            )
        }) {
            continue;
        }
        if git_success(
            &["merge-base", "--is-ancestor", reverted, destination],
            path,
        ) && revert_reverses_commit(path, revert_commit, reverted)
        {
            return Ok(Some(reverted.to_string()));
        }
    }

    Ok(None)
}

/// Keep the display name separate from the revision used by Git.
pub fn comparison_base(repo: &RepoRoot, against: Option<&str>) -> Result<(String, String)> {
    let base = match against {
        Some(rev) if !rev_exists(repo, rev) => {
            return Err(AppError::usage(format!(
                "base revision '{rev}' does not exist"
            )))
        }
        Some(rev) => return Ok((rev.to_owned(), rev.to_owned())),
        None => resolve_mainline_readonly(repo)?,
    };
    let reference = if base.starts_with("origin/") && !branch_exists(repo, &BranchName::new(&base))
    {
        format!("refs/remotes/{base}")
    } else {
        format!("refs/heads/{base}")
    };
    Ok((base, reference))
}

pub fn worktree_stats(
    repo: &RepoRoot,
    base: &str,
    reference: &str,
    tip: &str,
) -> Result<WorktreeStats> {
    let range = format!("{reference}...{tip}");
    let (commits_behind, commits_ahead) = rev_list_counts(repo, &range)?;
    let (files_changed, insertions, deletions) = diff_numstat(repo, &range)?;

    Ok(WorktreeStats {
        base: base.to_string(),
        commits_ahead,
        commits_behind,
        files_changed,
        insertions,
        deletions,
    })
}

fn rev_list_counts(repo: &RepoRoot, range: &str) -> Result<(u32, u32)> {
    let output = git(
        &["rev-list", "--left-right", "--count", range],
        repo.as_ref(),
    )?;
    let mut fields = output.split_whitespace();
    let behind = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| AppError::git("failed to parse rev-list behind count".to_string()))?;
    let ahead = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| AppError::git("failed to parse rev-list ahead count".to_string()))?;
    Ok((behind, ahead))
}

fn diff_numstat(repo: &RepoRoot, range: &str) -> Result<(u32, u32, u32)> {
    let output = git(&["diff", "--numstat", range], repo.as_ref())?;
    let mut files_changed = 0;
    let mut insertions = 0;
    let mut deletions = 0;

    for line in output.lines() {
        let mut fields = line.splitn(3, '\t');
        let added = fields.next().unwrap_or_default();
        let removed = fields.next().unwrap_or_default();
        if fields.next().is_some() {
            files_changed += 1;
            // Git reports binary files as `-` insertions/deletions in --numstat.
            // Count the file as changed and expose stable zero line counts.
            insertions += added.parse::<u32>().unwrap_or(0);
            deletions += removed.parse::<u32>().unwrap_or(0);
        }
    }

    Ok((files_changed, insertions, deletions))
}

/// Check if a local branch exists.
pub fn branch_exists(repo: &RepoRoot, branch: &BranchName) -> bool {
    let refspec = format!("refs/heads/{}", branch.as_str());
    git(&["rev-parse", "--verify", &refspec], repo.as_ref()).is_ok()
}

/// Resolve a revision to confirm it exists.
pub fn rev_exists(repo: &RepoRoot, rev: &str) -> bool {
    git(&["rev-parse", "--verify", rev], repo.as_ref()).is_ok()
}

/// Return the path Git uses for a repository-local marker from `cwd`.
fn git_path(cwd: &Path, marker: &str) -> Result<PathBuf> {
    let path = PathBuf::from(git(&["rev-parse", "--git-path", marker], cwd)?);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(cwd.join(path))
    }
}

/// Detect an operation already in progress in a particular worktree.
///
/// Git stores these markers in the per-worktree git directory when linked
/// worktrees are enabled, so resolving them from `path` avoids inspecting the
/// main worktree's state by mistake.
pub fn operation_state(path: &Path) -> Result<Option<&'static str>> {
    let markers = [
        ("merge", &["MERGE_HEAD"][..]),
        ("rebase", &["rebase-merge", "rebase-apply"][..]),
        ("cherry-pick", &["CHERRY_PICK_HEAD", "sequencer"][..]),
        ("revert", &["REVERT_HEAD"][..]),
    ];

    for (state, state_markers) in markers {
        for marker in state_markers {
            if git_path(path, marker)?.exists() {
                return Ok(Some(state));
            }
        }
    }

    Ok(None)
}

/// Check whether this invocation's merge left a merge state to abort.
pub fn merge_in_progress(path: &Path) -> bool {
    git_path(path, "MERGE_HEAD")
        .map(|marker| marker.exists())
        .unwrap_or(false)
}

/// Resolve a path returned by `git rev-parse` relative to its command cwd.
fn canonical_git_path(cwd: &Path, argument: &str) -> Result<PathBuf> {
    let path = PathBuf::from(git(&["rev-parse", argument], cwd)?);
    let path = if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    };
    path.canonicalize().map_err(|error| {
        AppError::conflict(format!(
            "cannot canonicalize Git metadata path '{}': {error}",
            path.display()
        ))
    })
}

/// Reject aliases that could make a registered path resolve somewhere else.
fn has_symlink_component(path: &Path) -> bool {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => return true,
        }
    };

    let mut current = PathBuf::new();
    for component in absolute.components() {
        current.push(component.as_os_str());
        if fs::symlink_metadata(&current)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

/// Resolve a path stored in a worktree admin file.
fn resolve_admin_link(admin_dir: &Path, link: &str) -> PathBuf {
    let link = PathBuf::from(link);
    if link.is_absolute() {
        link
    } else {
        admin_dir.join(link)
    }
}

type RegistrationIndex = std::collections::HashMap<PathBuf, Vec<PathBuf>>;

/// Find the one main-repository admin entry registered for `worktree`.
fn registered_worktree_admin(index: &RegistrationIndex, worktree: &Path) -> Result<PathBuf> {
    let worktree_git = worktree.join(".git").canonicalize().map_err(|error| {
        AppError::conflict(format!(
            "cannot canonicalize worktree Git link '{}': {error}",
            worktree.join(".git").display()
        ))
    })?;

    match index
        .get(&worktree_git)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        [admin] => Ok(admin.clone()),
        [] => Err(AppError::conflict(format!(
            "worktree '{}' has no matching main-repository admin entry",
            worktree.display()
        ))),
        _ => Err(AppError::conflict(format!(
            "worktree '{}' has multiple matching main-repository admin entries",
            worktree.display()
        ))),
    }
}

fn registration_index(common_dir: &Path) -> Result<RegistrationIndex> {
    let admin_root = common_dir.join("worktrees");
    let canonical_admin_root = admin_root.canonicalize().map_err(|error| {
        AppError::conflict(format!(
            "cannot canonicalize Git worktree admin directory '{}': {error}",
            admin_root.display()
        ))
    })?;
    let mut index = std::collections::HashMap::new();
    for entry in fs::read_dir(&canonical_admin_root).map_err(|error| {
        AppError::conflict(format!(
            "cannot inspect Git worktree admin directory '{}': {error}",
            canonical_admin_root.display()
        ))
    })? {
        let entry = entry.map_err(|error| {
            AppError::conflict(format!("cannot inspect Git worktree admin entry: {error}"))
        })?;
        let admin_dir = entry.path();
        if !admin_dir.is_dir() {
            continue;
        }
        let canonical_admin = admin_dir.canonicalize().map_err(|error| {
            AppError::conflict(format!(
                "cannot canonicalize Git worktree admin entry '{}': {error}",
                admin_dir.display()
            ))
        })?;
        if canonical_admin.parent() != Some(canonical_admin_root.as_path()) {
            continue;
        }

        let link = match fs::read_to_string(canonical_admin.join("gitdir")) {
            Ok(link) => link,
            Err(_) => continue,
        };
        let target = resolve_admin_link(&canonical_admin, link.trim());
        let Ok(target) = target.canonicalize() else {
            continue;
        };
        index
            .entry(target)
            .or_insert_with(Vec::new)
            .push(canonical_admin);
    }
    Ok(index)
}

/// Stable registration identity for a worktree.
///
/// The main worktree uses the repository's common Git directory as its admin
/// directory. A linked worktree uses its unique entry below
/// `<common-dir>/worktrees`. The path is captured before a merge and compared
/// later; path, branch, and common-directory checks alone cannot distinguish a
/// replacement worktree registered during a hook.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WorktreeIdentity {
    Main {
        admin_dir: PathBuf,
    },
    Linked {
        admin_dir: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external: Option<DirectoryIdentity>,
    },
}

impl WorktreeIdentity {
    pub fn admin_dir(&self) -> &Path {
        match self {
            Self::Main { admin_dir } | Self::Linked { admin_dir, .. } => admin_dir,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Main { .. } => "main",
            Self::Linked { .. } => "linked",
        }
    }
}

/// Resolve and validate the exact worktree registration owned by `repo`.
///
/// `git worktree list` reports branch and path metadata from the owning
/// repository even when the directory at that path has been replaced. Before
/// merge code uses a path, compare both Git's canonical common directory and
/// the per-worktree admin linkage. This prevents an unrelated, nested, or
/// symlink-aliased repository from receiving a merge or cleanup operation.
pub fn capture_worktree_identity(repo: &RepoRoot, worktree: &Worktree) -> Result<WorktreeIdentity> {
    verify_checkout(repo, worktree, None)
}

/// Git already enumerated all admin backlinks for this snapshot. Inspect
/// the selected link directly, rejecting any alias to the same Git file.
fn navigation_admin(worktree: &Worktree, entries: &[Worktree], common: &Path) -> Result<PathBuf> {
    let invalid = || AppError::conflict("cannot verify unique checkout registration");
    let file = worktree.path.join(".git");
    if has_symlink_component(&file) || !file.is_file() {
        return Err(invalid());
    }
    let target = file.canonicalize().map_err(|_| invalid())?;
    check_entries(entries, |entry| {
        if entry.path != worktree.path
            && entry
                .path
                .join(".git")
                .canonicalize()
                .is_ok_and(|p| p == target)
        {
            return Err(invalid());
        }
        Ok(())
    })?;
    let link = fs::read_to_string(&file).map_err(|_| invalid())?;
    let value = link.strip_prefix("gitdir:").ok_or_else(invalid)?.trim();
    let admin = resolve_admin_link(&worktree.path, value)
        .canonicalize()
        .map_err(|_| invalid())?;
    if !matches_registration(worktree, &admin, common, None)? {
        return Err(invalid());
    }
    Ok(admin)
}

pub fn verify_navigation(
    repo: &RepoRoot,
    worktree: &Worktree,
    layout: Option<&Layout>,
    entries: &[Worktree],
) -> Result<()> {
    if layout.is_some() {
        verify_checkout(repo, worktree, None)?;
        return (Layout::read(repo)?.as_ref() == layout)
            .then_some(())
            .ok_or_else(|| AppError::conflict("external layout changed during navigation"));
    }
    if repo.worktrees_dir().is_symlink() {
        return Err(AppError::conflict(
            "unexpected worktree alias during navigation",
        ));
    }
    // A conventional linked checkout needs only one Git process after
    // reciprocal link verification. Keep the general verifier for other
    // layouts and paths which cannot use the line-oriented probe.
    let common = repo.as_ref().join(".git");
    let path = &worktree.path;
    if has_symlink_component(&common)
        || !common.is_dir()
        || common.to_string_lossy().contains(['\n', '\r'])
    {
        return verify_checkout(repo, worktree, None).map(|_| ());
    }
    let invalid = || AppError::conflict("checkout does not match the selected Git registration");
    let common = common.canonicalize().map_err(|_| invalid())?;
    let admin = match worktree.is_main {
        true if !has_symlink_component(path)
            && path.canonicalize().map_err(|_| invalid())?
                == repo.as_ref().canonicalize().map_err(|_| invalid())? =>
        {
            common.clone()
        }
        true => return Err(invalid()),
        false => navigation_admin(worktree, entries, &common)?,
    };
    let raw = git(
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
            "HEAD",
            "--symbolic-full-name",
            "HEAD",
        ],
        path,
    )?;
    let fields = raw.lines().collect::<Vec<_>>();
    let [owner, directory, oid, reference] = fields.as_slice() else {
        return Err(invalid());
    };
    if Path::new(owner).canonicalize().map_err(|_| invalid())? != common
        || Path::new(directory).canonicalize().map_err(|_| invalid())? != admin
        || *oid != worktree.commit
        || reference.strip_prefix("refs/heads/") != worktree.branch.as_deref()
    {
        return Err(invalid());
    }
    Ok(())
}

/// Shared only by the read-only prune preview. Execution builds a fresh
/// index for every identity check, including checks under the lifecycle lock.
pub(crate) struct PreviewRegistrations {
    common_dir: PathBuf,
    index: RegistrationIndex,
}

impl PreviewRegistrations {
    pub(crate) fn read(repo: &RepoRoot) -> Result<Self> {
        let common_dir = canonical_git_path(repo.as_ref(), "--git-common-dir")?;
        let index = registration_index(&common_dir)?;
        Ok(Self { common_dir, index })
    }

    pub(crate) fn verify(&self, repo: &RepoRoot, worktree: &Worktree) -> Result<WorktreeIdentity> {
        verify_checkout(repo, worktree, Some(self))
    }
}

fn verify_checkout(
    repo: &RepoRoot,
    worktree: &Worktree,
    preview: Option<&PreviewRegistrations>,
) -> Result<WorktreeIdentity> {
    let path = &worktree.path;
    if has_symlink_component(path) {
        return Err(AppError::conflict(format!(
            "worktree path '{}' contains a symlink component",
            path.display()
        )));
    }

    let canonical_repo = repo.as_ref().canonicalize().map_err(|error| {
        AppError::conflict(format!(
            "cannot canonicalize owning repository '{}': {error}",
            repo.display()
        ))
    })?;
    let canonical_path = path.canonicalize().map_err(|_| {
        AppError::conflict(format!("worktree path '{}' is unavailable", path.display()))
    })?;
    if !worktree.is_main && canonical_path == canonical_repo {
        return Err(AppError::conflict(format!(
            "linked worktree '{}' resolves to the owning repository root",
            path.display()
        )));
    }
    if worktree.is_main && canonical_path != canonical_repo {
        return Err(AppError::conflict(format!(
            "main worktree '{}' is not the owning repository root '{}'",
            path.display(),
            canonical_repo.display()
        )));
    }

    let common_dir = match preview {
        Some(snapshot) => snapshot.common_dir.clone(),
        None => canonical_git_path(repo.as_ref(), "--git-common-dir")?,
    };
    let worktree_common = canonical_git_path(path, "--git-common-dir")?;
    if worktree_common != common_dir {
        return Err(AppError::conflict(format!(
            "Git common directory '{}' does not match owning repository '{}'",
            worktree_common.display(),
            common_dir.display()
        )));
    }

    let worktree_git_file = path.join(".git");
    let identity = match worktree.is_main {
        true => {
            let worktree_git_dir = canonical_git_path(path, "--git-dir")?;
            if worktree_git_dir != common_dir {
                return Err(AppError::conflict(format!(
                    "main worktree Git directory '{}' does not match owning repository '{}'",
                    worktree_git_dir.display(),
                    common_dir.display()
                )));
            }
            WorktreeIdentity::Main {
                admin_dir: common_dir.clone(),
            }
        }
        false => {
            let metadata = fs::symlink_metadata(&worktree_git_file).map_err(|error| {
                AppError::conflict(format!(
                    "linked worktree Git link '{}' is unavailable: {error}",
                    worktree_git_file.display()
                ))
            })?;
            if !metadata.file_type().is_file() {
                return Err(AppError::conflict(format!(
                    "linked worktree '{}' does not have a regular .git link",
                    path.display()
                )));
            }

            let admin_dir = match preview {
                Some(snapshot) => registered_worktree_admin(&snapshot.index, path)?,
                None => registered_worktree_admin(&registration_index(&common_dir)?, path)?,
            };
            let actual_git_dir = canonical_git_path(path, "--git-dir")?;
            if actual_git_dir != admin_dir {
                return Err(AppError::conflict(format!(
                    "Git directory '{}' is not the registered admin entry '{}'",
                    actual_git_dir.display(),
                    admin_dir.display()
                )));
            }

            let link = fs::read_to_string(&worktree_git_file).map_err(|error| {
                AppError::conflict(format!(
                    "cannot read linked worktree Git link '{}': {error}",
                    worktree_git_file.display()
                ))
            })?;
            let link = link.strip_prefix("gitdir:").map(str::trim).ok_or_else(|| {
                AppError::conflict(format!(
                    "linked worktree Git link '{}' has an invalid format",
                    worktree_git_file.display()
                ))
            })?;
            let linked_admin = resolve_admin_link(path, link)
                .canonicalize()
                .map_err(|error| {
                    AppError::conflict(format!(
                        "cannot canonicalize linked worktree admin path '{}': {error}",
                        link
                    ))
                })?;
            if linked_admin != admin_dir {
                return Err(AppError::conflict(format!(
                    "linked worktree Git link '{}' does not point to registered admin entry '{}'",
                    linked_admin.display(),
                    admin_dir.display()
                )));
            }

            let admin_link = fs::read_to_string(admin_dir.join("gitdir")).map_err(|error| {
                AppError::conflict(format!(
                    "cannot read worktree admin link '{}': {error}",
                    admin_dir.join("gitdir").display()
                ))
            })?;
            let registration = resolve_admin_link(&admin_dir, admin_link.trim());
            let external = Layout::read(repo)?
                .map(|layout| layout.identity(path, &registration, &admin_dir))
                .transpose()?
                .flatten();
            if external.is_some()
                && (has_symlink_component(&resolve_admin_link(path, link))
                    || admin_dir.parent() != Some(common_dir.join("worktrees").as_path()))
            {
                return Err(AppError::conflict("external Git admin link is redirected"));
            }
            let registered_path = registration.canonicalize().map_err(|error| {
                AppError::conflict(format!(
                    "cannot canonicalize worktree admin link '{}': {error}",
                    admin_link.trim()
                ))
            })?;
            if registered_path
                != worktree_git_file.canonicalize().map_err(|error| {
                    AppError::conflict(format!(
                        "cannot canonicalize worktree Git link '{}': {error}",
                        worktree_git_file.display()
                    ))
                })?
            {
                return Err(AppError::conflict(format!(
                    "worktree admin entry '{}' is not linked back to '{}'",
                    admin_dir.display(),
                    worktree_git_file.display()
                )));
            }

            match fs::read_to_string(admin_dir.join("commondir")) {
                Ok(commondir) => {
                    let admin_common = resolve_admin_link(&admin_dir, commondir.trim())
                        .canonicalize()
                        .map_err(|error| {
                            AppError::conflict(format!(
                                "cannot canonicalize worktree admin common directory '{}': {error}",
                                commondir.trim()
                            ))
                        })?;
                    if admin_common != common_dir {
                        return Err(AppError::conflict(format!(
                            "worktree admin common directory '{}' does not match owning repository '{}'",
                            admin_common.display(),
                            common_dir.display()
                        )));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(AppError::conflict(format!(
                        "cannot read worktree admin common directory '{}': {error}",
                        admin_dir.join("commondir").display()
                    )));
                }
            }

            let admin_head = fs::read_to_string(admin_dir.join("HEAD")).map_err(|error| {
                AppError::conflict(format!(
                    "cannot read worktree admin HEAD '{}': {error}",
                    admin_dir.join("HEAD").display()
                ))
            })?;
            let admin_branch = admin_head
                .trim()
                .strip_prefix("ref: refs/heads/")
                .map(str::to_string);
            if admin_branch != worktree.branch {
                return Err(AppError::conflict(format!(
                    "worktree branch metadata does not match registered branch '{}'",
                    worktree.branch.as_deref().unwrap_or("(detached)")
                )));
            }
            WorktreeIdentity::Linked {
                admin_dir,
                external,
            }
        }
    };

    let actual_branch = current_branch_at_path(path);
    if actual_branch != worktree.branch {
        return Err(AppError::conflict(format!(
            "worktree branch '{}' does not match the registered branch '{}'",
            actual_branch.as_deref().unwrap_or("(detached)"),
            worktree.branch.as_deref().unwrap_or("(detached)")
        )));
    }
    let actual_head = git(&["rev-parse", "--verify", "HEAD"], path)?;
    if !worktree.commit.is_empty() && actual_head != worktree.commit {
        return Err(AppError::conflict(format!(
            "worktree HEAD '{}' does not match registered HEAD '{}'",
            actual_head, worktree.commit
        )));
    }

    Ok(identity)
}

/// Check the ordinary removal policy without refreshing the index on disk.
pub fn removal_blocker(
    path: &Path,
    identity: &WorktreeIdentity,
    force: bool,
) -> Option<&'static str> {
    match fs::symlink_metadata(identity.admin_dir().join("locked")) {
        Ok(_) => return Some("locked"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Some("status_unknown"),
    }
    if force {
        return None;
    }
    match git(
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
        path,
    ) {
        Ok(status) if status.is_empty() => None,
        Ok(_) => Some("dirty"),
        Err(_) => Some("status_unknown"),
    }
}

/// Return whether Git left unmerged index entries in a worktree.
///
/// A failed hook can leave `MERGE_HEAD` and a staged merge without any
/// unmerged entries, so the index is the authoritative signal for a content
/// conflict. This keeps hook and other Git failures out of the
/// `content_conflict` JSON category.
pub fn has_unmerged_entries(path: &Path) -> bool {
    git(&["ls-files", "--unmerged"], path)
        .map(|output| !output.is_empty())
        .unwrap_or(false)
}

/// Return each path that still has unmerged index stages, once.
pub fn unmerged_paths(path: &Path) -> Result<Vec<String>> {
    let mut cmd = Cmd::new("git");
    cmd.args(["ls-files", "--unmerged", "-z"]).current_dir(path);
    sanitize_git_environment(&mut cmd);
    let output = cmd
        .output()
        .map_err(|error| AppError::git(format!("failed to run git ls-files: {error}")))?;
    if !output.status.success() {
        return Err(classify_git_error(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }

    let mut paths = Vec::new();
    for record in output.stdout.split(|byte| *byte == 0) {
        let record = String::from_utf8_lossy(record);
        let Some((_, path)) = record.split_once('\t') else {
            continue;
        };
        if !paths.iter().any(|existing| existing == path) {
            paths.push(path.to_string());
        }
    }
    Ok(paths)
}

/// Check if a remote-tracking branch exists for `origin/<branch>`.
pub fn remote_branch_exists(repo: &RepoRoot, branch: &BranchName) -> bool {
    let refspec = format!("refs/remotes/origin/{}", branch.as_str());
    git(&["rev-parse", "--verify", &refspec], repo.as_ref()).is_ok()
}

/// Set the upstream tracking reference for a local branch.
///
/// Equivalent to `git branch --set-upstream-to=origin/<branch> <branch>`.
pub fn set_upstream(
    repo: &RepoRoot,
    branch: &BranchName,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let upstream = format!("refs/remotes/origin/{}", branch.as_str());
    git_with_lifecycle_lock(
        &["branch", "--set-upstream-to", &upstream, branch.as_str()],
        repo.as_ref(),
        lifecycle_lock,
    )?;
    Ok(())
}

/// Return the full commit currently checked out in a worktree.
pub fn head_commit(path: &Path) -> Result<String> {
    git(&["rev-parse", "--verify", "HEAD^{commit}"], path)
}

/// Return the parent commits of a commit, in Git's recorded order.
pub fn commit_parents(path: &Path, revision: &str) -> Result<Vec<String>> {
    let output = git(&["rev-list", "--parents", "-n", "1", revision], path)?;
    Ok(output
        .split_whitespace()
        .skip(1)
        .map(str::to_string)
        .collect())
}

/// Identify the merge commit created from the captured destination/source
/// heads. If a hook or concurrent writer advanced the destination once more,
/// return the merge commit as the expected result so callers can refuse the
/// newer HEAD rather than silently treating it as the merge result.
pub fn merge_result_head(
    path: &Path,
    destination_head: &str,
    source_head: &str,
) -> Result<Option<String>> {
    let current = head_commit(path)?;
    let parents = commit_parents(path, &current)?;
    if parents.len() == 2 && parents[0] == destination_head && parents[1] == source_head {
        return Ok(Some(current));
    }
    let Some(first_parent) = parents.first() else {
        return Ok(None);
    };
    let first_parents = commit_parents(path, first_parent)?;
    if first_parents.len() == 2
        && first_parents[0] == destination_head
        && first_parents[1] == source_head
    {
        return Ok(Some(first_parent.clone()));
    }
    Ok(None)
}

/// Read the authoritative remote branch head without changing local refs.
pub fn remote_branch_head(repo: &RepoRoot, branch: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}");
    // A fetch mirror cannot attest to a different push destination.
    let fetch = git(&["remote", "get-url", "--all", "origin"], repo.as_ref())?;
    let push = git(
        &["remote", "get-url", "--push", "--all", "origin"],
        repo.as_ref(),
    )?;
    if fetch != push || fetch.lines().count() != 1 {
        return Ok(None);
    }
    let output = git(
        &["ls-remote", "--refs", "origin", &reference],
        repo.as_ref(),
    )?;
    // ls-remote patterns can also match a suffix of an unrelated ref.
    Ok(output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(oid, name)| *name == reference && full_oid(oid))
        .map(|(oid, _)| oid.to_string()))
}

pub fn full_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn contains_commit(repo: &RepoRoot, commit: &str, tip: &str) -> bool {
    full_oid(commit)
        && full_oid(tip)
        && git_success(
            &[
                "--no-replace-objects",
                "merge-base",
                "--is-ancestor",
                commit,
                tip,
            ],
            repo.as_ref(),
        )
}

/// Return the source commit recorded by Git for an in-progress merge.
pub fn merge_head(path: &Path) -> Result<Option<String>> {
    let marker = git_path(path, "MERGE_HEAD")?;
    match fs::read_to_string(marker) {
        Ok(value) => Ok(value
            .lines()
            .next()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::conflict(format!(
            "cannot read merge state: {error}"
        ))),
    }
}

/// Merge a branch into the current branch using `--no-ff`.
///
/// `path` identifies the worktree whose checked-out branch is the merge
/// destination. Returns `Ok(())` on a clean merge or an error if conflicts
/// arise (or any other git failure).
pub fn merge_no_ff(
    path: &Path,
    source_head: &str,
    branch: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    git_with_lifecycle_lock(
        &[
            "merge",
            "--no-ff",
            source_head,
            "-m",
            &format!("Merge branch '{branch}'"),
        ],
        path,
        lifecycle_lock,
    )?;
    Ok(())
}

/// Continue an in-progress merge through Git's normal commit and hook path.
/// Worktree orchestration reserves the destination ref and handles the
/// detached-HEAD/CAS boundary around this Git invocation.
pub fn merge_continue(
    path: &Path,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    let mut cmd = Cmd::new("git");
    cmd.args(["merge", "--continue"]).current_dir(path);
    if std::env::var_os("GIT_EDITOR").is_none() {
        // The merge message was created by the initial merge. Avoid opening
        // an editor in non-interactive callers without changing Git's commit
        // or hook behavior.
        cmd.env("GIT_EDITOR", "true");
    }
    sanitize_git_environment(&mut cmd);
    let output = lifecycle_output(&mut cmd, Some(lifecycle_lock))
        .map_err(|error| AppError::git(format!("failed to run git merge --continue: {error}")))?;
    if !output.status.success() {
        return Err(classify_git_error(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

/// Abort an in-progress merge and report failures to managed callers.
pub fn merge_abort_checked(
    path: &Path,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    git_with_lifecycle_lock(&["merge", "--abort"], path, lifecycle_lock)?;
    Ok(())
}

/// Abort an in-progress merge in the destination worktree.
///
/// Best-effort: if there is no merge to abort, git returns an error that
/// we silently ignore.
pub fn merge_abort(path: &Path, lifecycle_lock: &operation_state::MergeLifecycleLock) {
    let _ = merge_abort_checked(path, lifecycle_lock);
}

/// Location of wt-core's repository-local managed merge state.
pub fn merge_operation_path(repo: &RepoRoot) -> Result<PathBuf> {
    git_path(repo.as_ref(), "wt-core/merge-operation.json")
}

/// Location of the OS-backed owner lock for mutating merge lifecycles.
pub fn merge_operation_lock_path(repo: &RepoRoot) -> Result<PathBuf> {
    git_path(repo.as_ref(), "wt-core/merge-operation.lock")
}

/// Verify Git has a usable difftool before launching an interactive diff.
pub fn ensure_difftool_available(path: &Path, tool: Option<&str>) -> Result<()> {
    match tool {
        Some(tool) => ensure_explicit_difftool_available(path, tool),
        None => ensure_default_difftool_available(path),
    }
}

fn ensure_explicit_difftool_available(path: &Path, tool: &str) -> Result<()> {
    if is_difftool_available(path, tool)? {
        return Ok(());
    }

    Err(AppError::usage(format!(
        "git difftool '{tool}' is not configured or available\n\n\
Configure it, for example:\n  git config --global diff.tool {tool}\n\n\
Or choose an available tool explicitly:\n  wt diff --tool nvimdiff <branch>\n\n\
Available tools can be inspected with:\n  git difftool --tool-help"
    )))
}

fn ensure_default_difftool_available(path: &Path) -> Result<()> {
    let Some(tool) = configured_difftool(path)? else {
        if !available_difftools(path)?.is_empty() {
            return Ok(());
        }

        return Err(AppError::usage(
            "no git difftool is configured or available\n\n\
Configure one, for example:\n  git config --global diff.tool nvimdiff\n\n\
Or run explicitly:\n  wt diff --tool nvimdiff <branch>\n\n\
Available tools can be inspected with:\n  git difftool --tool-help"
                .to_string(),
        ));
    };

    if is_difftool_available(path, &tool)? {
        return Ok(());
    }

    Err(AppError::usage(format!(
        "configured git difftool '{tool}' is not available\n\n\
Configure one, for example:\n  git config --global diff.tool nvimdiff\n\n\
Or run explicitly:\n  wt diff --tool nvimdiff <branch>\n\n\
Available tools can be inspected with:\n  git difftool --tool-help"
    )))
}

fn configured_difftool(path: &Path) -> Result<Option<String>> {
    let Some(tool) = git_config_get(path, "diff.tool")? else {
        return git_config_get(path, "merge.tool");
    };

    Ok(Some(tool))
}

fn is_difftool_available(path: &Path, tool: &str) -> Result<bool> {
    if git_config_get(path, &format!("difftool.{tool}.cmd"))?.is_some() {
        return Ok(true);
    }

    Ok(available_difftools(path)?.contains(tool))
}

fn available_difftools(path: &Path) -> Result<HashSet<String>> {
    let output = git_tool_help(path)?;
    Ok(parse_available_difftools(&output))
}

fn parse_available_difftools(output: &str) -> HashSet<String> {
    let mut tools = HashSet::new();

    for line in output.lines() {
        if line.starts_with("The following tools are valid, but not currently available:") {
            break;
        }

        if !line.starts_with(char::is_whitespace) {
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Some(name) = trimmed.split_whitespace().next() else {
            continue;
        };

        if name.ends_with(':') {
            continue;
        }

        tools.insert(name.strip_suffix(".cmd").unwrap_or(name).to_string());
    }

    tools
}

fn git_config_get(path: &Path, key: &str) -> Result<Option<String>> {
    let mut cmd = Cmd::new("git");
    cmd.arg("-C").arg(path).arg("config").arg("--get").arg(key);
    sanitize_git_environment(&mut cmd);

    let output = cmd
        .output()
        .map_err(|e| AppError::git(format!("failed to run git config: {e}")))?;

    if !output.status.success() {
        return Ok(None);
    }

    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok((!value.is_empty()).then_some(value))
}

fn git_tool_help(path: &Path) -> Result<String> {
    let mut cmd = Cmd::new("git");
    cmd.arg("-C").arg(path).arg("difftool").arg("--tool-help");
    sanitize_git_environment(&mut cmd);

    let output = cmd
        .output()
        .map_err(|e| AppError::git(format!("failed to run git difftool --tool-help: {e}")))?;

    if !output.status.success() {
        return Err(classify_git_error(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }

    let mut combined = String::from_utf8_lossy(&output.stdout).to_string();
    combined.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok(combined)
}

/// Run Git's configured difftool for a branch comparison.
pub fn difftool(repo: &RepoRoot, tool: Option<&str>, range: &str) -> Result<()> {
    let mut cmd = base_difftool(repo.as_ref(), tool);
    cmd.arg(range);
    run_difftool(cmd)
}

/// Run Git's configured difftool for dirty changes in a linked worktree.
pub fn difftool_dirty(
    worktree_path: &Path,
    mode: crate::worktree::DirtyDiffMode,
    tool: Option<&str>,
) -> Result<()> {
    let mut cmd = base_difftool(worktree_path, tool);

    match mode {
        crate::worktree::DirtyDiffMode::Dirty => {
            cmd.arg("HEAD");
        }
        crate::worktree::DirtyDiffMode::Staged => {
            cmd.arg("--staged");
        }
        crate::worktree::DirtyDiffMode::Unstaged => {}
    }

    run_difftool(cmd)
}

fn base_difftool(path: &Path, tool: Option<&str>) -> Cmd {
    let mut cmd = Cmd::new("git");
    cmd.arg("-C")
        .arg(path)
        .arg("difftool")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    if let Some(tool) = tool {
        cmd.arg("--tool").arg(tool);
    }

    cmd.arg("--dir-diff");
    cmd
}

fn run_difftool(mut cmd: Cmd) -> Result<()> {
    sanitize_git_environment(&mut cmd);

    let status = cmd
        .status()
        .map_err(|e| AppError::git(format!("failed to run git difftool: {e}")))?;

    if !status.success() {
        return Err(AppError::git(format!(
            "git difftool failed with status {status}"
        )));
    }

    Ok(())
}

/// Push a branch to `origin` from the worktree where it is checked out.
///
/// The pre-push hook is part of the managed lifecycle, so it receives the
/// lock through the same scoped child-spawn path as merge hooks.
pub fn push(
    path: &Path,
    branch: &str,
    lifecycle_lock: &operation_state::MergeLifecycleLock,
) -> Result<()> {
    git_with_lifecycle_lock(
        &[
            "push",
            "origin",
            &format!("refs/heads/{branch}:refs/heads/{branch}"),
        ],
        path,
        lifecycle_lock,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_git(path: &Path, args: &[&str]) -> String {
        let mut command = Cmd::new("git");
        command.args(args).current_dir(path);
        sanitize_git_environment(&mut command);
        let output = command.output().expect("git should start");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn test_lifecycle_lock(repo: &tempfile::TempDir) -> operation_state::MergeLifecycleLock {
        operation_state::acquire_merge_lifecycle_lock(
            &repo.path().join("wt-core/merge-operation.lock"),
        )
        .expect("test lifecycle lock should be available")
    }

    fn test_repo() -> tempfile::TempDir {
        let repo = tempfile::TempDir::new().expect("temporary repository should be created");
        test_git(repo.path(), &["init", "-b", "main"]);
        test_git(repo.path(), &["config", "user.name", "wt-core tests"]);
        test_git(
            repo.path(),
            &["config", "user.email", "wt-core@example.test"],
        );
        fs::write(repo.path().join("README"), "initial\n").expect("initial file should write");
        test_git(repo.path(), &["add", "README"]);
        test_git(repo.path(), &["commit", "-m", "initial"]);
        repo
    }

    #[test]
    fn registration_checks_report_first_failure_across_groups() {
        let entries: Vec<usize> = (0..128).collect();
        let error = check_entries(&entries, |index| match index {
            31 | 96 => Err(AppError::conflict(index.to_string())),
            _ => Ok(()),
        })
        .expect_err("registration failure");
        assert_eq!(error.message, "31");
    }

    #[test]
    fn delete_branch_refuses_a_registered_checkout() {
        let repo = test_repo();
        let branch = BranchName::new("feature/checked-out");
        test_git(repo.path(), &["branch", branch.as_str()]);
        let worktree = repo.path().join("linked");
        let worktree_arg = worktree.display().to_string();
        test_git(
            repo.path(),
            &["worktree", "add", &worktree_arg, branch.as_str()],
        );
        let expected = test_git(repo.path(), &["rev-parse", branch.as_str()]);
        let lifecycle_lock = test_lifecycle_lock(&repo);

        let error = delete_branch_at_cas(repo.path(), &branch, true, &expected, &lifecycle_lock)
            .expect_err("checked-out branch deletion must be refused");
        assert_eq!(error.code, crate::error::ExitCode::Conflict);
        assert_eq!(
            branch_oid(&RepoRoot(repo.path().to_path_buf()), &branch),
            Some(expected)
        );
    }

    #[test]
    fn ref_and_preservation_cas_refuse_a_moved_branch_tip() {
        let repo = test_repo();
        let root = RepoRoot(repo.path().to_path_buf());
        let branch = BranchName::new("feature/moved");
        test_git(repo.path(), &["branch", branch.as_str()]);
        let expected = test_git(repo.path(), &["rev-parse", branch.as_str()]);
        fs::write(repo.path().join("advance"), "advanced\n").expect("advance file should write");
        test_git(repo.path(), &["add", "advance"]);
        test_git(repo.path(), &["commit", "-m", "advance"]);
        test_git(repo.path(), &["branch", "-f", branch.as_str(), "HEAD"]);
        let moved = test_git(repo.path(), &["rev-parse", branch.as_str()]);
        let lifecycle_lock = test_lifecycle_lock(&repo);

        let error = delete_branch_at_cas(repo.path(), &branch, true, &expected, &lifecycle_lock)
            .expect_err("branch deletion must use the planned OID");
        assert_eq!(error.code, crate::error::ExitCode::Git);
        assert_eq!(branch_oid(&root, &branch), Some(moved));
        mark_preserved_branch_at_cas(&root, &branch, &expected, &lifecycle_lock)
            .expect_err("preservation must use the planned OID");
        assert!(preserved_branch_oid(&root, &branch)
            .expect("marker lookup should succeed")
            .is_none());
    }

    #[test]
    fn preview_rechecks_admin_backlink_after_indexing() {
        let repo = test_repo();
        let root = repo_root(repo.path()).expect("resolve repository");
        test_git(root.as_ref(), &["worktree", "add", "-b", "topic", "linked"]);
        let entries = registration_snapshot(&root).expect("list worktrees");
        let linked = entries
            .iter()
            .find(|wt| !wt.is_main)
            .expect("linked checkout");
        let preview = PreviewRegistrations::read(&root).expect("read index");
        let identity = preview.verify(&root, linked).expect("initial identity");
        let backlink = identity.admin_dir().join("gitdir");
        fs::write(backlink, "missing").expect("replace backlink");
        assert!(preview.verify(&root, linked).is_err());
        assert!(capture_worktree_identity(&root, linked).is_err());
    }

    #[test]
    fn canonical_repo_root_is_usable_as_a_git_worktree_path() {
        let repo = test_repo();
        let canonical = repo
            .path()
            .canonicalize()
            .expect("canonical repository path");
        let root = repo_root(&canonical).expect("repository root should resolve");
        assert_eq!(
            root.as_ref(),
            dunce::canonicalize(repo.path()).expect("Git-compatible canonical path")
        );
        let linked = root.as_ref().join("linked");
        test_git(
            root.as_ref(),
            &[
                "worktree",
                "add",
                "-b",
                "feature/path",
                &linked.display().to_string(),
            ],
        );
        assert!(linked.join(".git").is_file());
    }

    #[test]
    fn branch_ref_lock_rejects_empty_native_lock() {
        let repo = test_repo();
        let branch = BranchName::new("main");
        let expected = test_git(repo.path(), &["rev-parse", "main"]);
        let lock_path =
            git_path(repo.path(), "refs/heads/main.lock").expect("branch lock path should resolve");
        fs::write(&lock_path, "").expect("native lock should be created");

        let result = acquire_branch_ref_lock(repo.path(), &branch, &expected);
        let error = match result {
            Ok(_) => panic!("empty native Git lock must not be recovered"),
            Err(error) => error,
        };
        assert_eq!(error.code, crate::error::ExitCode::Conflict);
        assert!(error.message.contains("not a valid wt-core lock"));
        assert!(
            lock_path.is_file(),
            "native lock must remain for Git recovery"
        );
        assert_eq!(fs::read_to_string(lock_path).expect("read native lock"), "");
    }

    #[test]
    fn branch_ref_lock_recovers_valid_unlocked_owner_without_padding() {
        let directory = tempfile::TempDir::new().expect("temporary directory should be created");
        let path = directory.path().join("main.lock");
        fs::write(&path, format!("{BRANCH_LOCK_HEADER}pid=4294967295\n"))
            .expect("stale lock owner should write");

        let file =
            open_recoverable_branch_lock(&path).expect("valid unlocked owner should recover");
        let busy = open_recoverable_branch_lock(&path).expect_err("live owner must remain busy");
        assert_eq!(busy.code, crate::error::ExitCode::Conflict);
        assert!(busy.message.contains("busy"));
        drop(file);

        assert_eq!(
            fs::read_to_string(&path).expect("recovered owner should read"),
            format!("{BRANCH_LOCK_HEADER}pid={}\n", std::process::id())
        );
    }

    #[test]
    fn parse_porcelain_basic() {
        // repo path intentionally differs from the worktree path to prove
        // is_main is determined by index position, not path comparison.
        let repo = RepoRoot(PathBuf::from("/different/path"));
        let raw = "\
worktree /home/user/project
HEAD abc1234567890
branch refs/heads/main

worktree /home/user/project/.worktrees/feat-x--12345678
HEAD def4567890abc
branch refs/heads/feat-x

";
        let result =
            parse_worktree_porcelain(&raw.replace('\n', "\0"), &repo).expect("should parse");
        assert_eq!(result.len(), 2);

        assert!(result[0].is_main, "first entry is always the main worktree");
        assert_eq!(result[0].branch.as_deref(), Some("main"));
        assert_eq!(result[0].commit, "abc1234567890");

        assert!(!result[1].is_main);
        assert_eq!(result[1].branch.as_deref(), Some("feat-x"));
    }

    #[test]
    fn parse_porcelain_bare_skipped() {
        let repo = RepoRoot(PathBuf::from("/repo"));
        let raw = "\
worktree /repo
HEAD abc1234
bare

";
        let result =
            parse_worktree_porcelain(&raw.replace('\n', "\0"), &repo).expect("should parse");
        assert!(result.is_empty());
    }

    #[test]
    fn parse_porcelain_no_trailing_newline() {
        let repo = RepoRoot(PathBuf::from("/repo"));
        let raw = "worktree /repo\nHEAD abc1234\nbranch refs/heads/main";
        let result =
            parse_worktree_porcelain(&raw.replace('\n', "\0"), &repo).expect("should parse");
        assert_eq!(result.len(), 1);
        assert!(result[0].is_main);
    }

    #[test]
    fn parse_porcelain_deduplicates_by_worktree_path() {
        let repo = RepoRoot(PathBuf::from("/repo"));
        let raw = "\
worktree /repo
HEAD abc1234567890
branch refs/heads/main

worktree /repo/.worktrees/feat
HEAD def4567890abc
branch refs/heads/feat

worktree /repo/.worktrees/feat
HEAD fedcba0987654
branch refs/heads/feat-duplicate

worktree /repo/.worktrees/other
HEAD 9876543210fed
branch refs/heads/other

";
        let result =
            parse_worktree_porcelain(&raw.replace('\n', "\0"), &repo).expect("should parse");

        assert_eq!(result.len(), 3);
        assert_eq!(result[0].path, PathBuf::from("/repo"));
        assert_eq!(result[0].branch.as_deref(), Some("main"));
        assert_eq!(result[0].commit, "abc1234567890");
        assert!(result[0].is_main);

        assert_eq!(result[1].path, PathBuf::from("/repo/.worktrees/feat"));
        assert_eq!(result[1].branch.as_deref(), Some("feat"));
        assert_eq!(result[1].commit, "def4567890abc");
        assert!(!result[1].is_main);

        assert_eq!(result[2].path, PathBuf::from("/repo/.worktrees/other"));
        assert_eq!(result[2].branch.as_deref(), Some("other"));
        assert!(!result[2].is_main);
    }

    #[test]
    fn parse_available_difftools_skips_headings_and_unavailable_tools() {
        let raw = "\
'git difftool --tool=<tool>' may be set to one of the following:\n\
\t\tnvimdiff         Use Neovim\n\
\n\
\tuser-defined:\n\
\t\tdelta.cmd git diff --no-index -- $LOCAL $REMOTE | delta\n\
\n\
The following tools are valid, but not currently available:\n\
\t\tvimdiff          Use Vim\n\
\n\
Some of the tools listed above only work in a windowed environment.\n";

        let tools = parse_available_difftools(raw);

        assert!(tools.contains("nvimdiff"));
        assert!(tools.contains("delta"));
        assert!(!tools.contains("user-defined:"));
        assert!(!tools.contains("vimdiff"));
        assert!(!tools.contains("Some"));
    }

    #[test]
    fn classify_not_a_repo() {
        let err = classify_git_error(
            "fatal: not a git repository (or any of the parent directories)".to_string(),
        );
        assert_eq!(err.code, crate::error::ExitCode::NotARepo);
    }

    #[test]
    fn classify_already_exists_is_conflict() {
        let err = classify_git_error("fatal: 'feature/x' already exists".to_string());
        assert_eq!(err.code, crate::error::ExitCode::Conflict);
    }

    #[test]
    fn classify_already_checked_out_is_conflict() {
        let err = classify_git_error(
            "fatal: 'feature/x' is already checked out at '/repo/.worktrees/feat'".to_string(),
        );
        assert_eq!(err.code, crate::error::ExitCode::Conflict);
    }

    #[test]
    fn classify_not_fully_merged() {
        let err = classify_git_error("error: the branch 'x' is not fully merged".to_string());
        assert_eq!(err.code, crate::error::ExitCode::Conflict);
    }

    #[test]
    fn classify_dirty_is_conflict() {
        let err = classify_git_error("error: dirty worktree, use --force".to_string());
        assert_eq!(err.code, crate::error::ExitCode::Conflict);
    }

    #[test]
    fn classify_unknown_falls_to_git() {
        let err = classify_git_error("fatal: something unexpected".to_string());
        assert_eq!(err.code, crate::error::ExitCode::Git);
    }
}
