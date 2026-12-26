# wt — Git worktree manager (Nushell binding)
# Source this file in your config.nu:
#   source path/to/bindings/nu/wt.nu

# Root entrypoint (for `wt` / `wt --help` ergonomics).
#
# Intentionally non-exported: Nushell disallows exporting a command with the
# same name as the module (`wt`). This still works when sourced, which is the
# intended integration path (`wt-core init nu`).
def --wrapped wt [
    ...args: string  # Optional passthrough args for wt-core
] {
    if ($args | is-empty) {
        ^wt-core --help
    } else {
        ^wt-core ...$args
    }
}

# Return true only when child is the parent itself or a descendant directory.
# `path relative-to` also succeeds for siblings (`../sibling`), so compare
# complete path components instead of treating successful normalization as a
# containment proof.
def path-is-within [child: string parent: string] {
    let child_parts = (navigation-path-components $child)
    let parent_parts = (navigation-path-components $parent)
    ($child_parts | length) >= ($parent_parts | length) and (
        ($child_parts | take ($parent_parts | length)) == $parent_parts
    )
}

# Canonicalize the nearest surviving ancestor, then append missing components.
# A removed worktree cannot itself be canonicalized; on Windows, temporary
# directory aliases can otherwise differ between existing and missing paths.
def navigation-path-components [path: string] {
    mut ancestor = ($path | path expand --no-symlink)
    mut suffix = []
    while not ($ancestor | path exists) {
        let parent = ($ancestor | path dirname)
        if $parent == $ancestor { break }
        $suffix = ([($ancestor | path basename)] | append $suffix)
        $ancestor = $parent
    }
    ($ancestor | path expand | path split) | append $suffix
}

# Read the NUL-delimited navigation record written by wt-core. This keeps
# paths out of JSON parsing and preserves quotes and backslashes verbatim.
def read-navigation [file: path] {
    open --raw $file
    | bytes split 0x[00]
    | each { |field| $field | decode utf-8 }
}

def navigation-file [] {
    mktemp --tmpdir "wt-core-nav.XXXXXX"
}

# Capture the complete child result so structured stdout is not discarded
# when wt-core intentionally exits non-zero (for example, a JSON conflict
# response). Forward both streams, then raise an error to preserve failure
# status for the caller.
def run-core [args: list<string>] {
    let result = (^wt-core ...$args | complete)
    if $result.exit_code == 0 {
        forward-core-stderr $result
        $result.stdout | str trim
    } else {
        forward-core-failure $result
        error make {msg: ($result.stderr | str trim | default $"wt-core exited with ($result.exit_code)")}
    }
}

def forward-core-failure [result: record] {
    # Print directly rather than returning a pipeline value: stdout must survive
    # the error raised after forwarding, without requiring a POSIX executable.
    if not ($result.stdout | is-empty) {
        print --raw --no-newline $result.stdout
    }
    if not ($result.stderr | is-empty) {
        print --raw --no-newline --stderr $result.stderr
    }
}

def forward-core-stderr [result: record] {
    # Successful lifecycle commands can still emit warnings (for example a
    # branch cleanup that remains pending). Keep them on stderr instead of
    # silently dropping them from the wrapper.
    if not ($result.stderr | is-empty) {
        print --raw --no-newline --stderr $result.stderr
    }
}

# Resolve repository and current-branch context through wt-core itself. Raw
# inherited `git` is deliberately not used here: GIT_COMMON_DIR and related
# hook environments must not redirect a Nushell wrapper to another repository.
def resolve-command-context [repo: any] {
    mut args = ["list" "--json"]
    if $repo != null {
        $args = ($args | append ["--repo" ($repo | into string)])
    }
    let listing = (run-core $args | from json)
    let main = ($listing.worktrees | where is_main | get 0.path)
    let current = ($listing.worktrees | where is_current)
    let branch = if ($current | is-empty) { "" } else { ($current | get 0.branch | default "") }
    { repo: $main, branch: $branch }
}

