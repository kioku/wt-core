#![cfg(unix)]
mod fixtures;

use assert_cmd::Command;
use fixtures::{commit_file, run_git, TestRepo};
use predicates::prelude::*;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use tempfile::TempDir;

struct Moved {
    main: TestRepo,
    outside: TempDir,
    root: PathBuf,
    old: PathBuf,
}

fn wt(dir: &Path) -> Command {
    let mut cmd = Command::new(assert_cmd::cargo_bin!("wt-core"));
    cmd.current_dir(dir);
    cmd
}

fn add(repo: &Path, branch: &str) -> PathBuf {
    let result = wt(repo)
        .args(["add", branch, "--print-cd-path"])
        .assert()
        .success();
    PathBuf::from(
        std::str::from_utf8(&result.get_output().stdout)
            .expect("path")
            .trim(),
    )
}

impl Moved {
    fn new() -> Self {
        let main = TestRepo::new();
        let outside = tempfile::tempdir().expect("private state");
        let root = outside
            .path()
            .canonicalize()
            .expect("state root")
            .join("linked");
        let old = add(&main.path(), "old");
        let alias = main.path().join(".worktrees");
        fs::rename(&alias, &root).expect("move");
        symlink(&root, &alias).expect("alias");
        run_git(
            &[
                "config",
                "--local",
                "wt.externalWorktrees",
                root.to_str().expect("root"),
            ],
            &main.path(),
        );
        Self {
            main,
            outside,
            root,
            old,
        }
    }
    fn cmd(&self) -> Command {
        wt(&self.main.path())
    }
    fn check(&self) {
        run_git(
            &["show-ref", "--verify", "refs/heads/old"],
            &self.main.path(),
        );
        assert!(self
            .main
            .path()
            .join(".git/worktrees")
            .join(self.old.file_name().expect("name"))
            .join("gitdir")
            .is_file());
    }
    fn hook(&self, name: &str, script: &str) {
        let dir = self.main.path().join(".git/hooks");
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).expect("hook");
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("executable");
    }
}

#[test]
fn old_and_new_checkout_use_real_paths_and_keep_registrations() {
    let f = Moved::new();
    let before = fs::read(f.old.join(".git")).expect("link");
    let new = add(&f.main.path(), "new");
    assert_eq!(new.parent(), Some(f.root.as_path()));
    f.cmd()
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicates::str::contains("orphaned").not());
    f.cmd()
        .args(["exec", "old", "--", "git", "status", "--short"])
        .assert()
        .success();
    assert_eq!(before, fs::read(f.old.join(".git")).expect("link"));
    f.check();
    wt(&f.old).arg("remove").assert().success();
    f.cmd().args(["remove", "new"]).assert().success();
    assert!(!new.exists() && !f.old.exists());
}

#[test]
fn merge_and_prune_both_registration_forms() {
    for old_first in [true, false] {
        let f = Moved::new();
        let new = add(&f.main.path(), "new");
        let (source, name) = if old_first {
            (&f.old, "old")
        } else {
            (&new, "new")
        };
        commit_file(source, "added", "ok", "change");
        f.cmd().args(["merge", name]).assert().success();
        assert_eq!(
            fs::read(f.main.path().join("added")).expect("landed"),
            b"ok"
        );
        assert!(!source.exists());
        f.cmd().args(["prune", "--execute"]).assert().success();
        assert!(!new.exists() && !f.old.exists());
    }
}

#[test]
fn dirty_and_locked_worktrees_survive_cleanup() {
    let f = Moved::new();
    fs::write(f.old.join("README.md"), "edit").expect("dirty");
    f.cmd().args(["remove", "old"]).assert().failure();
    f.cmd().args(["prune", "--execute"]).assert().success();
    assert_eq!(fs::read(f.old.join("README.md")).expect("dirty"), b"edit");
    run_git(&["restore", "README.md"], &f.old);
    run_git(
        &["worktree", "lock", f.old.to_str().expect("old")],
        &f.main.path(),
    );
    f.cmd()
        .args(["remove", "old", "--force"])
        .assert()
        .failure();
    f.check();
    assert!(f.old.exists());
}

#[test]
fn missing_root_does_not_prune_git_metadata() {
    let f = Moved::new();
    fs::rename(&f.root, f.outside.path().join("offline")).expect("offline");
    for args in [["remove", "old"], ["prune", "--execute"], ["merge", "old"]] {
        f.cmd().args(args).assert().failure();
        f.check();
    }
}

