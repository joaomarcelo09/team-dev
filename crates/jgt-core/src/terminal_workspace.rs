use std::path::{Path, PathBuf};

use crate::{api::HealthResponse, config::{Config, TeamType}, launch::LaunchPlan, model::{Harness, Session, COORDINATOR}, HubClient};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalWorkspace {
    project: PathBuf,
    team_type: TeamType,
    data_dir: PathBuf,
    allow_unsandboxed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, sync::{Arc, Barrier}, time::{SystemTime, UNIX_EPOCH}};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("jgt-terminal-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
    }

    #[test]
    fn resolves_team_paths_and_preserves_default_opt_in() {
        let temp = TempDir::new();
        let root = temp.0.join("project");
        let data = temp.0.join("data");
        let nested = root.join("src/nested");
        let worktree = root.join(".team/worktrees/jgt-1/src");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        let alias = temp.0.join("alias");
        symlink(&root, &alias).unwrap();
        for path in [&root, &nested, &worktree, &alias] {
            assert!(TerminalWorkspace::resolve(&data, path, false).unwrap_err().contains("--allow-unsandboxed"));
            let workspace = TerminalWorkspace::resolve(&data, path, true).unwrap();
            assert_eq!(workspace.project(), root.canonicalize().unwrap());
            assert_eq!(workspace.team_type(), TeamType::Default);
        }
        assert!(TerminalWorkspace::resolve(&data, &root, false).is_err());
    }

    #[test]
    fn concurrent_standalone_initialization_converges() {
        let temp = TempDir::new();
        let root = temp.0.join("standalone");
        let data = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8).map(|_| {
            let root = root.clone();
            let data = data.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                TerminalWorkspace::resolve(&data, &root, false).unwrap()
            })
        }).collect();
        for thread in threads {
            let workspace = thread.join().unwrap();
            assert_eq!(workspace.project(), root.canonicalize().unwrap());
            assert_eq!(workspace.team_type(), TeamType::Independent);
        }
        let contents = fs::read_to_string(crate::registry::file(&data)).unwrap();
        let registry: toml::Value = toml::from_str(&contents).unwrap();
        assert_eq!(registry["teams"].as_table().unwrap().len(), 1);
    }

    #[test]
    fn rejects_invalid_paths_and_changed_modes() {
        let temp = TempDir::new();
        let root = temp.0.join("project");
        let data = temp.0.join("data");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("file");
        fs::write(&file, "").unwrap();
        assert!(TerminalWorkspace::resolve(&data, &file, false).unwrap_err().contains("not a folder"));
        assert!(TerminalWorkspace::resolve(&data, &root.join("missing"), false).unwrap_err().contains("cannot resolve"));
        let workspace = TerminalWorkspace::resolve(&data, &root, false).unwrap();
        crate::registry::set_team_type(&data, &root, TeamType::Default).unwrap();
        assert!(workspace.check_policy().unwrap_err().contains("changed"));
    }

    #[test]
    fn authorizes_default_coordinator_by_workspace_owner() {
        let temp = TempDir::new();
        let root = temp.0.join("project");
        let nested = root.join("src/nested");
        let worktree = root.join(".team/worktrees/jgt-1/src");
        let other = temp.0.join("other");
        let data = temp.0.join("data");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&other).unwrap();
        let alias = temp.0.join("alias");
        symlink(&nested, &alias).unwrap();
        let workspace = TerminalWorkspace::resolve(&data, &root, true).unwrap();
        let mut session: Session = serde_json::from_value(serde_json::json!({
            "id": "1", "harness": "claude-code", "external_id": "ext1",
            "status": "disconnected", "role": COORDINATOR,
            "listen": false, "mirror": false, "archived": false, "awaiting_reply": false,
            "created_at": 0, "updated_at": 0, "last_seen_at": 0
        })).unwrap();
        for path in [&root, &nested, &worktree, &alias] {
            session.cwd = Some(path.to_string_lossy().into_owned());
            assert!(workspace.authorize_session(&session).is_ok());
        }
        for path in [&other, &root.join("missing")] {
            session.cwd = Some(path.to_string_lossy().into_owned());
            assert!(workspace.authorize_session(&session).is_err());
        }
        session.cwd = None;
        assert!(workspace.authorize_session(&session).is_err());
        session.cwd = Some(nested.to_string_lossy().into_owned());
        crate::registry::set_team_type(&data, &nested, TeamType::Default).unwrap();
        assert!(workspace.authorize_session(&session).is_err());
        session.sandbox_project = Some(root.to_string_lossy().into_owned());
        assert!(workspace.authorize_session(&session).is_ok());
        session.sandbox_project = Some(other.to_string_lossy().into_owned());
        assert!(workspace.authorize_session(&session).is_err());
    }

    #[test]
    fn independent_coordinator_requires_sandbox_origin() {
        let temp = TempDir::new();
        let root = temp.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let workspace = TerminalWorkspace::resolve(&temp.0.join("data"), &root, false).unwrap();
        let mut session: Session = serde_json::from_value(serde_json::json!({
            "id": "1", "harness": "claude-code", "external_id": "ext1",
            "status": "disconnected", "role": COORDINATOR, "cwd": root,
            "listen": false, "mirror": false, "archived": false, "awaiting_reply": false,
            "created_at": 0, "updated_at": 0, "last_seen_at": 0
        })).unwrap();
        assert!(workspace.authorize_session(&session).is_err());
        session.sandbox_project = Some(root.canonicalize().unwrap().to_string_lossy().into_owned());
        assert!(workspace.authorize_session(&session).is_ok());
    }

    #[tokio::test]
    async fn preflight_reports_a_missing_hub() {
        let temp = TempDir::new();
        let root = temp.0.join("project");
        fs::create_dir_all(&root).unwrap();
        let workspace = TerminalWorkspace::resolve(&temp.0.join("data"), &root, false).unwrap();
        let client = HubClient::new(temp.0.join("missing.sock"));
        assert!(workspace.preflight(&client, &Config::default()).await.unwrap_err().contains("hub must be running"));
    }
}

