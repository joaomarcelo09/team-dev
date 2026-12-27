//! A multi-card implementation has a final integration card. Only that card
//! goes through publication, pipeline checks, merge verification and cleanup.
use super::{HubError, HubResult};
use crate::db::{Board, NewTask};
use jgt_core::{
    Task, TaskStatus,
    groups::{Implementation, Membership},
};
use rusqlite::params;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn activate(
    board: &Board,
    workspace: &str,
    groups: &[Implementation],
    ids: &mut BTreeSet<String>,
    registered: bool,
) -> HubResult<()> {
    let mut owners = BTreeMap::<String, String>::new();
    let mut remaining = ids.clone();
    for group in groups {
        let spec = serde_json::to_string(group).map_err(|e| HubError::BadRequest(e.to_string()))?;
        let mut cards = vec![];
        for member in &group.tasks {
            let number =
                jgt_core::parse_task_key(&member.key).ok_or(HubError::NotFound("member"))?;
            let card = board
                .task_by_key(workspace, number)?
                .ok_or(HubError::NotFound("member"))?;
            if !remaining.remove(&card.id) {
                return Err(HubError::BadRequest(format!(
                    "{} is outside the declared card list",
                    member.key
                )));
            }
            cards.push(card);
        }
        if registered {
            let owner = cards[0]
                .group
                .as_ref()
                .ok_or_else(|| HubError::Conflict("plan has no group mapping".into()))?;
            let stored: String = board.c.query_row(
                "SELECT spec FROM implementation_groups WHERE delivery_id=?1",
                [&owner.delivery_id],
                |r| r.get(0),
            )?;
            if spec != stored {
                return Err(HubError::Conflict("group mapping is immutable".into()));
            }
            ids.insert(owner.delivery_id.clone());
            continue;
        }
        for card in &cards {
            if card.status != TaskStatus::Backlog
                || card.group.is_some()
                || card.run_id.is_some()
                || card.worktree.is_some()
                || card.pr_url.is_some()
                || !card.repository_prs.is_empty()
                || !card.depends_on.is_empty()
                || card.review_result.is_some()
                || card.dependency_paused
            {
                return Err(HubError::Conflict(format!(
                    "{} needs a fresh Backlog card without prior bindings or prerequisites",
                    card.key
                )));
            }
        }
        let size = cards.len();
        if size > 1 {
            if !std::path::Path::new(workspace).join(".git").exists() {
                return Err(HubError::Conflict(
                    "a shared implementation needs a single Git repository root".into(),
                ));
            }
            let description = format!(
                "Integration review for {}. Review the complete diff from the first card's base through the last approved commit.\nMembers: {}\nAcceptance:\n- {}\nValidation:\n- {}",
                group.id,
                group
                    .tasks
                    .iter()
                    .map(|m| m.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                group.acceptance.join("\n- "),
                group.validation.join("\n- ")
            );
            let owner = board.insert_task(&NewTask {
                workspace,
                title: &group.outcome,
                description: &description,
                priority: cards[0].priority,
                status: TaskStatus::Backlog,
                parent_id: None,
            })?;
            ids.insert(owner.id.clone());
            cards.push(owner);
        }
        let owner = cards.last().unwrap();
        owners.insert(group.id.clone(), owner.id.clone());
        board.c.execute(
            "INSERT INTO implementation_groups(delivery_id,spec) VALUES(?1,?2)",
            params![owner.id, spec],
        )?;
        for (i, card) in cards.iter().enumerate() {
            let membership = Membership {
                implementation: group.id.clone(),
                stage: group.stage.clone(),
                outcome: group.outcome.clone(),
                delivery_id: owner.id.clone(),
                delivery_key: owner.key.clone(),
                first_key: cards[0].key.clone(),
                ordinal: i + 1,
                size,
            };
            board.c.execute("INSERT INTO implementation_members(task_id,delivery_id,ordinal,info) VALUES(?1,?2,?3,?4)",
                params![card.id,owner.id,i as i64+1,serde_json::to_string(&membership).unwrap()])?;
            if size > 1 {
                board.set_columns(&card.id, &[("worktree", &owner.key.to_lowercase())])?;
            }
            // Serialize edits in one worktree, even if the workspace WIP limit is higher.
            let mut prereqs: BTreeSet<&str> = group
                .depends_on
                .iter()
                .map(|id| owners[id].as_str())
                .collect();
            if i > 0 {
                prereqs.insert(&cards[i - 1].id);
            }
            if i == size {
                prereqs.extend(cards[..size].iter().map(|t| t.id.as_str()));
            } else {
                for key in &group.tasks[i].requires {
                    prereqs.insert(&cards.iter().find(|t| &t.key == key).unwrap().id);
                }
            }
            for prerequisite in prereqs {
                board.c.execute(
                    "INSERT INTO task_dependencies(task_id, prerequisite_id) VALUES(?1,?2)",
                    params![card.id, prerequisite],
                )?;
            }
        }
    }
    if !remaining.is_empty() {
        return Err(HubError::BadRequest(
            "every listed card needs one implementation".into(),
        ));
    }
    Ok(())
}

pub(super) fn members(b: &Board, owner: &Task) -> HubResult<Vec<Task>> {
    let mut stmt = b.c.prepare("SELECT task_id FROM implementation_members WHERE delivery_id=?1 AND task_id!=delivery_id ORDER BY ordinal")?;
    let ids = stmt
        .query_map([&owner.id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let tasks = ids
        .iter()
        .map(|id| b.task(id)?.ok_or(HubError::NotFound("group member")))
        .collect::<HubResult<Vec<_>>>()?;
    if owner.group.as_ref().is_none_or(|g| tasks.len() != g.size)
        || tasks
            .iter()
            .any(|t| t.status != TaskStatus::Approved || t.current_worker.is_some())
    {
        return Err(HubError::Conflict(
            "all members must be approved and idle".into(),
        ));
    }
    Ok(tasks)
}
