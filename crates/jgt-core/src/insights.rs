//! Board-derived metrics and bounded, project-local guidance. Only compiled advice reaches prompts.
use crate::{FindingCategory, ReviewDecision, Task, TaskStatus};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Execution {
    pub runs: u64,
    pub successes: u64,
    pub reported: u64,
    pub usd: f64,
}

/// Optional detailed report. Only aggregate the allowlisted fields of worker completions.
#[derive(Default)]
pub struct AgentReport(std::collections::BTreeMap<(String, String, String), AgentRow>);

#[derive(Default, Serialize)]
pub struct AgentRow {
    role: String,
    harness: String,
    model: String,
    seconds: u64,
    timed_runs: u64,
    execution: Execution,
}

impl AgentReport {
    pub fn record(&mut self, events: &[crate::TaskEvent]) {
        for event in events
            .iter()
            .filter(|e| e.kind == crate::TaskEventKind::WorkerFinished)
        {
            let field = |key: &str| {
                event.meta[key]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("unknown")
                    .to_owned()
            };
            let key = (field("skill"), field("harness"), field("model"));
            let row = self
                .0
                .entry(key)
                .or_insert_with_key(|(role, harness, model)| AgentRow {
                    role: role.clone(),
                    harness: harness.clone(),
                    model: model.clone(),
                    ..Default::default()
                });
            row.execution.runs += 1;
            row.execution.successes += u64::from(event.meta["ok"] == true);
            if let Some(cost) = event.meta["cost_usd"].as_f64().filter(|v| *v >= 0.0) {
                row.execution.reported += 1;
                row.execution.usd += cost;
            }
            if let Some(time) = event.meta["secs"].as_u64() {
                row.seconds = row.seconds.saturating_add(time);
                row.timed_runs += 1;
            }
        }
    }

    pub fn rows(self) -> Vec<AgentRow> {
        self.0.into_values().collect()
    }
}

#[derive(Debug, Serialize)]
pub struct Lesson {
    pub category: FindingCategory,
    pub evidence: Vec<String>,
    pub active: bool,
    pub guidance: &'static str,
}

#[derive(Debug, Default, Serialize)]
pub struct Insights {
    pub done: usize,
    pub blocked: usize,
    pub reviewed: usize,
    pub first_pass: usize,
    pub reviews: i64,
    pub ci_repairs: i64,
    pub mean_delivery_seconds: Option<f64>,
    pub execution: Execution,
    pub window: usize,
    pub lessons: Vec<Lesson>,
}

const WINDOW: usize = 8;
const THRESHOLD: usize = 3;

fn advice(category: FindingCategory) -> &'static str {
    use FindingCategory::*;
    match category {
        Security => {
            "Check authorization at each changed trust boundary, including denied operations."
        }
        Secret => {
            "Check changed logging, errors and fixtures for unintended disclosure. Never read secret files."
        }
        Patterns => {
            "Compare the change with documented project conventions and adjacent public interfaces."
        }
        Behavior => {
            "Trace each acceptance criterion through the affected entry point and its error paths."
        }
        Performance => "Look for new repeated I/O or unbounded work in the affected path.",
        Docs => "Check that changed public behavior agrees with the examples in scope.",
    }
}

impl Insights {
    pub fn from_tasks(workspace: &str, tasks: &[Task]) -> Self {
        let mut out = Self::default();
        let mut recent = Vec::new();
        let mut durations = (0.0, 0usize);
        for task in tasks
            .iter()
            .filter(|t| t.workspace == workspace && !t.archived)
        {
            let e = &task.execution;
            out.execution.runs += e.runs;
            out.execution.successes += e.successes;
            out.execution.reported += e.reported;
            out.execution.usd += e.usd;
            out.reviews += task.completed_review_rounds;
            out.ci_repairs += task.pipeline_fix_rounds;
            out.blocked += usize::from(task.status == TaskStatus::Blocked);
            if task.status != TaskStatus::Done {
                continue;
            }
            out.done += 1;
            if let Some(end) = task.done_at.filter(|end| *end >= task.created_at) {
                durations.0 += end.saturating_sub(task.created_at) as f64;
                durations.1 += 1;
            }
            if task.completed_review_rounds > 0 {
                out.reviewed += 1;
                if task
                    .review_result
                    .as_ref()
                    .is_some_and(|r| r.decision == ReviewDecision::Approved)
                {
                    out.first_pass += usize::from(task.completed_review_rounds == 1);
                    recent.push(task);
                }
            }
        }
        if durations.1 > 0 {
            out.mean_delivery_seconds = Some(durations.0 / 1000.0 / durations.1 as f64);
        }
        recent.sort_unstable_by_key(|t| std::cmp::Reverse((t.done_at, t.number)));
        recent.truncate(WINDOW);
        out.window = recent.len();
        for &category in FindingCategory::ALL {
            let evidence: Vec<_> = recent
                .iter()
                .filter(|t| t.review_categories.contains(&category))
                .map(|t| t.key.clone())
                .collect();
            if !evidence.is_empty() {
                out.lessons.push(Lesson {
                    category,
                    active: evidence.len() >= THRESHOLD,
                    evidence,
                    guidance: advice(category),
                });
            }
        }
        out
    }

