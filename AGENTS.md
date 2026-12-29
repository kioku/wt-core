# AGENTS.md — wt-core

## Project

`wt-core` is a Rust CLI that manages Git worktree lifecycles. It provides `capabilities`, `add`, `go`, `exec`, `list`, `remove`, `merge`, `diff`, `materialize`, `prune`, `doctor`, `setup`, and `init` commands. Thin shell bindings (Nu, Bash, Zsh, Fish) wrap the binary to handle `cd` in the parent shell. All Git/worktree logic lives in Rust; wrappers stay trivial.

## Repository layout

```
src/           Rust source (cli, domain, git, worktree, output, error)
bindings/      Shell wrappers (nu, bash, zsh, fish)
tests/         Integration tests (temp git repos)
.github/       CI workflows, hooks, CODEOWNERS
.ast-grep/     Structural lint rules (Rust)
scripts/       Dev tooling (hook installer)
```

## Development cycle

Use disposable Git repositories for lifecycle tests. Check the installed hooks and run any missing gates directly. Test the compiled CLI and affected shell entry points.

- Check default and minimal builds with `cargo check --locked --all-targets` and `cargo check --locked --no-default-features`.
- Check formatting, Clippy, `cargo test --locked --no-fail-fast` and `ast-grep scan src/`. Use the Rust version in the manifest for compatibility checks.
- For binding changes, run the Bash, Zsh, Fish and Nushell suites in `tests/bindings` with the candidate binary on PATH. Include the portable Nushell suite.
- For list performance, compare release builds with `scripts/bench-list.py` and keep subprocess-count assertions deterministic. Avoid wall-clock thresholds in CI.
- Preserve JSON fields, exit codes and child streams. Exercise competing operations and recovery before changing lifecycle locks or journals.

### On every commit (pre-commit hook)

1. **cargo fmt** — auto-formats staged `.rs` files and re-stages them
2. **cargo clippy** — lints with `-D warnings`; blocks commit on failure
3. **cargo test** — runs the full test suite; blocks commit on failure
4. **ast-grep** — structural lint rules (nesting depth, no-unwrap, no-nested-if, etc.); blocks commit on failure

## Conventions

- Conventional commits, no scopes, lowercase descriptions
- Structured application errors with stable exit codes (0–5). Preserve native child status for `exec`.
- `--json` and `--print-cd-path` output modes for machine consumption
- Worktree paths: `<repo>/.worktrees/<slug>--<8hex>/`
- Main worktree is never removable
- `remove` checks the expected branch tip before deletion. Respect `--keep-branch` and report partial cleanup.

## Releases

Keep the major version at zero. Use a minor release for breaking changes or
significant features. Patch releases preserve compatibility. Document breaking
changes and migration steps in the changelog.
