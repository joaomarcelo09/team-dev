use super::{Hub, HubError, HubResult, board::ensure_task_can_run, plans::link_task_run};
use crate::db::Board;
use jgt_core::{
    Actor, ReviewDecision, ReviewScopeKind, Task, TaskStatus,
    api::{ActorRequest, ExistingHeadEvidence, ExistingHeadResponse, IntegrationPlan, PriorIntegrationReview},
    commit_plan::{verify_observed_integration, verify_observed_plan},
    config::{Git, TeamType},
    repository_identity::{RepositoryIdentityStore, RepositoryProvider},
};
use rusqlite::params;
use serde_json::{Value, json};
use std::{io::{Read, Write}, os::unix::process::CommandExt, path::Path, process::{Command, Stdio}, time::{Duration, Instant}};

fn refused() -> HubError {
    HubError::Conflict("missing or stale integration evidence".into())
}

fn active_plan(board: &Board, workspace: &str, task: &str) -> HubResult<String> {
    Ok(board.c.query_row(
        "SELECT p.run FROM execution_plans p JOIN execution_plan_tasks t USING(workspace,run)
         WHERE p.workspace=?1 AND t.task_id=?2 AND p.summary IS NULL",
        params![workspace, task], |row| row.get(0),
    )?)
}

fn prior_review(board: &Board, task: &Task, policy: &Git) -> HubResult<PriorIntegrationReview> {
    ensure_task_can_run(task)?;
    let binding = board.task_merge_binding(&task.id)?.ok_or_else(refused)?;
    let latest = task.review_result.as_ref().ok_or_else(refused)?;
    let cycle = board.review_cycle(&task.id)?;
    let run = task.run_id.as_deref().ok_or_else(refused)?;
    let idle = task.status == TaskStatus::ToMerge && !task.archived && task.waiting.is_none()
        && task.current_worker.is_none() && !task.pipeline_fix_active && task.pipeline_fix_rounds == 0;
    if !idle || !task.repository_prs.is_empty() || cycle < 1 || run.is_empty() {
        return Err(refused());
    }
    if binding.workspace != task.workspace
        || binding.task_id != task.id || binding.task_key != task.key || binding.task_title != task.title
        || binding.policy != *policy || binding.branch != policy.branch_name(&task.key, &task.title)
        || binding.binding_id.is_empty()
    {
        return Err(refused());
    }
    if latest.decision != ReviewDecision::Approved || latest.has_critical()
        || task.review_history.last() != Some(latest) || latest.round != task.snapshot_round()
        || latest.round != task.completed_review_rounds || !(1..=3).contains(&latest.round)
        || task.review_history.len() != latest.round as usize
    {
        return Err(refused());
    }
    link_task_run(board, task, run)?;
    let busy: bool = board.c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sandbox_launches WHERE task_id=?1 AND retired=0 AND reported=0)
         OR EXISTS(SELECT 1 FROM task_pipeline_rounds WHERE task_id=?1 AND active=1)
         OR EXISTS(SELECT 1 FROM task_events e JOIN sessions s ON s.external_id=json_extract(e.meta,'$.worker')
            WHERE e.task_id=?1 AND e.kind='worker_started' AND s.status IN ('active','listening','idle'))",
        [&task.id], |row| row.get(0),
    )?;
    if busy {
        return Err(refused());
    }
    let mut boundaries = Vec::new();
    for (index, review) in task.review_history.iter().enumerate() {
        let boundary = board.review_boundary(&task.id, cycle, review.round)?.ok_or_else(refused)?;
        let launches: i64 = board.c.query_row(
            "SELECT count(*) FROM sandbox_launches WHERE task_id=?1 AND session_id=?2 AND review_round=?3 AND reported=1",
            params![task.id, review.worker, review.round], |row| row.get(0),
        )?;
        let scope = review.scope.as_ref().ok_or_else(refused)?;
        if launches != 1 || review.worker.is_empty() || review.round != index as i64 + 1
            || scope.reviewed.trim().is_empty() || scope.kind == ReviewScopeKind::Limited
            || (index == 0 && scope.kind != ReviewScopeKind::Full)
            || boundary.task_id != task.id || boundary.branch != binding.branch
            || boundary.cycle != cycle || boundary.round != review.round || !boundary.repositories.is_empty()
            || task.review_history[..index].iter().any(|old| old.worker == review.worker)
        {
            return Err(refused());
        }
        boundaries.push(boundary);
    }
    let event_id = board.c.query_row("SELECT max(id) FROM task_events WHERE task_id=?1",
        [&task.id], |row| row.get(0))?;
    Ok(PriorIntegrationReview {
        event_id,
        key: task.key.clone(),
        worktree: task.worktree.clone().unwrap_or_else(|| task.key.to_lowercase()),
        run: run.into(),
        binding: binding.binding_id,
        tree: binding.reviewed_tree.ok_or_else(refused)?,
        boundaries,
        reviews: task.review_history.clone(),
        updated_at: task.updated_at,
    })
}