#[test]
fn no_implicit_alias_or_writable_or_retargeted_root() {
    let f = Moved::new();
    run_git(
        &["config", "--unset", "wt.externalWorktrees"],
        &f.main.path(),
    );
    f.cmd().args(["remove", "old"]).assert().code(5);
    run_git(
        &[
            "config",
            "wt.externalWorktrees",
            f.root.to_str().expect("path"),
        ],
        &f.main.path(),
    );
    fs::set_permissions(&f.root, fs::Permissions::from_mode(0o777)).expect("mode");
    f.cmd().args(["remove", "old"]).assert().code(5);
    fs::set_permissions(&f.root, fs::Permissions::from_mode(0o700)).expect("mode");
    let alias = f.main.path().join(".worktrees");
    fs::remove_file(&alias).expect("unlink");
    symlink(f.outside.path(), alias).expect("retarget");
    f.cmd().args(["remove", "old"]).assert().code(5);
    f.check();
}

#[test]
fn leaf_symlink_is_never_an_alias() {
    let f = Moved::new();
    let saved = f.outside.path().join("saved");
    fs::rename(&f.old, &saved).expect("move");
    symlink(&saved, &f.old).expect("replace");
    f.cmd().args(["remove", "old", "--force"]).assert().code(5);
    assert!(saved.join(".git").exists());
    f.check();
}

#[test]
fn replacement_after_ref_verification_preserves_checkout() {
    let f = Moved::new();
    f.hook(
        "reference-transaction",
        r#"test "$1" = committed || exit 0
test ! -d .git/original || exit 0
for path in .worktrees/old--*; do mv "$path" .git/original; cp -R .git/original "$path"; done"#,
    );
    f.cmd().args(["remove", "old"]).assert().failure();
    assert!(f.main.path().join(".git/original/.git").exists());
    assert!(f.old.join(".git").exists());
    f.check();
}

#[test]
fn alias_swap_after_merge_stops_cleanup_and_protects_active_journal() {
    let f = Moved::new();
    commit_file(&f.old, "added", "ok", "change");
    f.hook(
        "post-merge",
        r#"mv .worktrees .previous-link
ln -s "$(readlink .previous-link)" .worktrees"#,
    );
    f.cmd().args(["merge", "old"]).assert().success();
    assert!(f.main.path().join("added").exists());
    assert!(f
        .main
        .path()
        .join(".git/wt-core/merge-operation.json")
        .exists());
    f.cmd().args(["remove", "old"]).assert().failure();
    f.cmd().args(["prune", "--execute"]).assert().failure();
    f.cmd().args(["merge", "--continue"]).assert().failure();
    f.check();
    assert!(f.old.join(".git").exists());
}

#[test]
fn unsafe_parent_and_ambiguous_config_fail_closed() {
    let f = Moved::new();
    fs::set_permissions(f.outside.path(), fs::Permissions::from_mode(0o777)).expect("mode");
    f.cmd().args(["remove", "old"]).assert().code(5);
    fs::set_permissions(f.outside.path(), fs::Permissions::from_mode(0o700)).expect("mode");
    run_git(
        &[
            "config",
            "--add",
            "wt.externalWorktrees",
            f.root.to_str().expect("path"),
        ],
        &f.main.path(),
    );
    f.cmd().args(["prune", "--execute"]).assert().code(5);
    f.check();
}

#[test]
fn changed_admin_branch_is_rejected() {
    let f = Moved::new();
    let other = add(&f.main.path(), "unrelated");
    let prior = fs::read(f.old.join(".git")).expect("old");
    fs::copy(other.join(".git"), f.old.join(".git")).expect("replace link");
    f.cmd().args(["remove", "old", "--force"]).assert().code(5);
    fs::write(f.old.join(".git"), prior).expect("restore");
    f.check();
    assert!(other.join(".git").exists());
}

#[test]
fn alias_swap_before_prune_preserves_checkout() {
    let f = Moved::new();
    f.hook(
        "reference-transaction",
        r#"test "$1" = committed || exit 0
test ! -L .git/first-link || exit 0
mv .worktrees .git/first-link
ln -s "$(readlink .git/first-link)" .worktrees"#,
    );
    f.cmd().args(["prune", "--execute"]).assert().success();
    assert!(f.main.path().join(".git/first-link").is_symlink());
    assert!(f.old.exists());
    f.check();
}