impl TerminalWorkspace {
    pub fn resolve(data_dir: &Path, folder: &Path, allow_unsandboxed: bool) -> Result<Self, String> {
        let (project, team_type) = crate::registry::register_terminal_workspace(data_dir, folder)
            .map_err(|error| format!("resolving terminal workspace: {error}"))?;
        if team_type == TeamType::Default && !allow_unsandboxed {
            return Err(format!("{} is a Default team without a sandbox; pass --allow-unsandboxed to attach for this invocation", project.display()));
        }
        Ok(Self { project, team_type, data_dir: data_dir.to_path_buf(), allow_unsandboxed })
    }

    pub fn project(&self) -> &Path { &self.project }

    pub fn team_type(&self) -> TeamType { self.team_type }

    fn check_policy(&self) -> Result<(), String> {
        let (project, team_type) = crate::registry::register_terminal_workspace(&self.data_dir, &self.project)
            .map_err(|error| format!("resolving terminal workspace: {error}"))?;
        if project != self.project || team_type != self.team_type {
            return Err("workspace ownership or mode changed; resolve the terminal workspace again".into());
        }
        if team_type == TeamType::Default && !self.allow_unsandboxed {
            return Err("pass --allow-unsandboxed to attach to a Default team for this invocation".into());
        }
        Ok(())
    }

    pub fn authorize_session(&self, session: &Session) -> Result<(), String> {
        self.check_policy()?;
        if !session.is_coordinator() {
            return Err("the selected session is not a Coordinator".into());
        }
        if let Some(project) = &session.sandbox_project {
            if Path::new(project) != self.project {
                return Err("the Coordinator belongs to another sandbox workspace".into());
            }
        } else if self.team_type == TeamType::Independent {
            return Err("the Coordinator has no authorized sandbox origin; restart it in the Independent workspace".into());
        } else {
            let project = session.cwd.as_deref()
                .and_then(|cwd| Path::new(cwd).canonicalize().ok())
                .and_then(|cwd| crate::registry::project_root(&self.data_dir, &cwd).ok());
            if project.as_deref() != Some(self.project.as_path()) {
                return Err("the Coordinator belongs to another workspace".into());
            }
        }
        Ok(())
    }

    pub async fn attach(&self, client: &HubClient, session: &Session) -> Result<crate::api::Conversation, String> {
        self.authorize_session(session)?;
        client.post(
            &format!("/v1/sessions/{}/terminal-attach", session.id),
            &crate::api::OpenConversationRequest {
                workspace: self.project.to_string_lossy().into_owned(),
                kind: "terminal".into(),
                allow_unsandboxed: self.allow_unsandboxed,
            },
        ).await.map_err(|error| error.to_string())
    }

    pub fn spawn(&self, plan: &LaunchPlan, config: &Config) -> Result<String, String> {
        self.check_policy()?;
        if plan.cwd.as_deref() != Some(self.project.as_path()) {
            return Err("the Coordinator launch must use the canonical workspace".into());
        }
        if self.team_type == TeamType::Independent {
            let exe = crate::launch::cli_exe()?;
            crate::launch::spawn_in_team_tagged_from(plan, config, &self.project, &self.data_dir, &exe)
        } else {
            crate::launch::spawn_in_team_in(plan, config, &self.project, &self.data_dir)
        }
    }

    pub async fn preflight(&self, client: &HubClient, config: &Config) -> Result<(), String> {
        self.check_policy()?;
        let health: HealthResponse = client.get("/v1/health").await
            .map_err(|error| format!("the hub must be running: {error}; run systemctl --user enable --now jg-team-dev-hub"))?;
        if !health.ok {
            return Err("the jg-team-dev hub is not healthy; check the hub service".into());
        }
        if self.team_type == TeamType::Independent {
            crate::sandbox::validate_project(&self.project, &crate::paths::home_dir())?;
            crate::sandbox::check()?;
        }
        let settings = config.team.for_skill(COORDINATOR, &self.project);
        match settings.harness {
            Harness::Codex => { crate::launch::find_program("codex", config.commands.codex.as_deref())?; }
            _ => { crate::launch::find_program("claude", config.commands.claude.as_deref())?; }
        }
        Ok(())
    }
}
