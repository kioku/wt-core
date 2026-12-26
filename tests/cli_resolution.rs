mod fixtures;
use assert_cmd::Command;
use fixtures::{run_git, TestRepo};
use std::fs;

fn check(repo: &TestRepo, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::new(assert_cmd::cargo_bin!("wt-core"))
        .current_dir(repo.path())
        .args(args)
        .assert()
}

fn linked() -> TestRepo {
    let repo = TestRepo::new();
    run_git(
        &["worktree", "add", "-b", "topic", "checkout"],
        &repo.path(),
    );
    repo
}

fn refused(repo: &TestRepo) {
    check(repo, &["doctor", "--json"]).code(5);
    check(repo, &["go", "topic", "--print-cd-path"])
        .code(5)
        .stdout("");
    check(
        repo,
        &[
            "exec",
            "topic",
            "--json",
            "--",
            "git",
            "branch",
            "unexpected",
        ],
    )
    .code(5)
    .stderr(predicates::str::contains("exec_resolved").not());
    assert!(!repo.path().join(".git/refs/heads/unexpected").exists());
}

use predicates::prelude::*;

#[test]
fn rejects_independent_repository_at_registered_path() {
    let repo = linked();
    let path = repo.path().join("checkout");
    fs::rename(&path, repo.path().join("saved")).expect("save original");
    run_git(&["init", "-b", "topic", "checkout"], &repo.path());
    refused(&repo);
}

#[test]
fn rejects_different_admin_entry_even_with_same_commit() {
    let repo = linked();
    run_git(
        &["worktree", "add", "-b", "topic-more", "other"],
        &repo.path(),
    );
    fs::copy(
        repo.path().join("other/.git"),
        repo.path().join("checkout/.git"),
    )
    .expect("replace link");
    refused(&repo);
}

#[test]
fn resolves_exact_branch_with_matching_tag() {
    let repo = linked();
    run_git(&["tag", "topic"], &repo.path());
    run_git(&["worktree", "lock", "checkout"], &repo.path());
    check(
        &repo,
        &["exec", "topic", "--", "git", "symbolic-ref", "HEAD"],
    )
    .success()
    .stdout("refs/heads/topic\n");
}

#[test]
fn rejects_ambiguous_branch_registration() {
    let repo = linked();
    run_git(
        &["worktree", "add", "--force", "other", "topic"],
        &repo.path(),
    );
    check(
        &repo,
        &["exec", "topic", "--", "git", "symbolic-ref", "HEAD"],
    )
    .code(5);
}

#[cfg(unix)]
#[test]
fn redirected_external_alias_never_executes() {
    let repo = TestRepo::new();
    let root = tempfile::tempdir().expect("external root");
    let original = root.path().canonicalize().expect("root");
    let alias = repo.path().join(".worktrees");
    fs::create_dir(&alias).expect("managed root");
    run_git(
        &["worktree", "add", "-b", "topic", ".worktrees/checkout"],
        &repo.path(),
    );
    fs::rename(&alias, original.join("trusted")).expect("save original");
    run_git(
        &[
            "config",
            "wt.externalWorktrees",
            original.join("trusted").to_str().expect("utf8"),
        ],
        &repo.path(),
    );
    std::os::unix::fs::symlink(original.join("trusted"), &alias).expect("alias");
    check(
        &repo,
        &["exec", "topic", "--", "git", "symbolic-ref", "HEAD"],
    )
    .success();
    fs::remove_file(&alias).expect("unlink alias");
    std::os::unix::fs::symlink(&original, &alias).expect("redirect");
    refused(&repo);
}

#[test]
fn matching_tag_does_not_make_an_unmerged_checkout_prunable() {
    let repo = linked();
    let checkout = repo.path().join("checkout");
    fs::write(checkout.join("new"), "unique").expect("write change");
    run_git(&["add", "new"], &checkout);
    run_git(&["commit", "-m", "unique"], &checkout);
    run_git(&["tag", "topic", "main"], &repo.path());
    check(&repo, &["prune", "--json"])
        .success()
        .stdout(predicates::str::contains("\"prunable\":0"));
    check(&repo, &["prune", "--execute", "--json"])
        .success()
        .stdout(predicates::str::contains("\"pruned\":[]"));
    check(
        &repo,
        &["exec", "topic", "--", "git", "symbolic-ref", "HEAD"],
    )
    .success()
    .stdout("refs/heads/topic\n");
    assert!(checkout.join("new").exists());
}

#[test]
fn ordinary_navigation_checks_identity_with_bounded_git_calls() {
    let repo = linked();
    let trace = repo.path().join("events");
    Command::new(assert_cmd::cargo_bin!("wt-core"))
        .current_dir(repo.path().join("checkout"))
        .env("GIT_TRACE2_EVENT", &trace)
        .args(["go", "topic", "--json"])
        .assert()
        .success();
    let starts = fs::read_to_string(trace)
        .expect("trace")
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line).expect("event")["event"] == "start"
        })
        .count();
    assert!((1..=4).contains(&starts), "unexpected Git count {starts}");
}