impl Hub {
    fn inspection_input(&self, id: &str, workspace: &str, session: &str, sibling: Option<&str>, pr: Option<u64>) -> HubResult<Value> {
        let actor = ActorRequest::Session { session: session.into() };
        let project = Path::new(workspace);
        if !matches!(self.actor(&actor, workspace)?, Actor::Coordinator { .. })
            || !self.session(session)?.status.is_connected()
        {
            return Err(refused());
        }
        let policy = self.git_policy_if_registered(project)?.ok_or_else(refused)?;
        let repository = RepositoryIdentityStore::new(self.data_dir()).lookup(project)
            .map_err(|_| refused())?.ok_or_else(refused)?;
        if policy.team_type != TeamType::Independent || repository.workspace() != project
            || repository.provider() != RepositoryProvider::GitHub || repository.hostname() != "github.com"
            || sibling.is_some() != pr.is_some() || pr == Some(0)
        {
            return Err(refused());
        }
        let limit = self.config().team.confined_wip_limit(project).map_err(|_| refused())?;
        let task = self.task(id, Some(workspace))?;
        self.db.board(|board| {
            let current = board.task(&task.id)?.ok_or_else(refused)?;
            if current != task || current.workspace != workspace
                || !board.current_parent(Some(session), Some(workspace))?
                || board.count_in_progress(workspace, &current.id)? >= i64::from(limit)
            {
                return Err(refused());
            }
            let plan = active_plan(board, workspace, &current.id)?;
            let target = prior_review(board, &current, &policy.git)?;
            let other = if let Some(key) = sibling {
                let number = jgt_core::parse_task_key(key).ok_or_else(refused)?;
                let task = board.task_by_key(workspace, number)?.ok_or_else(refused)?;
                if active_plan(board, workspace, &task.id)? != plan {
                    return Err(refused());
                }
                let other = prior_review(board, &task, &policy.git)?;
                if task.id == current.id || other.worktree == target.worktree
                    || other.boundaries[0].branch == target.boundaries[0].branch
                    || other.reviews.iter().any(|review| target.reviews.iter().any(|r| r.worker == review.worker))
                {
                    return Err(refused());
                }
                Some(other)
            } else {
                None
            };
            Ok(json!({
                "workspace": workspace, "coordinator": session, "execution_plan": plan,
                "provider": "github.com", "repository": repository.repository(), "target": target, "sibling": other,
                "merged_sibling_pr": pr,
            }))
        })
    }

    pub(crate) fn inspect_existing_head(&self, id: &str, workspace: &str, session: &str, sibling: Option<&str>, pr: Option<u64>) -> ExistingHeadResponse {
        let read = || self.inspection_input(id, workspace, session, sibling, pr);
        let deny = |reason: &str| ExistingHeadResponse::Refused { reason: reason.into() };
        let Ok(input) = read() else {
            return deny("task, run, Coordinator, policy or prior reviews are ineligible");
        };
        let evidence = match inspect(&input) {
            Ok(Some(evidence)) => evidence,
            Ok(None) => return deny("binary, unsupported, empty or incomplete comparison material"),
            Err(_) => return deny("cannot establish isolated checkout, GitHub provenance or exact history"),
        };
        if read().ok().as_ref() != Some(&input) {
            return deny("inspection inputs changed");
        }
        let Ok(generation) = evidence.generation() else {
            return deny("incomplete evidence");
        };
        ExistingHeadResponse::Eligible { generation, evidence: Box::new(evidence) }
    }
}

fn verify_history(review: &PriorIntegrationReview, history: &[IntegrationPlan]) -> anyhow::Result<()> {
    let mut boundaries = review.boundaries.iter();
    let mut previous_epoch: Option<i64> = None;
    let mut previous_commit = None;
    let mut final_tree = None;
    for item in history {
        if let Some(epoch) = previous_epoch {
            anyhow::ensure!(epoch.checked_add(1) == Some(item.plan.epoch));
            anyhow::ensure!(previous_commit == Some(&item.plan.base_commit));
        }
        for (round, observed) in item.plan.rounds.iter().zip(&item.commits) {
            let boundary = boundaries.next().ok_or_else(|| anyhow::anyhow!("missing boundary"))?;
            anyhow::ensure!(round.source_round == boundary.round && round.number == boundary.round);
            anyhow::ensure!(round.merge_parent.is_none() && observed.commit == boundary.commit_id);
        }
        let last = item.commits.last().ok_or_else(|| anyhow::anyhow!("missing commit"))?;
        verify_observed_plan(&item.plan, &item.base_tree, &item.commits, &last.commit, &last.tree)?;
        previous_epoch = Some(item.plan.epoch);
        previous_commit = Some(&last.commit);
        final_tree = Some(&last.tree);
    }
    anyhow::ensure!(boundaries.next().is_none() && final_tree == Some(&review.tree));
    Ok(())
}