#[test]
fn old_registration_as_linked_destination_keeps_its_identity() {
    let f = Moved::new();
    let source = add(&f.main.path(), "next");
    let admin = fs::read(f.old.join(".git")).expect("old registration");
    commit_file(&source, "feature", "added", "change");
    f.cmd()
        .args(["merge", "next", "--into", "old", "--inspect"])
        .assert()
        .success();
    f.cmd()
        .args(["merge", "next", "--into", "old"])
        .assert()
        .success();
    assert!(!source.exists());
    assert_eq!(fs::read(f.old.join("feature")).expect("landed"), b"added");
    assert_eq!(fs::read(f.old.join(".git")).expect("registration"), admin);
    assert!(!f.main.path().join("feature").exists());
    f.check();
}

#[test]
fn new_worktree_shared_links_resolve_to_the_original_project() {
    let f = Moved::new();
    let repo = f.main.path();
    fs::create_dir(repo.join(".wt")).expect("config");
    fs::write(repo.join(".wt/symlinks"), "shared.txt\n").expect("shared file config");
    fs::write(repo.join("shared.txt"), "shared").expect("shared file");
    let added = add(&repo, "links");
    assert_eq!(
        fs::canonicalize(added.join("shared.txt")).expect("link"),
        repo.join("shared.txt")
    );
}

#[test]
fn navigation_rejects_replaced_git_link() {
    let f = Moved::new();
    fs::remove_file(f.old.join(".git")).expect("unlink");
    f.cmd().args(["go", "old"]).assert().code(5);
    f.check();
}

#[test]
fn symlinked_registration_cannot_authorize_removal() {
    let f = Moved::new();
    let file = f
        .main
        .path()
        .join(".git/worktrees")
        .join(f.old.file_name().expect("name"))
        .join("gitdir");
    let moved = file.with_extension("saved");
    fs::rename(&file, &moved).expect("move");
    symlink(moved, file).expect("link");
    f.cmd().args(["remove", "old", "--force"]).assert().code(5);
    f.check();
}

#[test]
fn add_refuses_post_checkout_redirect() {
    let f = Moved::new();
    f.hook(
        "post-checkout",
        r#"dir=$(pwd)
mv "$dir" "$dir.saved"
ln -s "$dir.saved" "$dir""#,
    );
    f.cmd()
        .args(["add", "new", "--print-cd-path"])
        .assert()
        .code(5);
    f.check();
}

#[test]
fn redirected_checkout_admin_link_is_rejected() {
    let f = Moved::new();
    let admin = f
        .main
        .path()
        .join(".git/worktrees")
        .join(f.old.file_name().expect("name"));
    let alias = f.outside.path().join("admin");
    symlink(admin, &alias).expect("redirect");
    fs::write(f.old.join(".git"), format!("gitdir: {}\n", alias.display())).expect("git link");
    f.cmd().args(["go", "old"]).assert().code(5);
    f.check();
}

#[test]
fn listing_external_siblings_has_a_bounded_git_invocation_count() {
    let f = Moved::new();
    let count = |label: &str| {
        let trace = f.outside.path().join(label);
        f.cmd()
            .env("GIT_TRACE2_EVENT", &trace)
            .args(["list", "--json"])
            .assert()
            .success();
        fs::read_to_string(trace)
            .expect("trace")
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("event")["event"] == "start"
            })
            .count()
    };
    let before = count("first");
    for branch in ["second", "third", "fourth"] {
        add(&f.main.path(), branch);
    }
    assert!(before > 0);
    assert_eq!(count("after"), before);
    fs::copy(f.main.path().join(".git/HEAD"), f.old.join(".git")).expect("replace link");
    f.cmd().args(["list", "--json"]).assert().code(5);
}

#[test]
fn targeted_remove_checks_siblings_without_per_checkout_git_calls() {
    let f = Moved::new();
    let remove = |branch: &str| {
        let trace = f.outside.path().join(branch);
        f.cmd()
            .env("GIT_TRACE2_EVENT", &trace)
            .args(["remove", branch])
            .assert()
            .success();
        fs::read_to_string(trace)
            .expect("trace")
            .lines()
            .filter(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("event")["event"] == "start"
            })
            .count()
    };
    add(&f.main.path(), "first");
    let before = remove("first");
    for branch in ["second", "third", "fourth"] {
        add(&f.main.path(), branch);
    }
    let target = add(&f.main.path(), "target");
    assert!(before > 0);
    assert_eq!(remove("target"), before);
    assert!(!target.exists());
    f.check();
    fs::copy(f.main.path().join(".git/HEAD"), f.old.join(".git")).expect("replace link");
    f.cmd()
        .args(["remove", "second", "--force"])
        .assert()
        .code(5);
    run_git(
        &["show-ref", "--verify", "refs/heads/second"],
        &f.main.path(),
    );
}