# List all worktrees
export def "wt list" [
    --repo: path        # Repository path (defaults to cwd)
    --json              # Output as JSON
    --stats             # Include commit and diff stats for each worktree
    --against: string   # Compare stats against this revision (requires --stats)
    --color: string     # When to color stats output: auto, always, never
] {
    mut args = ["list"]
    if $stats { $args = ($args | append "--stats") }
    if $against != null { $args = ($args | append ["--against" $against]) }
    if $color != null { $args = ($args | append ["--color" $color]) }

    let full_args = (build-args $args $repo $json false)
    if $json {
        let output = (run-core $full_args)
        $output
    } else {
        ^wt-core ...$full_args
    }
}

# Create a new worktree and cd into it
export def --env "wt add" [
    branch: string      # Branch name to create
    --base: string      # Base revision in the primary checkout
    --reuse             # Allow a clean managed checkout
    --repo: path        # Repository path (defaults to cwd)
    --json              # Output as JSON (no cd)
] {
    # JSON is the canonical machine format; keep it separate from the
    # legacy path-only output used for the parent-shell cd.
    if $json {
        mut args = (build-args ["add" $branch] $repo true false)
        if $base != null { $args = ($args | append ["--base" $base]) }
        if $reuse { $args = ($args | append "--reuse") }
        let output = (run-core $args)
        $output
    } else {
        mut args = (build-args ["add" $branch] $repo false true)
        if $base != null { $args = ($args | append ["--base" $base]) }
        if $reuse { $args = ($args | append "--reuse") }
        let target = (^wt-core ...$args | str replace --regex '\r?\n$' '')
        cd $target
    }
}

# Switch to an existing worktree
export def --env "wt go" [
    branch?: string       # Branch name (omit for interactive picker)
    --repo: path          # Repository path (defaults to cwd)
    --json                # Output as JSON (no cd)
    --interactive(-i)     # Force the interactive picker (skip auto-select)
] {
    mut args = ["go"]
    if $branch != null { $args = ($args | append $branch) }
    if $interactive { $args = ($args | append "--interactive") }

    if $json {
        let full_args = (build-args $args $repo true false)
        let output = (run-core $full_args)
        $output
    } else {
        # --print-cd-path works with the interactive picker:
        # the picker UI renders on stderr/tty, the path goes to stdout.
        let full_args = (build-args $args $repo false true)
        let target = (^wt-core ...$full_args | str replace --regex '\r?\n$' '')
        cd $target
    }
}

# Remove a worktree, optionally preserving its local branch
export def --env "wt remove" [
    branch?: string  # Branch name (defaults to current worktree)
    --force          # Force removal even if dirty
    --keep-branch    # Preserve the local branch after removing its worktree
    --repo: path     # Repository path (defaults to cwd)
    --json           # Output as JSON
] {
    let cwd_before = (pwd)

    mut args = ["remove"]
    if $branch != null { $args = ($args | append $branch) }
    if $force { $args = ($args | append "--force") }
    if $keep_branch { $args = ($args | append "--keep-branch") }

    if $json {
        # Resolve the repository and inferred branch through sanitized
        # wt-core metadata before moving cwd.
        let context = (resolve-command-context $repo)
        let command_repo = $context.repo
        if $branch == null and $context.branch != "" {
            $args = ($args | append $context.branch)
        }
        cd $command_repo
        let effective_repo = if $repo != null { $command_repo } else { null }
        let nav_file = (navigation-file)
        let full_args = (build-args $args $effective_repo true false | append ["--navigation-file" $nav_file])
        let child = (^wt-core ...$full_args | complete)
        if $child.exit_code != 0 {
            cd $cwd_before
            rm --force $nav_file
            forward-core-failure $child
            error make {msg: ($child.stderr | str trim | default $"wt-core exited with ($child.exit_code)")}
        }
        let output = ($child.stdout | str trim)
        let navigation = if ($nav_file | path exists) {
            try { read-navigation $nav_file } catch { [] }
        } else {
            []
        }
        if (
            (($navigation | get 0 | default "") == "reset")
            and (($navigation | get 1 | default "") != "")
            and (($navigation | get 2 | default "") != "")
            and (path-is-within $cwd_before ($navigation | get 1))
        ) {
            cd ($navigation | get 2)
        } else {
            cd $cwd_before
        }
        rm --force $nav_file
        $output
    } else {
        # --print-paths allows the interactive picker to render on
        # stderr/tty while paths go to stdout (same pattern as `go`
        # with --print-cd-path).
        # Capture stdout separately from the pipeline so that a
        # non-zero exit code raises an error (piping through `| lines`
        # directly would silently swallow the failure). Stderr is inherited,
        # keeping the interactive picker and error messages visible.
        # Resolve the branch before moving to the main worktree. Running the
        # destructive operation from the repository root keeps Nushell's cwd
        # valid even when the selected worktree is removed.
        let context = (resolve-command-context $repo)
        let command_repo = $context.repo
        if $branch == null and $context.branch != "" {
            $args = ($args | append $context.branch)
        }
        cd $command_repo
        let effective_repo = if $repo != null { $command_repo } else { null }
        # --print-paths is the stable legacy three-line protocol:
        # removed_path, repo_root, branch. Branch cleanup status is private
        # navigation metadata so partial cleanup is not reported as complete.
        let nav_file = (navigation-file)
        let full_args = (build-args $args $effective_repo false false | append ["--print-paths" "--navigation-file" $nav_file])
        let output = try { run-core $full_args } catch { |err|
            cd $cwd_before
            rm --force $nav_file
            error make $err
        }
        let lines = ($output | lines)
        let removed_path = ($lines | get 0)
        let repo_root = ($lines | get 1)
        let branch_name = ($lines | get 2)
        let navigation = if ($nav_file | path exists) {
            try { read-navigation $nav_file } catch { [] }
        } else {
            []
        }
        let branch_deleted = (($navigation | get 3 | default "false") == "true")
        rm --force $nav_file

        if (path-is-within $cwd_before $removed_path) {
            cd $repo_root
        }

        if $keep_branch or not $branch_deleted {
            print $"Removed worktree and kept branch '($branch_name)'"
        } else {
            print $"Removed worktree and branch '($branch_name)'"
        }
    }
}

