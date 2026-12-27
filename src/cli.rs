use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(
    name = "wt-core",
    version,
    about = "Portable Git worktree lifecycle manager"
)]
pub struct Cli {
    /// Disable interactive selection and internal Git credential prompts
    #[arg(long, global = true)]
    pub non_interactive: bool,

    /// Limit each read-only ls-remote publication probe in milliseconds
    #[arg(long, global = true, value_parser = clap::value_parser!(u64).range(1..))]
    pub remote_timeout_ms: Option<u64>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Describe supported commands, options and machine output
    Capabilities {
        /// Emit the machine-readable command inventory
        #[arg(long)]
        json: bool,
    },
    /// List all worktrees in the repository
    List {
        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Include commit and diff stats for each worktree
        #[arg(long)]
        stats: bool,

        /// Compare stats against this revision (defaults to resolved mainline)
        #[arg(long, requires = "stats")]
        against: Option<String>,

        /// When to color stats output
        #[arg(long, value_enum, default_value_t = ColorChoice::Auto)]
        color: ColorChoice,
    },

    /// Create a new worktree and branch
    Add {
        /// Branch name to create
        branch: String,

        /// Reuse a verified clean, unlocked managed checkout if it exists
        #[arg(long, conflicts_with = "base")]
        reuse: bool,

        /// Base revision in the primary checkout (defaults to its HEAD without remote tracking)
        #[arg(long)]
        base: Option<String>,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Print only the worktree path (legacy shell-wrapper output)
        ///
        /// When combined with --json, JSON output takes precedence.
        #[arg(long)]
        print_cd_path: bool,
    },

    /// Switch to an existing worktree
    Go {
        /// Branch name of the worktree to switch to
        branch: Option<String>,

        /// Force the interactive picker (skip auto-select)
        #[arg(short, long, conflicts_with_all = ["branch", "json"])]
        interactive: bool,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Print only the worktree path (legacy shell-wrapper output)
        ///
        /// When combined with --json, JSON output takes precedence.
        #[arg(long)]
        print_cd_path: bool,
    },

    /// Execute a command in an existing worktree
    Exec {
        /// Branch name of the worktree to execute in
        branch: String,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Emit one resolved-worktree metadata line on stderr
        /// (child stderr follows on the same stream)
        #[arg(long)]
        json: bool,

        /// Create a new JSON Lines file for resolution and launch diagnostics
        #[arg(long)]
        metadata_file: Option<PathBuf>,

        /// Command and arguments to execute; must follow `--`
        #[arg(last = true, required = true, num_args = 1.., value_name = "COMMAND")]
        command: Vec<OsString>,
    },

    /// Remove a worktree and its local branch
    Remove {
        /// Branch name (defaults to current worktree's branch)
        branch: Option<String>,

        /// Force removal even if dirty; use -D for branch deletion unless the branch is kept
        #[arg(long)]
        force: bool,

        /// Remove the worktree but preserve its local branch
        #[arg(long)]
        keep_branch: bool,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Print removed_path, repo_root, and branch (one per line; legacy shell-wrapper output)
        ///
        /// When combined with --json, JSON output takes precedence.
        #[arg(long)]
        print_paths: bool,

        /// Write wrapper navigation metadata to a private side channel.
        #[arg(long, hide = true, value_name = "PATH")]
        navigation_file: Option<PathBuf>,
    },