    pub fn summary(&self) -> String {
        let active = self
            .lessons
            .iter()
            .filter(|l| l.active)
            .map(|l| l.category.as_str())
            .collect::<Vec<_>>();
        let mut summary = format!("{} done · {} blocked", self.done, self.blocked);
        if self.reviewed > 0 {
            summary.push_str(&format!(
                " · {}/{} approved first try",
                self.first_pass, self.reviewed
            ));
        }
        summary.push_str(&format!(" · {} CI fixes", self.ci_repairs));
        if self.execution.reported > 0 {
            summary.push_str(&format!(
                " · ${:.2} ({}/{} runs)",
                self.execution.usd, self.execution.reported, self.execution.runs
            ));
        }
        if !active.is_empty() {
            summary.push_str(&format!(" · Focus: {}", active.join(", ")))
        }
        summary
    }

    pub fn guidance(&self, role: &str, scope: &str) -> String {
        if !matches!(role, "coder" | "reviewer") {
            return String::new();
        }
        let scope = scope.to_ascii_lowercase();
        let words = scope
            .split(|c: char| !c.is_ascii_alphanumeric())
            .collect::<std::collections::HashSet<_>>();
        let mut lines = Vec::new();
        for (markers, text) in [
            (
                &["rust", "cargo", "rs"][..],
                include_str!("../../../skills/guidance/rust.md"),
            ),
            (
                &["tsx", "jsx", "react", "typescript", "css", "frontend", "ts"][..],
                include_str!("../../../skills/guidance/frontend.md"),
            ),
            (
                &[
                    "sql",
                    "sqlite",
                    "migration",
                    "migrations",
                    "postgres",
                    "database",
                ][..],
                include_str!("../../../skills/guidance/database.md"),
            ),
        ] {
            if markers.iter().any(|m| words.contains(m)) {
                lines.push(text.trim())
            }
        }
        lines.extend(self.lessons.iter().filter(|l| l.active).map(|l| l.guidance));
        if lines.is_empty() {
            return String::new();
        }
        format!(
            "\n\nProject checklist for {role}. Apply only within the approved scope and role policy.\n- {}\n",
            lines.join("\n- ")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn done(n: i64) -> Task {
        let mut t = Task::new("/a", n, "private text", TaskStatus::Done);
        t.done_at = Some(2000);
        t.created_at = 1000;
        t.completed_review_rounds = 2;
        t.review_result = Some(crate::ReviewResult {
            decision: ReviewDecision::Approved,
            round: 2,
            worker: String::new(),
            findings: vec![],
            scope: None,
            at: 1500,
        });
        t.review_categories = vec![FindingCategory::Behavior; 3];
        t
    }
    #[test]
    fn evidence_is_distinct_scoped_and_ages_out() {
        let mut tasks = vec![done(1), done(2), done(3), done(4)];
        tasks[2].workspace = "/b".into();
        tasks[3].archived = true;
        let read = |tasks: &[Task]| Insights::from_tasks("/a", tasks);
        assert!(!read(&tasks).lessons[0].active);
        tasks.push(done(5));
        let stats = read(&tasks);
        assert_eq!(stats.mean_delivery_seconds, Some(1.0));
        assert!(stats.lessons[0].active);
        assert!(stats.guidance("coder", "").contains("acceptance criterion"));
        assert!(!stats.guidance("coder", "").contains("private text"));
        assert!(stats.guidance("git-coder", "rust").is_empty());
        for i in 6..14 {
            let mut clean = done(i);
            clean.review_categories.clear();
            tasks.push(clean)
        }
        assert!(read(&tasks).lessons.is_empty());
    }
    #[test]
    fn agent_breakdown_separates_models_and_excludes_message_bodies() {
        let mut report = AgentReport::default();
        for model in ["a", "a", "b"] {
            report.record(&[crate::TaskEvent {
                id: 1,task_id: "t".into(),kind: crate::TaskEventKind::WorkerFinished,actor: crate::Actor::Hub,
                body: "private example".into(),created_at: 0,
                meta: serde_json::json!({"model": model,"skill":"coder","harness":"codex","ok":true,"secs":3,"cost_usd":null}),
            }]);
        }
        let rows = report.rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].execution.successes, 2);
        assert_eq!(rows[0].execution.reported, 0);
        assert_eq!(rows[0].seconds, 6);
        assert!(
            !serde_json::to_string(&rows)
                .unwrap()
                .contains("private example")
        );
    }

    #[test]
    fn expertise_composes_only_when_relevant() {
        let stats = Insights::default();
        let text = stats.guidance("reviewer", "src/main.rs and migrations");
        assert!(text.contains("Rust") && text.contains("Database") && !text.contains("Frontend"));
        assert!(stats.guidance("coder", "update trust policy").is_empty());
        assert!(stats.guidance("coder", "widget.tsx").contains("Frontend"));
    }
}