# Merge a worktree's branch into mainline and clean up
export def --env "wt merge" [
    branch?: string  # Branch name (defaults to current worktree)
    --into: string   # Merge into a branch checked out in any worktree
    --inspect        # Inspect topology without mutating the repository
    --status         # Show the managed conflicted-merge operation
    --continue      # Continue after resolving conflicts
    --abort          # Abort and restore the managed merge
    --finish: string # Retire a verified published journal
    --push           # Push mainline to origin after merge
    --no-cleanup     # Keep worktree and branch after merge
    --repo: path     # Repository path (defaults to cwd)
    --json           # Output as JSON
] {
    let cwd_before = (pwd)

    mut args = ["merge"]
    if $branch != null { $args = ($args | append $branch) }
    if $into != null { $args = ($args | append ["--into" $into]) }
    if $inspect { $args = ($args | append "--inspect") }
    if $status { $args = ($args | append "--status") }
    if $continue { $args = ($args | append "--continue") }
    if $abort { $args = ($args | append "--abort") }
    if $finish != null { $args = ($args | append ["--finish" $finish]) }
    if $push { $args = ($args | append "--push") }
    if $no_cleanup { $args = ($args | append "--no-cleanup") }

    if $status or $abort or $finish != null {
        # Status and abort do not remove a worktree. Keep stdout JSON-native
        # when requested and preserve the core exit status.
        let full_args = (build-args $args $repo $json false)
        if $json {
            run-core $full_args
        } else {
            ^wt-core ...$full_args
        }
    } else if $continue {
        # Continuation may remove the source worktree, including only part of
        # cleanup when branch deletion is deferred. Execute from the repository
        # root and consume the private navigation side channel in every output
        # mode so a caller is never left in a deleted cwd.
        let context = (resolve-command-context $repo)
        let command_repo = $context.repo
        cd $command_repo
        let effective_repo = if $repo != null { $command_repo } else { null }
        let nav_file = (navigation-file)
        let full_args = (build-args $args $effective_repo $json false | append ["--navigation-file" $nav_file])
        let child = (^wt-core ...$full_args | complete)
        let navigation = if ($nav_file | path exists) {
            try { read-navigation $nav_file } catch { [] }
        } else {
            []
        }
        if $child.exit_code == 0 {
            if (
                (($navigation | get 0 | default "") == "reset")
                and (($navigation | get 1 | default "") != "")
                and (($navigation | get 2 | default "") != "")
                and (path-is-within $cwd_before ($navigation | get 1))
            ) {
                cd ($navigation | get 2)
            } else {
                cd $cwd_before
            }
            forward-core-stderr $child
            rm --force $nav_file
            $child.stdout | str trim
        } else {
            cd $cwd_before
            rm --force $nav_file
            forward-core-failure $child
            error make {msg: ($child.stderr | str trim | default $"wt-core exited with ($child.exit_code)")}
        }
    } else if $inspect {
        # Inspection is a read-only protocol. Do not add navigation metadata or
        # move cwd; the core command never prunes or mutates in this mode.
        let full_args = (build-args $args $repo $json false)
        if $json {
            run-core $full_args
        } else {
            ^wt-core ...$full_args
        }
    } else if $json {
        # Resolve the repository and inferred branch through sanitized
        # wt-core metadata before moving cwd.
        let context = (resolve-command-context $repo)
        let command_repo = $context.repo
        if $branch == null and not $continue and $context.branch != "" {
            $args = ($args | append $context.branch)
        }
        cd $command_repo
        let effective_repo = if $repo != null { $command_repo } else { null }
        let nav_file = (navigation-file)
        let full_args = (build-args $args $effective_repo true false | append ["--navigation-file" $nav_file])
        let child = (^wt-core ...$full_args | complete)
        if $child.exit_code != 0 {
            cd $cwd_before
            rm --force $nav_file
            forward-core-failure $child
            error make {msg: ($child.stderr | str trim | default $"wt-core exited with ($child.exit_code)")}
        }
        let output = ($child.stdout | str trim)
        let navigation = if ($nav_file | path exists) {
            try { read-navigation $nav_file } catch { [] }
        } else {
            []
        }
        if (
            (($navigation | get 0 | default "") == "reset")
            and (($navigation | get 1 | default "") != "")
            and (($navigation | get 2 | default "") != "")
            and (path-is-within $cwd_before ($navigation | get 1))
        ) {
            cd ($navigation | get 2)
        } else {
            cd $cwd_before
        }
        rm --force $nav_file
        $output
    } else {
        # Resolve the branch before moving to the main worktree. Running the
        # merge from the repository root keeps Nushell's cwd valid when cleanup
        # removes the selected worktree.
        let context = (resolve-command-context $repo)
        let command_repo = $context.repo
        if $branch == null and not $continue and $context.branch != "" {
            $args = ($args | append $context.branch)
        }
        cd $command_repo
        let effective_repo = if $repo != null { $command_repo } else { null }
        # --print-paths-v2 preserves the six legacy fields and appends
        # destination_path as field seven. This lets the binding expose
        # linked-worktree merge destinations without changing v1.
        let full_args = (build-args $args $effective_repo false false | append "--print-paths-v2")
        let output = (run-core $full_args)
        let lines = ($output | lines)
        let repo_root = ($lines | get 0)
        let branch_name = ($lines | get 1)
        let mainline = ($lines | get 2)
        let cleaned_up = ($lines | get 3)
        let removed_path = ($lines | get 4)
        let pushed = ($lines | get 5)
        let destination_path = ($lines | get 6)

        # A worktree may be gone even when branch cleanup is pending; never
        # leave Nushell inside that deleted directory.
        if $removed_path != "" {
            if (path-is-within $cwd_before $removed_path) {
                cd $repo_root
            }
        }

        print $"Merged '($branch_name)' into ($mainline)"
        print $"Destination worktree: ($destination_path)"
        if $cleaned_up == "true" {
            print $"Removed worktree and branch '($branch_name)'"
        }
        if $pushed == "true" {
            print $"Pushed ($mainline) to origin"
        }
    }
}

# Diagnose worktree health
export def "wt doctor" [
    --repo: path  # Repository path (defaults to cwd)
    --json        # Output as JSON
] {
    let args = (build-args ["doctor"] $repo $json false)
    if $json {
        let output = (run-core $args)
        $output
    } else {
        ^wt-core ...$args
    }
}

# Build the argument list for wt-core
def build-args [
    base_args: list<string>
    repo: any
    json: bool
    cd_path: bool
] {
    mut args = $base_args
    if $repo != null { $args = ($args | append ["--repo" ($repo | into string)]) }
    if $json { $args = ($args | append "--json") }
    if $cd_path { $args = ($args | append "--print-cd-path") }
    $args
}