#[test]
fn rejects_duplicate_admin_backlinks_to_the_same_checkout() {
    let repo = linked();
    let admins = repo.path().join(".git/worktrees");
    let copy = admins.join("duplicate");
    fs::create_dir(&copy).expect("duplicate");
    for name in ["gitdir", "HEAD", "commondir"] {
        fs::copy(admins.join("checkout").join(name), copy.join(name)).expect("copy admin file");
    }
    refused(&repo);
}

#[cfg(unix)]
#[test]
fn rejects_another_registration_redirected_to_the_selected_checkout() {
    let repo = linked();
    run_git(&["worktree", "add", "-b", "other", "other"], &repo.path());
    fs::rename(repo.path().join("other"), repo.path().join("saved")).expect("save other");
    std::os::unix::fs::symlink(repo.path().join("checkout"), repo.path().join("other"))
        .expect("alias");
    refused(&repo);
}

#[test]
fn branch_comparisons_ignore_shadowing_tags() {
    let repo = linked();
    fixtures::commit_file(
        &repo.path().join("checkout"),
        "unique",
        "content",
        "topic change",
    );
    run_git(&["tag", "topic", "refs/heads/main"], &repo.path());
    run_git(&["tag", "main", "refs/heads/topic"], &repo.path());
    let stats = check(&repo, &["list", "--stats", "--json"]).success();
    let data: serde_json::Value = serde_json::from_slice(&stats.get_output().stdout).expect("list");
    assert_eq!(data["worktrees"][1]["stats"]["commits_ahead"], 1);
    check(&repo, &["diff", "topic", "--dry-run"])
        .success()
        .stdout(predicates::str::contains(
            "refs/heads/main...refs/heads/topic",
        ));
    check(
        &repo,
        &["diff", "topic", "--against", "refs/tags/main", "--dry-run"],
    )
    .success()
    .stdout(predicates::str::contains(
        "refs/tags/main...refs/heads/topic",
    ));
    check(&repo, &["prune", "--json"])
        .success()
        .stdout(predicates::str::contains("\"prunable\":0"));
    check(&repo, &["merge", "topic", "--inspect", "--json"])
        .success()
        .stdout(predicates::str::contains("not_merged"));
    check(&repo, &["merge", "topic", "--no-cleanup"]).success();
    assert!(repo.path().join("unique").is_file());
}

#[test]
fn inventory_distinguishes_locked_missing_and_detached_registrations() {
    let repo = linked();
    run_git(
        &["worktree", "lock", "--reason", "reserved", "checkout"],
        &repo.path(),
    );
    run_git(&["worktree", "add", "--detach", "snapshot"], &repo.path());
    fs::rename(repo.path().join("checkout"), repo.path().join("moved")).expect("move checkout");
    for args in [vec!["list", "--json"], vec!["list", "--stats", "--json"]] {
        let listing = check(&repo, &args).success();
        let data: serde_json::Value =
            serde_json::from_slice(&listing.get_output().stdout).expect("list");
        let entries = data["worktrees"].as_array().expect("worktrees");
        let topic = entries
            .iter()
            .find(|e| e["branch"] == "topic")
            .expect("topic");
        assert_eq!(topic["locked"], true);
        assert_eq!(topic["missing"], true);
        assert_eq!(topic["detached"], false);
        assert_eq!(topic["git_prunable"], false);
        assert!(topic["commit_oid"]
            .as_str()
            .expect("tip")
            .starts_with(topic["commit"].as_str().expect("short")));
        assert!(entries
            .iter()
            .any(|e| e["detached"] == true && e["missing"] == false));
    }
    let report = check(&repo, &["doctor", "--json"]).success();
    let data: serde_json::Value =
        serde_json::from_slice(&report.get_output().stdout).expect("doctor");
    assert!(data["diagnostics"]
        .as_array()
        .expect("diagnostics")
        .iter()
        .any(|d| d["reason"] == "missing_checkout"
            && d["next_action"] == "inspect_registration"
            && d["path"].is_string()));
}

#[test]
fn shared_tips_require_only_one_stats_comparison() {
    let repo = linked();
    for i in 0..6 {
        run_git(
            &[
                "worktree",
                "add",
                "-b",
                &format!("other-{i}"),
                &format!("tree-{i}"),
            ],
            &repo.path(),
        );
    }
    let trace = repo.path().join("trace");
    Command::new(assert_cmd::cargo_bin!("wt-core"))
        .current_dir(repo.path())
        .env("GIT_TRACE2_EVENT", &trace)
        .args(["list", "--stats", "--json"])
        .assert()
        .success();
    let events = fs::read_to_string(trace).expect("Git trace");
    for name in ["rev-list", "diff"] {
        let count = events
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|e| e["event"] == "start" && e["argv"][1] == name)
            .count();
        assert_eq!(count, 1, "unexpected {name} calls");
    }
}