    /// Merge a worktree's branch into a checked-out target and clean up
    Merge {
        /// Branch name (defaults to current worktree's branch)
        branch: Option<String>,

        /// Merge into this branch checked out in the main or a linked worktree
        #[arg(long, value_name = "BRANCH")]
        into: Option<String>,

        /// Inspect merge topology without merging, cleaning up, or pushing
        #[arg(
            long,
            conflicts_with_all = [
                "push",
                "no_cleanup",
                "print_paths",
                "print_paths_v2",
                "status",
                "continue_merge",
                "abort"
            ]
        )]
        inspect: bool,

        /// Show the managed conflicted-merge operation
        #[arg(
            long,
            conflicts_with_all = [
                "branch",
                "into",
                "inspect",
                "push",
                "no_cleanup",
                "print_paths",
                "print_paths_v2",
                "continue_merge",
                "abort"
            ]
        )]
        status: bool,

        /// Continue the managed merge after resolving all conflicts
        #[arg(
            long = "continue",
            conflicts_with_all = [
                "branch",
                "into",
                "inspect",
                "push",
                "no_cleanup",
                "print_paths",
                "print_paths_v2",
                "status",
                "abort"
            ]
        )]
        continue_merge: bool,

        /// Abort the managed merge and restore the destination
        #[arg(
            long,
            conflicts_with_all = [
                "branch",
                "into",
                "inspect",
                "push",
                "no_cleanup",
                "print_paths",
                "print_paths_v2",
                "status",
                "continue_merge"
            ]
        )]
        abort: bool,

        /// Retire the verified published journal without pushing or cleaning up
        #[arg(long, value_name="OPERATION", conflicts_with_all=["branch","into","status","inspect","continue_merge","abort","push","no_cleanup","print_paths","print_paths_v2","navigation_file"])]
        finish: Option<String>,

        /// Push the target branch to origin after successful merge
        #[arg(long)]
        push: bool,

        /// Keep worktree and branch after merge (skip cleanup)
        #[arg(long)]
        no_cleanup: bool,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,

        /// Print merge info (repo_root, branch, mainline, cleaned_up, removed_path, pushed — one per line; legacy shell-wrapper output)
        ///
        /// When combined with --json, JSON output takes precedence.
        #[arg(long)]
        print_paths: bool,

        /// Print version 2 merge info, including destination_path, for shell wrappers
        ///
        /// When combined with --json, JSON output takes precedence.
        #[arg(long)]
        print_paths_v2: bool,

        /// Write wrapper navigation metadata to a private side channel.
        #[arg(long, hide = true, value_name = "PATH")]
        navigation_file: Option<PathBuf>,
    },

    /// Materialize an explicit detached checkout at a workspace path
    ///
    /// Creates a clean detached checkout for a full commit SHA at an explicit
    /// absolute --workspace-root. When --cache-root is provided, wt-core keeps
    /// a conservative bare mirror cache under <cache-root>/<safe-repo-key>.git
    /// and serializes refreshes per repository. When --object-source is
    /// provided, it is treated as a read-only bare repository and takes
    /// precedence over cache use. JSON output includes repository,
    /// workspace_path, cache_path, requested_ref, requested_sha,
    /// resolved_commit, mode, cache_status, source, and timings_ms.
    Materialize {
        /// Relative owner/repository-style repository slug
        #[arg(long)]
        repo_slug: String,

        /// Remote repository URL used for fetching or cache population
        #[arg(long)]
        remote_url: Option<String>,

        /// Ref used as fetch/reachability context
        #[arg(long = "ref")]
        ref_: Option<String>,

        /// Full 40-character commit SHA to check out
        #[arg(long)]
        sha: String,

        /// Absolute directory containing wt-core bare mirror caches
        #[arg(long)]
        cache_root: Option<PathBuf>,

        /// Absolute path where the detached workspace will be created
        #[arg(long)]
        workspace_root: PathBuf,

        /// Absolute path to a read-only bare repository used as an object source
        #[arg(long)]
        object_source: Option<PathBuf>,

        /// Checkout mode; only detached is supported in this version
        #[arg(long, value_enum, default_value_t = MaterializeMode::Detached)]
        mode: MaterializeMode,

        /// Object copies: auto tries independent reflinks; copy forces byte copying
        #[arg(long, value_enum, default_value_t = MaterializeCopyMode::Auto)]
        copy_mode: MaterializeCopyMode,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Open a difftool for a worktree branch or dirty worktree changes
    Diff {
        /// Branch name of the worktree to diff
        branch: Option<String>,

        /// Compare against this revision (defaults to resolved mainline)
        #[arg(long)]
        against: Option<String>,

        /// Inspect all uncommitted changes in the selected worktree
        #[arg(long)]
        dirty: bool,

        /// Inspect staged changes only in the selected worktree
        #[arg(long)]
        staged: bool,

        /// Inspect unstaged changes only in the selected worktree
        #[arg(long)]
        unstaged: bool,

        /// Git difftool name to use
        #[arg(long)]
        tool: Option<String>,

        /// Print the resolved command without launching difftool
        #[arg(long)]
        dry_run: bool,

        /// Print the resolved command without launching difftool
        #[arg(long)]
        print_command: bool,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,
    },

    /// Remove worktrees and branches fully integrated into a target revision
    Prune {
        /// Actually remove integrated worktrees and branches (default is dry-run)
        #[arg(long)]
        execute: bool,

        /// Force removal of dirty worktrees and use -D for branch deletion
        #[arg(long, requires = "execute")]
        force: bool,

        /// Revision to evaluate integration against (default: auto-detect)
        #[arg(long = "integrated-into", visible_alias = "mainline")]
        integrated_into: Option<String>,

        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Generate .wt/symlinks config from detected project ecosystems
    Setup {
        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Print shell bindings to stdout
    Init {
        /// Shell to generate bindings for
        shell: Shell,
    },

    /// Diagnose worktree and repository health
    Doctor {
        /// Repository path (defaults to current directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Nu,
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaterializeMode {
    Detached,
}

#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorChoice {
    Auto,
    Always,
    Never,
}

/// Filesystem assistance never introduces hardlinks or permanent alternates.
#[derive(ValueEnum, Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaterializeCopyMode {
    Auto,
    Copy,
}
