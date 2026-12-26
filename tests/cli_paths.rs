#![cfg(unix)]
mod fixtures;
use assert_cmd::Command;
use fixtures::{run_git, TestRepo};

fn check(repo: &TestRepo, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::new(assert_cmd::cargo_bin!("wt-core"))
        .current_dir(repo.path())
        .args(args)
        .assert()
}

#[test]
fn resolves_embedded_newline_without_truncating_the_path() {
    let repo = TestRepo::new();
    run_git(
        &["worktree", "add", "-b", "topic", "two\nlines"],
        &repo.path(),
    );
    check(
        &repo,
        &["exec", "topic", "--", "git", "symbolic-ref", "HEAD"],
    )
    .success()
    .stdout("refs/heads/topic\n");

    let out = check(&repo, &["list", "--json"]).success();
    let result: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).expect("JSON");
    assert_eq!(
        result["worktrees"][1]["path"],
        repo.path().join("two\nlines").to_str().expect("path")
    );
    check(&repo, &["go", "topic", "--print-cd-path"])
        .code(5)
        .stdout("");
}
