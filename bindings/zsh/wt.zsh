# wt — Git worktree manager (Zsh binding)
# Source this file in your .zshrc:
#   source path/to/bindings/zsh/wt.zsh

# Match complete path components, not merely a textual prefix.
wt__path_is_within() {
    [[ "$1" == "$2" || "$1" == "$2"/* ]]
}

wt() {
    emulate -L zsh

    local cmd="${1:-}"

    case "$cmd" in
        add)
            shift

            # Preserve native help/version output.
            local arg
            for arg in "$@"; do
                case "$arg" in
                    -h|--help|-V|--version)
                        wt-core add "$@"
                        return $?
                        ;;
                esac
            done

            # JSON is a caller-selected machine format. Do not append a
            # path-only flag, which would otherwise change the JSON stream.
            local want_json=false
            for arg in "$@"; do
                [[ "$arg" == "--json" ]] && want_json=true
            done
            if [[ "$want_json" == true ]]; then
                wt-core add "$@"
                return $?
            fi

            local target rc
            # Keep stdout private for the path while leaving stderr inherited so
            # setup recommendations and warnings remain visible on success.
            target=$(wt-core add "$@" --print-cd-path)
            rc=$?
            if [[ $rc -eq 0 ]] && [[ -n "$target" ]]; then
                cd "$target" || return 1
            else
                return $rc
            fi
            ;;
        go)
            shift

            # Preserve native help/version output.
            local want_json=false
            local arg
            for arg in "$@"; do
                case "$arg" in
                    -h|--help|-V|--version)
                        wt-core go "$@"
                        return $?
                        ;;
                esac
            done

            # Detect if the caller explicitly asked for --json
            for arg in "$@"; do
                [[ "$arg" == "--json" ]] && want_json=true
            done

            if [[ "$want_json" == true ]]; then
                wt-core go "$@"
                return $?
            fi

            local target rc
            # --print-cd-path works with the interactive picker:
            # the picker UI renders on stderr/tty, the path goes to stdout.
            target=$(wt-core go "$@" --print-cd-path)
            rc=$?
            if [[ $rc -eq 0 ]] && [[ -n "$target" ]]; then
                cd "$target" || return 1
            else
                return $rc
            fi
            ;;
        remove)
            shift

            # Preserve native help/version output.
            local want_json=false
            local arg
            for arg in "$@"; do
                case "$arg" in
                    -h|--help|-V|--version)
                        wt-core remove "$@"
                        return $?
                        ;;
                esac
            done

            # Detect if the caller explicitly asked for --json
            for arg in "$@"; do
                [[ "$arg" == "--json" ]] && want_json=true
            done

            if [[ "$want_json" == true ]]; then
                local cwd_before nav_file output rc
                cwd_before=$(pwd -P)
                nav_file=$(mktemp "${TMPDIR:-/tmp}/wt-core-nav.XXXXXX") || return 1
                output=$(wt-core remove "$@" --navigation-file "$nav_file")
                rc=$?
                if [[ $rc -eq 0 ]]; then
                    local nav_fd nav_action nav_removed nav_root
                    exec {nav_fd}<"$nav_file"
                    IFS= read -r -d $'\0' nav_action <&$nav_fd
                    IFS= read -r -d $'\0' nav_removed <&$nav_fd
                    IFS= read -r -d $'\0' nav_root <&$nav_fd
                    exec {nav_fd}<&-
                    if [[ "$nav_action" == reset ]] && [[ -n "$nav_removed" ]] \
                        && [[ -n "$nav_root" ]] \
                        && wt__path_is_within "$cwd_before" "$nav_removed"; then
                        cd "$nav_root" || true
                    fi
                fi
                rm -f "$nav_file"
                printf '%s\n' "$output"
                return $rc
            fi

            local cwd_before
            cwd_before=$(pwd -P)
            # --print-paths is the stable legacy three-line protocol:
            # removed_path, repo_root, branch. Branch cleanup status is private
            # navigation metadata so partial cleanup is not reported as complete.
            local keep_branch=false
            for arg in "$@"; do
                [[ "$arg" == "--keep-branch" ]] && keep_branch=true
            done
            # stderr is left connected to the terminal so the interactive picker
            # (if triggered) renders correctly and errors are visible.
            local nav_file
            nav_file=$(mktemp "${TMPDIR:-/tmp}/wt-core-nav.XXXXXX") || return 1
            local result
            result=$(wt-core remove "$@" --print-paths --navigation-file "$nav_file")
            local rc=$?
            if [[ $rc -eq 0 ]]; then
                local removed_path repo_root branch branch_deleted
                removed_path=$(printf '%s\n' "$result" | sed -n '1p')
                repo_root=$(printf '%s\n' "$result" | sed -n '2p')
                branch=$(printf '%s\n' "$result" | sed -n '3p')
                local nav_fd nav_action nav_removed nav_root
                exec {nav_fd}<"$nav_file"
                IFS= read -r -d $'\0' nav_action <&$nav_fd
                IFS= read -r -d $'\0' nav_removed <&$nav_fd
                IFS= read -r -d $'\0' nav_root <&$nav_fd
                IFS= read -r -d $'\0' branch_deleted <&$nav_fd
                exec {nav_fd}<&-
                branch_deleted=${branch_deleted:-false}
                rm -f "$nav_file"
                if wt__path_is_within "$cwd_before" "$removed_path"; then
                    cd "$repo_root" || true
                fi
                if [[ "$keep_branch" == true || "$branch_deleted" != true ]]; then
                    echo "Removed worktree and kept branch '${branch}'"
                else
                    echo "Removed worktree and branch '${branch}'"
                fi
            else
                rm -f "$nav_file"
                return $rc
            fi
            ;;
        merge)
            shift

            # Preserve native help/version output.
            local arg
            for arg in "$@"; do
                case "$arg" in
                    -h|--help|-V|--version)
                        wt-core merge "$@"
                        return $?
                        ;;
                esac
            done

            # Status and abort do not remove a worktree. Continue can finish
            # source cleanup, so consume the navigation side channel even in
            # its lifecycle output modes.
            for arg in "$@"; do
                case "$arg" in
                    --status|--abort|--finish|--finish=*)
                        wt-core merge "$@"
                        return $?
                        ;;
                    --continue)
                        local cwd_before nav_file output rc
                        cwd_before=$(pwd -P)
                        nav_file=$(mktemp "${TMPDIR:-/tmp}/wt-core-nav.XXXXXX") || return 1
                        output=$(wt-core merge "$@" --navigation-file "$nav_file")
                        rc=$?
                        if [[ $rc -eq 0 ]] && [[ -f "$nav_file" ]]; then
                            local nav_fd nav_action nav_removed nav_root
                            exec {nav_fd}<"$nav_file"
                            IFS= read -r -d $'\0' nav_action <&$nav_fd
                            IFS= read -r -d $'\0' nav_removed <&$nav_fd
                            IFS= read -r -d $'\0' nav_root <&$nav_fd
                            exec {nav_fd}<&-
                            if [[ "$nav_action" == reset ]] && [[ -n "$nav_removed" ]] \
                                && [[ -n "$nav_root" ]] \
                                && wt__path_is_within "$cwd_before" "$nav_removed"; then
                                cd "$nav_root" || true
                            fi
                        fi
                        rm -f "$nav_file"
                        printf '%s\n' "$output"
                        return $rc
                        ;;
                esac
            done

            # Detect if the caller explicitly asked for --json
            local want_json=false
            for arg in "$@"; do
                [[ "$arg" == "--json" ]] && want_json=true
            done

            # Inspection is a read-only protocol. Bypass navigation metadata
            # and legacy path parsing for every output mode.
            for arg in "$@"; do
                if [[ "$arg" == "--inspect" ]]; then
                    wt-core merge "$@"
                    return $?
                fi
            done

            if [[ "$want_json" == true ]]; then
                local cwd_before nav_file output rc
                cwd_before=$(pwd -P)
                nav_file=$(mktemp "${TMPDIR:-/tmp}/wt-core-nav.XXXXXX") || return 1
                output=$(wt-core merge "$@" --navigation-file "$nav_file")
                rc=$?
                if [[ $rc -eq 0 ]]; then
                    local nav_fd nav_action nav_removed nav_root
                    exec {nav_fd}<"$nav_file"
                    IFS= read -r -d $'\0' nav_action <&$nav_fd
                    IFS= read -r -d $'\0' nav_removed <&$nav_fd
                    IFS= read -r -d $'\0' nav_root <&$nav_fd
                    exec {nav_fd}<&-
                    if [[ "$nav_action" == reset ]] && [[ -n "$nav_removed" ]] \
                        && [[ -n "$nav_root" ]] \
                        && wt__path_is_within "$cwd_before" "$nav_removed"; then
                        cd "$nav_root" || true
                    fi
                fi
                rm -f "$nav_file"
                printf '%s\n' "$output"
                return $rc
            fi

            local cwd_before
            cwd_before=$(pwd -P)
            # --print-paths-v2 preserves the six legacy fields and appends
            # destination_path as field seven.
            local result
            result=$(wt-core merge "$@" --print-paths-v2)
            local rc=$?
            if [[ $rc -eq 0 ]]; then
                local repo_root branch mainline cleaned_up removed_path pushed destination_path
                repo_root=$(printf '%s\n' "$result" | sed -n '1p')
                branch=$(printf '%s\n' "$result" | sed -n '2p')
                mainline=$(printf '%s\n' "$result" | sed -n '3p')
                cleaned_up=$(printf '%s\n' "$result" | sed -n '4p')
                removed_path=$(printf '%s\n' "$result" | sed -n '5p')
                pushed=$(printf '%s\n' "$result" | sed -n '6p')
                destination_path=$(printf '%s\n' "$result" | sed -n '7p')
                # A worktree may be gone even when branch cleanup is pending;
                # never leave the caller inside that deleted directory.
                if [[ -n "$removed_path" ]]; then
                    if wt__path_is_within "$cwd_before" "$removed_path"; then
                        cd "$repo_root" || true
                    fi
                fi
                echo "Merged '${branch}' into ${mainline}"
                echo "Destination worktree: ${destination_path}"
                if [[ "$cleaned_up" == "true" ]]; then
                    echo "Removed worktree and branch '${branch}'"
                fi
                if [[ "$pushed" == "true" ]]; then
                    echo "Pushed ${mainline} to origin"
                fi
            else
                return $rc
            fi
            ;;
        "")
            wt-core --help
            ;;
        *)
            wt-core "$@"
            ;;
    esac
}
