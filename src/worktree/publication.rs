//! Verify publication and retire a matching merge journal without cleanup.

use super::{
    acquire_merge_lifecycle_lock, clear_operation_state, load_valid_merge_state,
    operation_report_base, state_worktree, validate_operation_worktree,
    verify_operation_generation, MergeOperationReport, MergeOperationState,
};
use crate::domain::RepoRoot;
use crate::error::{AppError, Result};
use crate::git;
use crate::operation_state::MergePhase;

fn finish_key(state: &MergeOperationState) -> String {
    format!("{}-{}", state.operation_id, state.generation)
}

fn verify_publication(repo: &RepoRoot, state: &MergeOperationState) -> Result<()> {
    let invalid = || {
        AppError::conflict("a committed merge with push intent and matching parents is required")
    };
    let expected = state
        .completed_destination_head
        .as_deref()
        .filter(|oid| git::full_oid(oid))
        .ok_or_else(invalid)?;
    if state.phase != MergePhase::Committed
        || !state.push
        || git::commit_parents(repo.as_ref(), expected)?
            != [
                state.destination_head.as_str(),
                state.merge_head.as_deref().unwrap_or(&state.source_head),
            ]
    {
        return Err(invalid());
    }
    let worktrees = git::list_worktrees_readonly(repo)?;
    let dest = state_worktree(&worktrees, &state.destination_path, &state.destination)
        .ok_or_else(|| AppError::conflict("destination registration changed"))?;
    validate_operation_worktree(repo, dest, "destination", &state.destination_identity)?;
    let local = git::head_commit(&dest.path)?;
    if git::operation_state(&dest.path)?.is_some() || !git::contains_commit(repo, expected, &local)
    {
        return Err(AppError::conflict(
            "cannot verify the recorded merge on the local destination",
        ));
    }
    let remote = git::remote_branch_head(repo, &state.destination)
        .ok()
        .flatten();
    if !remote.is_some_and(|tip| git::contains_commit(repo, expected, &tip)) {
        return Err(AppError::conflict("local destination contains the merge but origin containment is unverified. Check the push URL and fetch the destination history before retrying"));
    }
    validate_operation_worktree(repo, dest, "destination", &state.destination_identity)?;
    if git::head_commit(&dest.path)? != local || git::operation_state(&dest.path)?.is_some() {
        return Err(AppError::conflict(
            "destination changed during publication check",
        ));
    }
    Ok(())
}

pub fn finish_published_merge(repo: &RepoRoot, key: &str) -> Result<MergeOperationReport> {
    let _lock = acquire_merge_lifecycle_lock(repo)?;
    let (path, state) = load_valid_merge_state(repo)?;
    if finish_key(&state) != key {
        return Err(AppError::conflict(
            "journal changed. Run wt merge --status again",
        ));
    }
    verify_publication(repo, &state)?;
    verify_operation_generation(repo, &state)?;
    clear_operation_state(repo, &state)?;
    let mut report = operation_report_base(&state, path);
    report.state = "finished".to_string();
    report.push_done = true;
    Ok(report)
}

pub(super) fn publication_status(
    repo: &RepoRoot,
    state: &MergeOperationState,
    mut report: MergeOperationReport,
) -> MergeOperationReport {
    if state.phase != MergePhase::Committed || !state.push {
        return report;
    }
    match verify_publication(repo, state) {
        Ok(()) => {
            report.state = "published".to_string();
            report.push_done = true;
            report.pending_actions = vec!["finish".to_string()];
            let key = finish_key(state);
            report.recovery = Some(format!(
                "Local and origin destination tips contain the recorded merge. Run wt merge --finish {key} to retire only this journal and leave the source untouched"
            ));
            report.finish_key = Some(key);
        }
        Err(error) if report.state == "stale" || !report.push_done => {
            report.recovery = Some(format!("{}. Journal retained", error.message));
        }
        _ => {}
    }
    report
}