fn inspect(input: &Value) -> anyhow::Result<Option<ExistingHeadEvidence>> {
    let output = isolated(include_str!("existing_head.py"), &serde_json::to_vec(input)?)?;
    let Some(evidence) = serde_json::from_slice::<Option<ExistingHeadEvidence>>(&output)? else {
        return Ok(None);
    };
    let observed = serde_json::to_value(&evidence)?;
    for (key, expected) in input.as_object().ok_or_else(|| anyhow::anyhow!("missing input"))? {
        anyhow::ensure!(observed.get(key) == Some(expected));
    }
    verify_observed_integration(&evidence.integration)?;
    verify_history(&evidence.target, &evidence.history)?;
    if let Some(other) = &evidence.sibling {
        verify_history(other, &evidence.sibling_history)?;
    }
    anyhow::ensure!(!evidence.changes.is_empty());
    Ok(Some(evidence))
}

fn isolated(script: &str, input: &[u8]) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(cfg!(target_os = "linux") && input.len() <= 256 * 1024);
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "-S", "-B", "-c", script])
        .current_dir("/").env_clear().env("PATH", "/usr/bin:/bin")
        .process_group(0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let bytes = input.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(&bytes));
    let reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        stdout.take(8_388_609).read_to_end(&mut data).map(|_| data)
    });
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            anyhow::ensure!(status.success());
            break;
        }
        if start.elapsed() > Duration::from_secs(55) {
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL); }
            child.wait()?;
            anyhow::bail!("inspection timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    writer.join().map_err(|_| anyhow::anyhow!("input unavailable"))??;
    let data = reader.join().map_err(|_| anyhow::anyhow!("output unavailable"))??;
    anyhow::ensure!(data.len() <= 8_388_608);
    Ok(data)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn sibling_must_remain_in_the_active_plan() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        let board = Board { c: &c };
        c.execute_batch(
            "CREATE TABLE execution_plans(workspace, run, summary);
             CREATE TABLE execution_plan_tasks(workspace, run, task_id);
             INSERT INTO execution_plans VALUES ('ws','current',NULL), ('ws','prior','done');
             INSERT INTO execution_plan_tasks VALUES ('ws','current','target'), ('ws','prior','other');"
        ).unwrap();
        let plan = active_plan(&board, "ws", "target").unwrap();
        assert!(active_plan(&board, "ws", "other").is_err());
        c.execute("INSERT INTO execution_plan_tasks VALUES ('ws','current','other')", []).unwrap();
        assert_eq!(active_plan(&board, "ws", "other").unwrap(), plan);
        c.execute("DELETE FROM execution_plan_tasks WHERE run='current' AND task_id='other'", []).unwrap();
        assert!(active_plan(&board, "ws", "other").is_err());
    }

    fn synthetic(sibling: bool) {
        #[derive(Debug, serde::Deserialize)]
        enum Stage {
            Regression,
            ReceiptRead,
            ReceiptMissing,
            ReceiptLost,
            ReceiptPacked,
            ReceiptPermission,
        }

        let script = include_str!("existing_head.py").split_once("if __name__").unwrap().0;
        let tests = include_str!("existing_head_tests.py");
        let output = isolated(&format!("{script}\n{tests}"), &serde_json::to_vec(&sibling).unwrap()).unwrap();
        if let Ok((stage, lines)) = serde_json::from_slice::<(Stage, Vec<u32>)>(&output) {
            panic!("synthetic inspection failed at {stage:?} combined script lines {lines:?}");
        }
        let evidence: ExistingHeadEvidence = serde_json::from_slice(&output).unwrap();
        verify_observed_integration(&evidence.integration).unwrap();
        verify_history(&evidence.target, &evidence.history).unwrap();
        assert_eq!(evidence.sibling.is_some(), sibling);
        if let Some(other) = &evidence.sibling {
            verify_history(other, &evidence.sibling_history).unwrap();
            assert_eq!(evidence.merged_sibling_pr, Some(1));
        }
        let mut changed = evidence.clone();
        changed.target.reviews[0].worker = "different".into();
        assert_ne!(evidence.generation().unwrap(), changed.generation().unwrap());
        changed.history[0].commits[0].commit = "a".repeat(40);
        assert!(verify_history(&changed.target, &changed.history).is_err());
    }

    #[test]
    fn existing_default_merge_is_read_only() {
        synthetic(false);
    }

    #[test]
    fn existing_sibling_merge_requires_the_bound_pr() {
        synthetic(true);
    }
}
