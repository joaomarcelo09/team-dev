//! A planning manifest names outcomes. Delivery ownership is assigned by the hub.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub implementations: Vec<Implementation>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Implementation {
    pub id: String,
    #[serde(rename = "type")]
    pub category: Category,
    pub outcome: String,
    #[serde(default)]
    pub stage: String,
    pub acceptance: Vec<String>,
    pub validation: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub tasks: Vec<Member>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Feature,
    Fix,
    Refactor,
    Infrastructure,
    Migration,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Member {
    pub key: String,
    pub kind: Kind,
    #[serde(default)]
    pub requires: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Code,
    Database,
    Backend,
    Frontend,
    Infrastructure,
    Migration,
    Refactor,
    Tests,
    Documentation,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Membership {
    pub implementation: String,
    pub stage: String,
    pub outcome: String,
    pub delivery_id: String,
    pub delivery_key: String,
    pub first_key: String,
    pub ordinal: usize,
    pub size: usize,
}

impl Membership {
    pub fn integration(&self) -> bool {
        self.size > 1 && self.ordinal == self.size + 1
    }
    pub fn member(&self) -> bool {
        self.size > 1 && !self.integration()
    }
}

// Manifest order breaks ties between independent nodes. Never depend on hash iteration.
fn order(nodes: Vec<(&str, &[String])>) -> Result<Vec<usize>, String> {
    let mut remaining: BTreeMap<_, _> = nodes.into_iter().enumerate().collect();
    let mut seen = BTreeSet::new();
    let mut result = Vec::new();
    while !remaining.is_empty() {
        let Some((&i, &(key, _))) = remaining
            .iter()
            .find(|(_, (_, deps))| deps.iter().all(|d| seen.contains(d.as_str())))
        else {
            return Err(format!(
                "unknown or cyclic prerequisites for {}",
                remaining.values().next().unwrap().0
            ));
        };
        remaining.remove(&i);
        result.push(i);
        seen.insert(key);
    }
    Ok(result)
}

impl Manifest {
    pub fn ordered(&self) -> Result<Vec<Implementation>, String> {
        let mut ids = BTreeSet::new();
        let mut outcomes = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut groups = self.implementations.clone();
        if groups.is_empty() {
            return Err("empty implementation plan".into());
        }
        for g in &mut groups {
            let normalize = |s: &str| {
                s.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase()
            };
            if g.id.is_empty()
                || g.id.len() > 64
                || !g
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                || !ids.insert(g.id.to_lowercase())
                || g.outcome.trim().is_empty()
                || !outcomes.insert((normalize(&g.outcome), normalize(&g.stage)))
            {
                return Err(format!(
                    "invalid or duplicate implementation or outcome/stage: {}",
                    g.id
                ));
            }
            if [&g.acceptance, &g.validation]
                .iter()
                .any(|v| v.is_empty() || v.iter().any(|s| s.trim().is_empty()))
            {
                return Err(format!("{} needs acceptance criteria and validation", g.id));
            }
            if !g
                .tasks
                .iter()
                .any(|t| !matches!(t.kind, Kind::Tests | Kind::Documentation))
            {
                return Err(format!("{} needs implementation work", g.id));
            }
            for t in &g.tasks {
                if crate::parse_task_key(&t.key).map(crate::task_key).as_ref() != Some(&t.key)
                    || !keys.insert(t.key.clone())
                {
                    return Err(format!("invalid or duplicate card {}", t.key));
                }
            }
            let indices = order(
                g.tasks
                    .iter()
                    .map(|t| (t.key.as_str(), t.requires.as_slice()))
                    .collect(),
            )?;
            g.tasks = indices.into_iter().map(|i| g.tasks[i].clone()).collect();
        }
        let indices = order(
            groups
                .iter()
                .map(|g| (g.id.as_str(), g.depends_on.as_slice()))
                .collect(),
        )?;
        Ok(indices.into_iter().map(|i| groups[i].clone()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn plan() -> Manifest {
        serde_json::from_value(json!({"implementations":[
            {"id":"ui","type":"feature","outcome":"Screen","depends_on":["storage"],
             "acceptance":["works"],"validation":["test"],
             "tasks":[{"key":"JGT-3","kind":"tests","requires":["JGT-2"]},{"key":"JGT-2","kind":"frontend"}]},
            {"id":"storage","type":"infrastructure","outcome":"Storage",
             "acceptance":["works"],"validation":["test"],"tasks":[{"key":"JGT-1","kind":"database"}]}
        ]})).unwrap()
    }

    #[test]
    fn order_respects_both_graphs() {
        let ordered = plan().ordered().unwrap();
        assert_eq!(ordered[0].id, "storage");
        assert_eq!(ordered[1].tasks[0].key, "JGT-2");
        assert_eq!(ordered[1].tasks[1].key, "JGT-3");
    }

    #[test]
    fn rejects_invalid_membership_and_cycles() {
        let invalid: &[fn(&mut [Implementation])] = &[
            |g| g[0].tasks.clear(),
            |g| g[0].tasks[1].kind = Kind::Documentation,
            |g| g[0].tasks[1].key = "JGT-1".into(),
            |g| g[0].tasks[1].requires.push("JGT-3".into()),
            |g| g[0].tasks[1].requires.push("JGT-1".into()),
            |g| g[1].depends_on.push("ui".into()),
            |g| g[1].depends_on.push("missing".into()),
            |g| g[1].id = "UI".into(),
            |g| g[1].outcome = " SCREEN  ".into(),
            |g| g[1].validation.clear(),
        ];
        for change in invalid {
            let mut manifest = plan();
            change(&mut manifest.implementations);
            assert!(manifest.ordered().is_err(), "{manifest:?}");
        }
    }
}
