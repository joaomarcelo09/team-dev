//! Interactive host client for the existing workspace conversation and Board.
mod data;
mod markdown;
mod view;

use crate::terminal_chat::{ChatActivity, UiCommand, UiEvent, clean};
use anyhow::{Context, Result, ensure};
use crossterm::{
    clipboard::CopyToClipboard,
    event::{self, Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
};
use futures::StreamExt;
use jgt_core::{
    AgentSetting, Direction, HubClient, Message, Session, Task, TaskStatus, TeamAgents,
    config::{self, Config, TeamType},
};
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::sync::mpsc;

pub use view::ThemeName;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Coordinator,
    Workers,
    Board,
    Ide,
    Settings,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Board,
        Self::Ide,
        Self::Coordinator,
        Self::Workers,
        Self::Settings,
    ];
    fn label(self) -> &'static str {
        match self {
            Self::Coordinator => "Coordinator",
            Self::Workers => "Workers",
            Self::Board => "Board",
            Self::Ide => "IDE",
            Self::Settings => "Settings",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerTab {
    Overview,
    Logs,
    Files,
    Result,
}

impl WorkerTab {
    const ALL: [Self; 4] = [Self::Overview, Self::Logs, Self::Files, Self::Result];
    fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Logs => "Logs",
            Self::Files => "Files",
            Self::Result => "Result",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    User,
    Coordinator,
    Worker,
    Reviewer,
    System,
}

#[derive(Clone)]
struct Entry {
    at: i64,
    source: Source,
    label: String,
    body: String,
    worker: Option<String>,
    activity: Option<ChatActivity>,
}

impl Entry {
    fn message(message: Message) -> Self {
        let worker = message.meta["relay_from"].as_str().map(str::to_owned);
        let (source, label) = if worker.is_some() {
            let role = message
                .body
                .split("Worker **")
                .nth(1)
                .and_then(|text| text.split([' ', '·', '*']).next())
                .unwrap_or("worker");
            (
                if role == "reviewer" {
                    Source::Reviewer
                } else {
                    Source::Worker
                },
                role.to_owned(),
            )
        } else {
            match message.direction {
                Direction::ToAgent => (Source::User, "You".into()),
                Direction::FromAgent => (Source::Coordinator, "Coordinator".into()),
                Direction::System => (Source::System, "System".into()),
            }
        };
        Self {
            at: message.created_at,
            source,
            label,
            body: message.body,
            worker,
            activity: None,
        }
    }
}

#[derive(Default)]
struct Editor {
    text: Vec<char>,
    cursor: usize,
}

impl Editor {
    fn insert(&mut self, text: &str) {
        let text = text.split('\n').map(clean).collect::<Vec<_>>().join("\n");
        let len = text.chars().count();
        self.text.splice(self.cursor..self.cursor, text.chars());
        self.cursor += len;
    }

    fn handle(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.text.insert(self.cursor, c);
                self.cursor += 1;
            }
            KeyCode::Enter => {
                self.text.insert(self.cursor, '\n');
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.text.remove(self.cursor);
            }
            KeyCode::Delete if self.cursor < self.text.len() => {
                self.text.remove(self.cursor);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
            KeyCode::Home => {
                self.cursor = self.text[..self.cursor]
                    .iter()
                    .rposition(|c| *c == '\n')
                    .map_or(0, |i| i + 1)
            }
            KeyCode::End => {
                self.cursor += self.text[self.cursor..]
                    .iter()
                    .position(|c| *c == '\n')
                    .unwrap_or(self.text.len() - self.cursor)
            }
            _ => {}
        }
    }

    fn value(&self) -> String {
        self.text.iter().collect()
    }
}

enum Dialog {
    Help,
    Search(Editor),
    Palette {
        query: Editor,
        selected: usize,
    },
    NewTask(Editor),
    EditAgent(AgentEditor),
    MoveTask {
        key: String,
        column: usize,
    },
    Links {
        links: Vec<markdown::Link>,
        selected: usize,
    },
    Detail {
        title: String,
        text: String,
        scroll: usize,
    },
}

struct AgentEditor {
    role: &'static str,
    original: AgentSetting,
    fields: [Editor; 3],
    field: usize,
    error: Option<String>,
    picker: Option<ModelPicker>,
}

struct ModelPicker {
    request: usize,
    harness: jgt_core::Harness,
    result: Option<Result<Vec<String>, String>>,
    selected: usize,
}

impl AgentEditor {
    const LABELS: [&str; 3] = ["Model", "Harness", "Effort"];

    fn new(role: &'static str, agent: AgentSetting) -> Self {
        let fields = [
            agent.model.as_str(),
            agent.harness.as_str(),
            agent.effort.as_str(),
        ]
        .map(|text| {
            let mut editor = Editor::default();
            editor.insert(text);
            editor
        });
        Self {
            role,
            original: agent,
            fields,
            field: 0,
            error: None,
            picker: None,
        }
    }

    fn save(&self, workspace: &std::path::Path) -> Result<Option<TeamAgents>> {
        let [model, harness, effort] = self.fields.each_ref().map(|editor| editor.value());
        ensure!(
            ![&model, &harness, &effort]
                .iter()
                .any(|text| text.contains('\n')),
            "Use one line per field."
        );
        let model = (model.trim() != self.original.model).then_some(model);
        let harness = (harness.trim() != self.original.harness.as_str())
            .then(|| crate::parse_harness(harness.trim()).map_err(anyhow::Error::msg))
            .transpose()?;
        let effort = (effort.trim() != self.original.effort).then_some(effort);
        if model.is_none() && harness.is_none() && effort.is_none() {
            return Ok(None);
        }
        crate::agents::set_workspace_role(workspace, self.role, harness, model, effort).map(Some)
    }
}

struct WorkspaceSettings {
    agents: TeamAgents,
    selected: usize,
    wip_limit: u8,
    auto_merge_pr: bool,
}

enum Update {
    Worker(String, data::WorkerDetail),
    Files(Vec<data::ChangedFile>),
    Diff(usize, String, String),
    Notice(String),
    Copy(String),
    Models(usize, jgt_core::Harness, Result<Vec<String>, String>),
}

fn copy_to_clipboard(text: &str) -> io::Result<()> {
    let providers = [
        ("WAYLAND_DISPLAY", "wl-copy", &["--type", "text/plain;charset=utf-8"][..]),
        ("DISPLAY", "xclip", &["-selection", "clipboard"][..]),
    ];
    for (display, program, args) in providers {
        if std::env::var_os(display).is_none() {
            continue;
        }
        let Ok(mut child) = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let written = child
            .stdin
            .take()
            .is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
        let success = child.wait().is_ok_and(|status| status.success());
        if written && success {
            return Ok(());
        }
    }
    crossterm::execute!(io::stdout(), CopyToClipboard::to_clipboard_from(text))
}

struct App {
    workspace: PathBuf,
    team_type: TeamType,
    coordinator: Session,
    connected: bool,
    page: Page,
    sidebar_focus: bool,
    navigation: usize,
    entries: VecDeque<Entry>,
    event_index: usize,
    event_follow: bool,
    event_scroll: usize,
    event_overflow: usize,
    workers: Vec<Session>,
    worker_id: Option<String>,
    worker_tab: WorkerTab,
    worker_detail: data::WorkerDetail,
    worker_loading: Option<String>,
    worker_scroll: usize,
    worker_file: usize,
    follow_logs: bool,
    tasks: Option<Vec<Task>>,
    column: usize,
    card: usize,
    task_key: Option<String>,
    task_scroll: usize,
    files: Vec<data::ChangedFile>,
    file: usize,
    files_loading: bool,
    settings: Option<WorkspaceSettings>,
    drafting: bool,
    drafts: HashMap<String, Editor>,
    draft_target: Option<Session>,
    dialog: Option<Dialog>,
    dialog_id: usize,
    model_request: usize,
    filter: String,
    notice: Option<String>,
    theme: ThemeName,
}

impl App {
    fn new(
        workspace: PathBuf,
        coordinator: Session,
        team_type: TeamType,
        theme: ThemeName,
    ) -> Self {
        Self {
            workspace,
            team_type,
            coordinator,
            theme,
            connected: true,
            page: Page::Coordinator,
            sidebar_focus: false,
            navigation: 2,
            entries: VecDeque::new(),
            event_index: 0,
            event_follow: true,
            event_scroll: 0,
            event_overflow: 0,
            workers: Vec::new(),
            worker_id: None,
            worker_tab: WorkerTab::Overview,
            worker_detail: Default::default(),
            worker_loading: None,
            worker_scroll: 0,
            worker_file: 0,
            follow_logs: true,
            tasks: None,
            column: 0,
            card: 0,
            task_key: None,
            task_scroll: 0,
            files: Vec::new(),
            file: 0,
            files_loading: false,
            settings: None,
            drafting: false,
            drafts: HashMap::new(),
            draft_target: None,
            dialog: None,
            dialog_id: 0,
            model_request: 0,
            filter: String::new(),
            notice: None,
        }
    }

    fn page(&mut self, page: Page) {
        self.page = page;
        self.navigation = Page::ALL.iter().position(|p| *p == page).unwrap_or(0);
        self.sidebar_focus = false;
        self.filter.clear();
        self.dialog = None;
        if page == Page::Workers && self.worker_id.is_none() {
            self.select_worker(0);
        }
        if page == Page::Settings {
            let config = Config::load();
            let team = config.team;
            match team.try_team_type(&self.workspace) {
                Ok(mode) => self.team_type = mode,
                Err(error) => {
                    self.notice = Some(format!("Could not refresh the team mode: {error}"))
                }
            }
            self.settings = Some(WorkspaceSettings {
                agents: crate::agents::load_for_workspace(&self.workspace),
                selected: 0,
                wip_limit: team.wip_limit(&self.workspace),
                auto_merge_pr: config.git.auto_merge_pr,
            });
        }
    }

    fn matching(&self, text: &str) -> bool {
        self.filter.is_empty() || text.to_lowercase().contains(&self.filter)
    }

    fn visible_workers(&self) -> Vec<&Session> {
        self.workers
            .iter()
            .filter(|w| self.matching(&format!("{} {} {}", w.display_name(), w.status, w.id)))
            .collect()
    }

    fn worker(&self) -> Option<&Session> {
        self.workers
            .iter()
            .find(|w| Some(w.id.as_str()) == self.worker_id.as_deref())
    }

    fn select_worker(&mut self, index: usize) {
        let workers = self.visible_workers();
        let id = workers
            .get(index.min(workers.len().saturating_sub(1)))
            .map(|w| w.id.clone());
        if self.worker_id != id {
            self.worker_id = id;
            self.worker_detail = Default::default();
            self.worker_scroll = 0;
            self.worker_file = 0;
        }
    }

    fn columns(&self) -> Vec<TaskStatus> {
        TaskStatus::ALL
            .iter()
            .copied()
            .filter(|column| {
                self.team_type != TeamType::Independent
                    || !matches!(
                        column,
                        TaskStatus::Testing
                            | TaskStatus::ToCommit
                            | TaskStatus::ToPush
                            | TaskStatus::ToOpenPr
                    )
                    || self
                        .tasks
                        .as_ref()
                        .is_some_and(|cards| cards.iter().any(|task| task.status == *column))
            })
            .collect()
    }

    fn cards(&self, column: TaskStatus) -> Vec<&Task> {
        self.tasks
            .iter()
            .flatten()
            .filter(|t| t.status == column && self.matching(&format!("{} {}", t.key, t.title)))
            .collect()
    }

    fn selected_card(&self) -> Option<&Task> {
        let cards = self.cards(*self.columns().get(self.column)?);
        cards
            .get(self.card.min(cards.len().saturating_sub(1)))
            .copied()
    }

    fn detail_task(&self) -> Option<&Task> {
        self.tasks
            .iter()
            .flatten()
            .find(|t| Some(t.key.as_str()) == self.task_key.as_deref())
    }

    fn visible_events(&self) -> Vec<&Entry> {
        self.entries
            .iter()
            .filter(|e| self.matching(&e.label) || self.matching(&e.body))
            .collect()
    }

    fn visible_files(&self) -> Vec<&data::ChangedFile> {
        self.files
            .iter()
            .filter(|f| self.matching(&f.path))
            .collect()
    }

    fn draft_key(&self) -> &str {
        self.draft_target.as_ref().map_or("", |worker| &worker.id)
    }

    fn draft(&self) -> Option<&Editor> {
        let key = if self.drafting {
            self.draft_key()
        } else if self.page == Page::Workers {
            self.worker_id.as_deref().unwrap_or("")
        } else {
            ""
        };
        self.drafts.get(key)
    }

    fn event(&mut self, event: UiEvent) {
        match event {
            UiEvent::Notice(body) => self.push_notice(body, None),
            UiEvent::Activity(kind, body) => self.push_notice(body, Some(kind)),
            UiEvent::Message(message) => self.push(Entry::message(message)),
            UiEvent::Workspace {
                coordinator,
                workers,
                tasks,
            } => {
                if let Some(coordinator) = coordinator {
                    self.coordinator = coordinator;
                }
                self.workers = workers;
                if let Some(tasks) = tasks {
                    let events = self.tasks.as_deref().map(|previous| task_activity(previous, &tasks));
                    self.tasks = Some(tasks);
                    for (kind, body) in events.into_iter().flatten() {
                        self.push_notice(body, Some(kind));
                    }
                }
                self.column = self.column.min(self.columns().len().saturating_sub(1));
                if self.worker().is_none() && self.page == Page::Workers {
                    self.select_worker(0);
                }
            }
            UiEvent::Connection(connected) => self.connected = connected,
        }
    }

    fn push_notice(&mut self, body: String, activity: Option<ChatActivity>) {
        if activity == Some(ChatActivity::Error) {
            self.notice = Some(body.clone());
        }
        self.push(Entry {
            at: jgt_core::now_ms(),
            source: Source::System,
            label: "System".into(),
            body,
            worker: None,
            activity,
        });
    }

    fn push(&mut self, entry: Entry) {
        if self.event_follow {
            self.event_scroll = 0;
        }
        if self.entries.len() >= 3000 {
            self.entries.pop_front();
            self.event_index = self.event_index.saturating_sub(1);
        }
        self.entries.push_back(entry);
    }

    fn update(&mut self, update: Update) {
        match update {
            Update::Models(request, harness, result) => {
                if let Some(Dialog::EditAgent(agent)) = &mut self.dialog
                    && let Some(picker) = &mut agent.picker
                    && picker.request == request
                    && picker.harness == harness
                    && crate::parse_harness(agent.fields[1].value().trim()).ok() == Some(harness)
                {
                    if let Ok(models) = &result {
                        picker.selected = models.iter().position(|model| *model == agent.fields[0].value()).unwrap_or(0);
                    }
                    picker.result = Some(result);
                }
            }
            Update::Worker(id, detail) => {
                if self.worker_loading.as_deref() == Some(&id) {
                    self.worker_loading = None;
                }
                if self.worker_id.as_deref() == Some(&id) {
                    self.worker_detail = detail;
                }
            }
            Update::Files(files) => {
                self.files_loading = false;
                self.files = files;
            }
            Update::Diff(id, title, text) if self.dialog_id == id && self.dialog.is_some() => {
                self.dialog = Some(Dialog::Detail {
                    title,
                    text,
                    scroll: 0,
                });
            }
            Update::Diff(..) => {}
            Update::Notice(text) => self.notice = Some(text),
            Update::Copy(text) => {
                self.notice = Some(match copy_to_clipboard(&text) {
                    Ok(()) => "Clipboard copy sent.".into(),
                    Err(error) => format!("Could not copy to clipboard: {error}"),
                });
            }
        }
    }

    fn refresh_panel(&mut self, client: &HubClient, updates: &mpsc::UnboundedSender<Update>) {
        if self.page == Page::Workers
            && self.worker_loading.is_none()
            && let Some(worker) = self.worker().cloned()
        {
            self.worker_loading = Some(worker.id.clone());
            let (workspace, client, updates) =
                (self.workspace.clone(), client.clone(), updates.clone());
            tokio::spawn(async move {
                let detail = data::worker_detail(&client, workspace, worker.clone()).await;
                let _ = updates.send(Update::Worker(worker.id, detail));
            });
        }
        if self.page == Page::Ide && !self.files_loading {
            self.files_loading = true;
            let (workspace, updates) = (self.workspace.clone(), updates.clone());
            tokio::task::spawn_blocking(move || {
                let _ = updates.send(Update::Files(data::changed_files(&workspace)));
            });
        }
    }

    fn show(&mut self, title: String, text: String) {
        self.dialog_id += 1;
        self.dialog = Some(Dialog::Detail {
            title,
            text,
            scroll: 0,
        });
    }

    fn show_diff(&mut self, updates: &mpsc::UnboundedSender<Update>) {
        let (root, file) = if self.page == Page::Workers {
            (
                self.worker()
                    .and_then(|w| data::worker_worktree(&self.workspace, w)),
                self.worker_detail
                    .files
                    .get(
                        self.worker_file
                            .min(self.worker_detail.files.len().saturating_sub(1)),
                    )
                    .cloned(),
            )
        } else {
            let files = self.visible_files();
            (
                Some(self.workspace.clone()),
                files
                    .get(self.file.min(files.len().saturating_sub(1)))
                    .map(|f| (*f).clone()),
            )
        };
        let Some(file) = file else {
            return;
        };
        let Some(root) = root else {
            self.show(file.path, "The worker worktree is unavailable.".into());
            return;
        };
        self.show(file.path.clone(), "Reading diff…".into());
        let (id, updates) = (self.dialog_id, updates.clone());
        tokio::task::spawn_blocking(move || {
            let text = data::file_diff(&root, &file.path).unwrap_or_else(|e| format!("{e:#}"));
            let _ = updates.send(Update::Diff(id, file.path, text));
        });
    }

    fn selected_event(&self) -> Option<&Entry> {
        let events = self.visible_events();
        let index = if self.event_follow {
            events.len().saturating_sub(1)
        } else {
            self.event_index
        };
        events.get(index).copied()
    }

    fn open_event(&mut self, full_result: bool) {
        let Some(event) = self.selected_event().cloned() else {
            return;
        };
        if full_result
            && let Some(id) = event.worker
            && self
                .workers
                .iter()
                .any(|w| w.id == id || w.external_id == id)
        {
            let id = self
                .workers
                .iter()
                .find(|w| w.id == id || w.external_id == id)
                .unwrap()
                .id
                .clone();
            self.page(Page::Workers);
            if let Some(index) = self.visible_workers().iter().position(|w| w.id == id) {
                self.select_worker(index);
            }
            self.worker_tab = WorkerTab::Result;
        } else {
            self.show(
                format!("{} · {}", view::time(event.at), event.label),
                event.body,
            );
        }
    }

    fn choose(&mut self, action: PaletteAction) {
        self.dialog = None;
        match action {
            PaletteAction::Page(page) => self.page(page),
            PaletteAction::Theme(theme) => {
                self.theme = theme;
                self.notice = Some(format!("Theme: {}", theme.label()));
            }
            PaletteAction::Help => self.dialog = Some(Dialog::Help),
            PaletteAction::NewTask => self.dialog = Some(Dialog::NewTask(Editor::default())),
        }
    }

    fn key(
        &mut self,
        key: KeyEvent,
        client: &HubClient,
        commands: &mpsc::UnboundedSender<UiCommand>,
        updates: &mpsc::UnboundedSender<Update>,
    ) -> bool {
        if key.kind == KeyEventKind::Release {
            return true;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.drafting {
            if key.code == KeyCode::Esc {
                self.drafting = false;
                return true;
            }
            let name = self.draft_key().to_owned();
            let draft = self.drafts.entry(name).or_default();
            if ctrl && key.code == KeyCode::Char('c') {
                *draft = Editor::default();
                return true;
            }
            if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                let text = draft.value();
                if text.trim() == "/exit" {
                    return false;
                }
                if !text.trim().is_empty() {
                    let command = match &self.draft_target {
                        Some(worker) => UiCommand::Worker(worker.clone(), text),
                        None => UiCommand::Coordinator(text),
                    };
                    if commands.send(command).is_ok() {
                        *draft = Editor::default();
                    } else {
                        self.notice = Some("Connection closed. Draft retained.".into());
                    }
                }
            } else {
                draft.handle(key);
            }
            return true;
        }
        if let Some(mut dialog) = self.dialog.take() {
            if key.code == KeyCode::Esc {
                if let Dialog::EditAgent(agent) = &mut dialog && agent.picker.take().is_some() {
                    self.dialog = Some(dialog);
                }
                return true;
            }
            match &mut dialog {
                Dialog::Help => {
                    if key.code == KeyCode::Char('?') {
                        return true;
                    }
                }
                Dialog::Search(editor) => {
                    if key.code == KeyCode::Enter {
                        self.filter = editor.value().to_lowercase();
                        self.event_follow = true;
                        self.event_index = 0;
                        self.event_scroll = 0;
                        self.card = 0;
                        self.file = 0;
                        if self.page == Page::Workers {
                            self.select_worker(0);
                        }
                        return true;
                    }
                    editor.handle(key);
                }
                Dialog::Palette { query, selected } => match key.code {
                    KeyCode::Up => *selected = selected.saturating_sub(1),
                    KeyCode::Down => {
                        *selected = (*selected + 1).min(palette(query).len().saturating_sub(1))
                    }
                    KeyCode::Enter => {
                        if let Some(action) = palette(query).get(*selected) {
                            self.choose(*action);
                        }
                        return true;
                    }
                    _ => {
                        query.handle(key);
                        *selected = 0;
                    }
                },
                Dialog::NewTask(editor) => {
                    if key.code == KeyCode::Enter && key.modifiers.is_empty() {
                        let text = editor.value();
                        let (title, description) = text.split_once('\n').unwrap_or((&text, ""));
                        if !title.trim().is_empty() {
                            let (client, workspace, updates) =
                                (client.clone(), self.workspace.clone(), updates.clone());
                            let (title, description) =
                                (title.trim().to_owned(), description.trim().to_owned());
                            tokio::spawn(async move {
                                let result =
                                    data::create_task(&client, &workspace, title, description)
                                        .await;
                                let _ = updates.send(Update::Notice(outcome(result)));
                            });
                            return true;
                        }
                    } else {
                        editor.handle(key);
                    }
                }
                Dialog::EditAgent(agent) if agent.picker.is_some() => {
                    let picker = agent.picker.as_mut().unwrap();
                    match key.code {
                        KeyCode::Up | KeyCode::Char('k') if key.modifiers.is_empty() => picker.selected = picker.selected.saturating_sub(1),
                        KeyCode::Down | KeyCode::Char('j') if key.modifiers.is_empty() => {
                            if let Some(Ok(models)) = &picker.result {
                                picker.selected = (picker.selected + 1).min(models.len().saturating_sub(1));
                            }
                        }
                        KeyCode::Enter if key.modifiers.is_empty() => {
                            if let Some(Ok(models)) = &picker.result && let Some(model) = models.get(picker.selected) {
                                let mut editor = Editor::default();
                                editor.insert(model);
                                agent.fields[0] = editor;
                                agent.picker = None;
                            }
                        }
                        _ => {}
                    }
                }
                Dialog::EditAgent(agent) => match key.code {
                    KeyCode::Tab => agent.field = (agent.field + 1) % agent.fields.len(),
                    KeyCode::BackTab => {
                        agent.field = (agent.field + agent.fields.len() - 1) % agent.fields.len()
                    }
                    KeyCode::Enter if agent.field == 0 => {
                        match crate::parse_harness(agent.fields[1].value().trim()) {
                            Ok(harness) if agent.role != jgt_core::COORDINATOR || jgt_core::harness::can_coordinate(harness) => {
                                self.model_request += 1;
                                let request = self.model_request;
                                agent.error = None;
                                agent.picker = Some(ModelPicker { request, harness, result: None, selected: 0 });
                                let updates = updates.clone();
                                tokio::task::spawn_blocking(move || {
                                    let result = jgt_core::harness::models(harness, &Config::load());
                                    let _ = updates.send(Update::Models(request, harness, result));
                                });
                            }
                            Ok(_) => agent.error = Some("Coordinator requires Claude Code or Codex. Change Harness to browse models.".into()),
                            Err(error) => agent.error = Some(format!("{error}. Correct Harness to browse models.")),
                        }
                    }
                    KeyCode::Enter => match agent.save(&self.workspace) {
                        Ok(saved) => {
                            if let (Some(settings), Some(agents)) = (&mut self.settings, saved) {
                                settings.agents = agents;
                                self.notice = Some(if agent.role == jgt_core::COORDINATOR {
                                    "Saved Coordinator settings. Applies after a reset.".into()
                                } else {
                                    format!("Saved {} settings for new workers.", agent.role)
                                });
                            }
                            return true;
                        }
                        Err(error) => agent.error = Some(format!("{error:#}")),
                    },
                    KeyCode::Char('u') if ctrl => agent.fields[agent.field] = Editor::default(),
                    _ => agent.fields[agent.field].handle(key),
                },
                Dialog::MoveTask { key: task, column } => match key.code {
                    KeyCode::Up | KeyCode::Char('k') => *column = column.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        *column = (*column + 1).min(self.columns().len() - 1)
                    }
                    KeyCode::Enter => {
                        let (task, to) = (task.clone(), self.columns()[*column]);
                        let (client, workspace, updates) =
                            (client.clone(), self.workspace.clone(), updates.clone());
                        tokio::spawn(async move {
                            let result = data::move_task(&client, &workspace, &task, to).await;
                            let _ = updates.send(Update::Notice(outcome(result)));
                        });
                        return true;
                    }
                    _ => {}
                },
                Dialog::Detail { scroll, text, .. } => match key.code {
                    KeyCode::Char('q' | 'v') => return true,
                    KeyCode::Char('y') if key.modifiers.is_empty() => {
                        let _ = updates.send(Update::Copy(text.clone()));
                    }
                    KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => *scroll += 1,
                    KeyCode::PageUp => *scroll = scroll.saturating_sub(12),
                    KeyCode::PageDown => *scroll += 12,
                    _ => {}
                },
                Dialog::Links { links, selected } => match key.code {
                    KeyCode::Up | KeyCode::Char('k') => *selected = selected.saturating_sub(1),
                    KeyCode::Down | KeyCode::Char('j') => {
                        *selected = (*selected + 1).min(links.len().saturating_sub(1));
                    }
                    KeyCode::Enter => {
                        if let Some(link) = links.get(*selected) {
                            let (url, updates) = (link.url.clone(), updates.clone());
                            tokio::task::spawn_blocking(move || {
                                let result = Command::new("xdg-open").arg(url)
                                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
                                if !result.is_ok_and(|status| status.success()) {
                                    let _ = updates.send(Update::Notice("Could not open the link.".into()));
                                }
                            });
                        }
                        return true;
                    }
                    _ => {}
                },
            }
            self.dialog = Some(dialog);
            return true;
        }
        if ctrl && key.code == KeyCode::Char('p') {
            self.dialog = Some(Dialog::Palette {
                query: Editor::default(),
                selected: 0,
            });
            return true;
        }
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'd')) {
            return false;
        }
        match key.code {
            KeyCode::Char('q') => return false,
            KeyCode::Char('b') => self.page(Page::Board),
            KeyCode::Char('c') => self.page(Page::Coordinator),
            KeyCode::Char('w') => self.page(Page::Workers),
            KeyCode::Char('e') => self.page(Page::Ide),
            KeyCode::Char('s') => self.page(Page::Settings),
            KeyCode::Char('?') => self.dialog = Some(Dialog::Help),
            KeyCode::Char('/') if self.page != Page::Settings => {
                self.dialog = Some(Dialog::Search(Editor::default()))
            }
            KeyCode::Char('i') if self.page != Page::Settings => {
                let target = if self.page == Page::Workers {
                    self.worker().cloned()
                } else {
                    None
                };
                if self.page != Page::Workers
                    || target
                        .as_ref()
                        .is_some_and(|worker| worker.status.accepts_messages())
                {
                    self.draft_target = target;
                    self.drafting = true;
                    if self.page == Page::Coordinator {
                        self.sidebar_focus = false;
                    }
                } else {
                    self.notice = Some("Select a worker that can receive messages.".into());
                }
            }
            KeyCode::Tab | KeyCode::BackTab => self.sidebar_focus = !self.sidebar_focus,
            KeyCode::Esc => {
                if self.page == Page::Board && self.task_key.take().is_some() {
                    return true;
                }
                if !self.filter.is_empty() {
                    self.filter.clear();
                } else {
                    self.page(Page::Coordinator);
                }
            }
            _ if self.sidebar_focus => self.sidebar_key(key.code),
            _ if self.page == Page::Settings && matches!(key.code, KeyCode::Enter | KeyCode::Char(' '))
                && self.settings.as_ref().is_some_and(|settings| settings.selected == config::roles().count()) =>
            {
                self.toggle_auto_merge(client, updates);
            }
            _ => self.page_key(key.code, updates),
        }
        true
    }

    fn sidebar_key(&mut self, key: KeyCode) {
        let workers = self.visible_workers();
        let max = Page::ALL.len() + workers.len();
        match key {
            KeyCode::Up | KeyCode::Char('k') => self.navigation = self.navigation.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => {
                self.navigation = (self.navigation + 1).min(max - 1)
            }
            KeyCode::Enter => {
                if let Some(page) = Page::ALL.get(self.navigation) {
                    self.page(*page);
                } else {
                    let worker = workers
                        .get(self.navigation - Page::ALL.len())
                        .map(|w| w.id.clone());
                    self.page(Page::Workers);
                    if let Some(index) = self
                        .workers
                        .iter()
                        .position(|w| Some(&w.id) == worker.as_ref())
                    {
                        self.select_worker(index);
                    }
                }
            }
            _ => {}
        }
    }

    fn page_key(&mut self, key: KeyCode, updates: &mpsc::UnboundedSender<Update>) {
        let delta = match key {
            KeyCode::Down | KeyCode::Char('j') => 1,
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::PageDown => 10,
            KeyCode::PageUp => -10,
            _ => 0,
        };
        let horizontal = match key {
            KeyCode::Right | KeyCode::Char('l') => 1,
            KeyCode::Left | KeyCode::Char('h') => -1,
            _ => 0,
        };
        match self.page {
            Page::Coordinator => match key {
                KeyCode::End | KeyCode::Char('f') => {
                    self.event_follow = true;
                    self.event_scroll = 0;
                }
                KeyCode::PageUp if self.event_scroll > 0 => {
                    self.event_scroll = self.event_scroll.saturating_sub(10);
                }
                KeyCode::PageDown if self.event_scroll < self.event_overflow => {
                    if self.event_follow {
                        self.event_index = self.visible_events().len().saturating_sub(1);
                        self.event_follow = false;
                    }
                    self.event_scroll = (self.event_scroll + 10).min(self.event_overflow);
                }
                KeyCode::Enter => self.open_event(false),
                KeyCode::Char('v') => self.open_event(true),
                KeyCode::Char('p') => {
                    self.show("Workspace path".into(), self.workspace.to_string_lossy().into_owned());
                }
                KeyCode::Char('o') => {
                    if let Some(entry) = self.selected_event() {
                        let links = view::message_links(&entry.body);
                        if links.is_empty() {
                            self.notice = Some("No links in this message.".into());
                        } else {
                            self.dialog = Some(Dialog::Links { links, selected: 0 });
                        }
                    }
                }
                KeyCode::Char('y') => {
                    if let Some(entry) = self.selected_event() {
                        let _ = updates.send(Update::Copy(entry.body.clone()));
                    }
                }
                _ if delta != 0 => {
                    let end = self.visible_events().len().saturating_sub(1);
                    let index = if self.event_follow {
                        end
                    } else {
                        self.event_index
                    };
                    self.event_index = index.saturating_add_signed(delta).min(end);
                    self.event_follow = self.event_index == end;
                    self.event_scroll = 0;
                }
                _ => {}
            },
            Page::Workers => match key {
                KeyCode::Char('1'..='4') => {
                    let KeyCode::Char(number) = key else {
                        unreachable!()
                    };
                    self.worker_tab = WorkerTab::ALL[(number as usize) - ('1' as usize)];
                    self.worker_scroll = 0;
                }
                KeyCode::Char('v') => {
                    self.worker_tab = WorkerTab::Result;
                    self.worker_scroll = 0;
                }
                KeyCode::Char('f') => self.follow_logs = !self.follow_logs,
                KeyCode::Char('[' | ']') => {
                    let workers = self.visible_workers();
                    let index = workers
                        .iter()
                        .position(|w| Some(w.id.as_str()) == self.worker_id.as_deref())
                        .unwrap_or(0);
                    self.select_worker(index.saturating_add_signed(if key == KeyCode::Char(']') {
                        1
                    } else {
                        -1
                    }));
                }
                KeyCode::Enter if self.worker_tab == WorkerTab::Files => self.show_diff(updates),
                _ if horizontal != 0 => {
                    let at = WorkerTab::ALL
                        .iter()
                        .position(|tab| *tab == self.worker_tab)
                        .unwrap_or(0);
                    self.worker_tab = WorkerTab::ALL[at.saturating_add_signed(horizontal).min(3)];
                    self.worker_scroll = 0;
                }
                _ if delta != 0 && self.worker_tab == WorkerTab::Files => {
                    self.worker_file = self
                        .worker_file
                        .saturating_add_signed(delta)
                        .min(self.worker_detail.files.len().saturating_sub(1));
                }
                _ if delta != 0 => {
                    if self.worker_tab == WorkerTab::Logs {
                        self.follow_logs = false;
                    }
                    self.worker_scroll = self.worker_scroll.saturating_add_signed(delta);
                }
                _ => {}
            },
            Page::Board => match key {
                KeyCode::Char('n') => self.dialog = Some(Dialog::NewTask(Editor::default())),
                KeyCode::Char('m') => {
                    if let Some(task) = self.detail_task().or_else(|| self.selected_card()) {
                        let column = self
                            .columns()
                            .iter()
                            .position(|status| *status == task.status)
                            .unwrap_or(0);
                        self.dialog = Some(Dialog::MoveTask {
                            key: task.key.clone(),
                            column,
                        });
                    }
                }
                KeyCode::Enter => {
                    self.task_key = self.selected_card().map(|task| task.key.clone());
                    self.task_scroll = 0;
                }
                _ if delta != 0 && self.task_key.is_some() => {
                    self.task_scroll = self.task_scroll.saturating_add_signed(delta)
                }
                _ if delta != 0 => {
                    let len = self.cards(self.columns()[self.column]).len();
                    self.card = self
                        .card
                        .saturating_add_signed(delta)
                        .min(len.saturating_sub(1));
                }
                _ if horizontal != 0 && self.task_key.is_none() => {
                    self.column = self
                        .column
                        .saturating_add_signed(horizontal)
                        .min(self.columns().len() - 1);
                    self.card = 0;
                }
                _ => {}
            },
            Page::Ide => match key {
                KeyCode::Enter | KeyCode::Char('v') => self.show_diff(updates),
                _ if delta != 0 => {
                    self.file = self
                        .file
                        .saturating_add_signed(delta)
                        .min(self.visible_files().len().saturating_sub(1));
                }
                _ => {}
            },
            Page::Settings => {
                if let Some(settings) = &mut self.settings {
                    settings.selected = settings
                        .selected
                        .saturating_add_signed(delta)
                        .min(config::roles().count());
                    if key == KeyCode::Enter
                        && let Some(role) = config::roles().nth(settings.selected)
                        && let Some(agent) = settings.agents.roles.get(role)
                    {
                        self.dialog =
                            Some(Dialog::EditAgent(AgentEditor::new(role, agent.clone())));
                    }
                }
            }
        }
    }

    fn toggle_auto_merge(&mut self, client: &HubClient, updates: &mpsc::UnboundedSender<Update>) {
        let Some(settings) = &mut self.settings else { return; };
        let enabled = !settings.auto_merge_pr;
        let result = Config::try_load_from(&jgt_core::paths::config_path()).and_then(|mut config| {
            config.git.auto_merge_pr = enabled;
            config.save()
        });
        match result {
            Ok(()) => {
                settings.auto_merge_pr = enabled;
                let (client, updates) = (client.clone(), updates.clone());
                tokio::spawn(async move {
                    if let Err(error) = client.post::<_, Config>("/v1/config/reload", &()).await {
                        let _ = updates.send(Update::Notice(format!("Saved Auto-merge PR. Hub reload failed: {error}")));
                    }
                });
            }
            Err(error) => self.notice = Some(format!("Could not save Auto-merge PR: {error}")),
        }
    }

    fn paste(&mut self, text: &str) {
        if self.drafting {
            self.drafts
                .entry(self.draft_key().to_owned())
                .or_default()
                .insert(text);
        } else if let Some(
            Dialog::Search(editor)
            | Dialog::NewTask(editor)
            | Dialog::Palette { query: editor, .. },
        ) = &mut self.dialog
        {
            editor.insert(text);
        } else if let Some(Dialog::EditAgent(agent)) = &mut self.dialog {
            if agent.picker.is_none() {
                agent.fields[agent.field].insert(text);
            }
        }
    }
}

fn task_activity(previous: &[Task], tasks: &[Task]) -> Vec<(ChatActivity, String)> {
    let latest = previous.iter().map(|task| task.created_at).max().unwrap_or(0);
    let previous: HashMap<_, _> = previous.iter().map(|task| (&task.id, task)).collect();
    let mut events = Vec::new();
    for task in tasks {
        let Some(old) = previous.get(&task.id) else {
            if task.created_at >= latest {
                events.push((ChatActivity::TaskCreated, format!("{} · {}", task.key, task.title)));
            }
            continue;
        };
        if task.status == TaskStatus::Done && old.status != TaskStatus::Done {
            events.push((ChatActivity::TaskCompleted, format!("{} · {}", task.key, task.title)));
        } else if let Some(waiting) = &task.waiting {
            if old.waiting.as_ref() != Some(waiting) {
                events.push((ChatActivity::Blocked, format!("{} · {}", task.key, waiting.reason)));
            }
        } else if !task.blocked_by.is_empty() && old.blocked_by != task.blocked_by {
            events.push((ChatActivity::Blocked, format!("{} · Waiting for {}", task.key, task.blocked_by.join(", "))));
        }
    }
    events
}

#[derive(Clone, Copy)]
enum PaletteAction {
    Page(Page),
    Theme(ThemeName),
    NewTask,
    Help,
}

impl PaletteAction {
    fn label(self) -> String {
        match self {
            Self::Page(page) => page.label().into(),
            Self::Theme(theme) => format!("Theme · {}", theme.label()),
            Self::NewTask => "Create task".into(),
            Self::Help => "Keyboard shortcuts".into(),
        }
    }
}

fn palette(query: &Editor) -> Vec<PaletteAction> {
    let query = query.value().to_lowercase();
    Page::ALL
        .into_iter()
        .map(PaletteAction::Page)
        .chain(ThemeName::ALL.into_iter().map(PaletteAction::Theme))
        .chain([PaletteAction::NewTask, PaletteAction::Help])
        .filter(|action| action.label().to_lowercase().contains(&query))
        .collect()
}

fn outcome(result: Result<String>) -> String {
    result.unwrap_or_else(|error| format!("{error:#}"))
}

struct Screen(ratatui::DefaultTerminal);

impl Screen {
    fn open() -> Result<Self> {
        let terminal = ratatui::try_init()?;
        let screen = Self(terminal);
        crossterm::execute!(io::stdout(), event::EnableBracketedPaste)?;
        Ok(screen)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = crossterm::execute!(io::stdout(), event::DisableBracketedPaste);
        let _ = ratatui::try_restore();
    }
}

pub(crate) async fn run(
    client: HubClient,
    workspace: PathBuf,
    coordinator: Session,
    team_type: TeamType,
    theme: Option<ThemeName>,
    commands: mpsc::UnboundedSender<UiCommand>,
    mut events: mpsc::UnboundedReceiver<UiEvent>,
) -> Result<Option<String>> {
    let mut screen = Screen::open()?;
    let style = Config::load().desktop.style;
    let mut app = App::new(
        workspace,
        coordinator,
        team_type,
        theme.unwrap_or_else(|| {
            if style == "jg-violet" { ThemeName::TokyoNight } else { ThemeName::configured(&style) }
        }),
    );
    let (updates, mut received) = mpsc::unbounded_channel();
    let mut input = EventStream::new();
    let mut tick = tokio::time::interval(Duration::from_millis(400));
    let mut last_poll = std::time::Instant::now();
    loop {
        screen.0.draw(|frame| view::draw(frame, &mut app))?;
        tokio::select! {
            Some(update) = received.recv() => app.update(update),
            event = events.recv() => {
                let Some(event) = event else { break; };
                app.event(event);
            },
            event = input.next() => match event.transpose()? {
                Some(Event::Key(key)) => {
                    if !app.key(key, &client, &commands, &updates) { break; }
                    app.refresh_panel(&client, &updates);
                }
                Some(Event::Paste(text)) => app.paste(&text),
                Some(_) => {}
                None => break,
            },
            _ = tick.tick() => if last_poll.elapsed() >= Duration::from_secs(1) {
                app.refresh_panel(&client, &updates);
                last_poll = std::time::Instant::now();
            },
        }
    }
    drop(screen);
    drop(commands);
    while let Some(event) = events.recv().await {
        app.event(event);
    }
    Ok(app.notice.filter(|notice| {
        notice.starts_with("Could not send:") || notice.contains("Could not wake the worker:")
    }))
}

pub(crate) async fn inspect_worker(query: &str) -> Result<()> {
    let worker = crate::commands::find(query).await?;
    ensure!(worker.is_worker(), "session is not a worker");
    println!(
        "{} · {} · {}\nSession: {}",
        worker.display_name(),
        worker.harness.label(),
        worker.status,
        worker.id
    );
    let workspace = worker
        .sandbox_project
        .as_deref()
        .or(worker.cwd.as_deref())
        .map(jgt_core::team::project_folder)
        .map(PathBuf::from)
        .context("worker has no workspace")?;
    let detail = data::worker_detail(&HubClient::default(), workspace, worker).await;
    if let Some(result) = detail.full_result() {
        for line in result.lines() {
            println!("{}", clean(line));
        }
    }
    Ok(())
}

pub(crate) async fn worker_logs(query: &str, follow: bool) -> Result<()> {
    let worker = crate::commands::find(query).await?;
    ensure!(worker.is_worker(), "session is not a worker");
    let mut cursor = None;
    loop {
        let (next, text) = data::read_log(&worker, cursor)?;
        cursor = Some(next);
        if !text.is_empty() {
            print!(
                "{}",
                text.split_inclusive('\n')
                    .map(|line| {
                        if let Some(line) = line.strip_suffix('\n') {
                            format!("{}\n", clean(line))
                        } else {
                            clean(line)
                        }
                    })
                    .collect::<String>()
            );
            io::stdout().flush()?;
        }
        if !follow {
            break;
        }
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::ValueEnum;
    use ratatui::{Terminal, backend::TestBackend};

    fn session(id: &str, role: &str, directory: &str) -> Session {
        serde_json::from_value(serde_json::json!({
            "id": id, "external_id": id, "role": role, "harness": "codex",
            "status": "active", "cwd": directory, "listen": false, "mirror": false,
            "archived": false, "awaiting_reply": false, "created_at": 1,
            "updated_at": 1, "last_seen_at": 1
        }))
        .unwrap()
    }

    fn app() -> App {
        let mut app = App::new(
            "/project".into(),
            session("c1", "coordinator", "/project"),
            TeamType::Independent,
            ThemeName::TokyoNight,
        );
        app.workers.push(session(
            "r1",
            "reviewer",
            "/project/.team/worktrees/jgt-154",
        ));
        let mut task = Task::new(
            "/project",
            154,
            "Preserve fixture newlines",
            TaskStatus::Review,
        );
        task.worktree = Some("jgt-154".into());
        app.tasks = Some(vec![task]);
        app
    }

    #[test]
    fn composer_keeps_navigation_keys_and_delivers_multiline_text() {
        let mut app = app();
        let client = HubClient::new("/unused".into());
        let (commands, mut received) = mpsc::unbounded_channel();
        let (updates, _) = mpsc::unbounded_channel();
        for key in [
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        ] {
            assert!(app.key(key, &client, &commands, &updates));
        }
        assert_eq!(app.page.label(), "Coordinator");
        assert!(matches!(received.try_recv(), Ok(UiCommand::Coordinator(text)) if text == "b\nq"));
    }

    #[test]
    fn copy_uses_only_the_selected_message_body() {
        let mut app = app();
        let body = "First line\n  indented second line\n\nLast line";
        for (source, text) in [(Source::Coordinator, body), (Source::Worker, "Worker result")] {
            app.push(Entry {
                at: 0,
                source,
                label: "Chat sender".into(),
                body: text.into(),
                worker: None,
                activity: None,
            });
        }
        let client = HubClient::new("/unused".into());
        let (commands, _) = mpsc::unbounded_channel();
        let (updates, mut received) = mpsc::unbounded_channel();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        assert!(app.key(key(KeyCode::Up), &client, &commands, &updates));
        assert!(app.key(key(KeyCode::Char('y')), &client, &commands, &updates));
        assert!(matches!(received.try_recv(), Ok(Update::Copy(text)) if text == body));

        assert!(app.key(key(KeyCode::Enter), &client, &commands, &updates));
        assert!(app.key(key(KeyCode::Char('y')), &client, &commands, &updates));
        assert!(matches!(received.try_recv(), Ok(Update::Copy(text)) if text == body));
    }

    #[test]
    fn settings_validate_and_save_only_the_edited_role_fields() {
        let mut app = app();
        let workspace =
            std::env::temp_dir().join(format!("jgt-tui-settings-{}", std::process::id()));
        std::fs::create_dir_all(&workspace).unwrap();
        app.workspace = workspace.clone();
        let mut agents = TeamAgents::resolve(&Config::default().team, &workspace);
        agents
            .set_role(
                "coder",
                Some(jgt_core::Harness::Codex),
                Some("original-model".into()),
                Some("low".into()),
            )
            .unwrap();
        agents.write(&workspace).unwrap();
        let reviewer = agents.roles["reviewer"].clone();
        app.page = Page::Settings;
        app.settings = Some(WorkspaceSettings {
            agents: agents.clone(),
            selected: 0,
            wip_limit: 1,
            auto_merge_pr: false,
        });
        let client = HubClient::new("/unused".into());
        let (commands, _) = mpsc::unbounded_channel();
        let (updates, _) = mpsc::unbounded_channel();
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let clear = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        for key in [down, enter, clear, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), enter] {
            assert!(app.key(key, &client, &commands, &updates));
        }
        assert!(
            matches!(&app.dialog, Some(Dialog::EditAgent(agent)) if agent.error.as_deref() == Some("model cannot be empty"))
        );
        assert_eq!(
            TeamAgents::load(&workspace).unwrap().roles["coder"].model,
            "original-model"
        );
        agents
            .set_role("coder", None, None, Some("high".into()))
            .unwrap();
        agents.write(&workspace).unwrap();
        assert!(app.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &client, &commands, &updates));
        app.paste("updated-model");
        assert!(app.key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &client, &commands, &updates));
        assert!(app.key(enter, &client, &commands, &updates));
        assert!(app.dialog.is_none());
        let saved = TeamAgents::load(&workspace).unwrap();
        assert_eq!(saved.roles["coder"].model, "updated-model");
        assert_eq!(saved.roles["coder"].harness, jgt_core::Harness::Codex);
        assert_eq!(saved.roles["coder"].effort, "high");
        assert_eq!(saved.roles["reviewer"], reviewer);
        std::fs::remove_file(workspace.join(".team/agents.json")).unwrap();
        std::fs::remove_dir(workspace.join(".team")).unwrap();
        std::fs::remove_dir(workspace).unwrap();
    }

    #[tokio::test]
    async fn model_picker_handles_navigation_cancellation_and_stale_results() {
        let mut app = app();
        let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
        let mut editor = AgentEditor::new("coder", agents.roles["coder"].clone());
        editor.fields[1] = Editor::default();
        editor.fields[1].insert("claude-code");
        editor.fields[0] = Editor::default();
        editor.fields[0].insert("second");
        app.dialog = Some(Dialog::EditAgent(editor));
        let client = HubClient::new("/unused".into());
        let (commands, _) = mpsc::unbounded_channel();
        let (updates, _) = mpsc::unbounded_channel();
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.key(key(KeyCode::Enter), &client, &commands, &updates);
        let request = app.model_request;
        app.update(Update::Models(request, jgt_core::Harness::ClaudeCode, Ok(vec!["first".into(), "second".into(), "third".into()])));
        assert!(matches!(&app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().selected == 1));
        app.paste("ignored");
        app.key(key(KeyCode::Tab), &client, &commands, &updates);
        app.key(key(KeyCode::Down), &client, &commands, &updates);
        app.key(key(KeyCode::Enter), &client, &commands, &updates);
        assert!(matches!(&app.dialog, Some(Dialog::EditAgent(agent)) if agent.field == 0 && agent.fields[0].value() == "third" && agent.picker.is_none()));
        app.key(key(KeyCode::Enter), &client, &commands, &updates);
        app.update(Update::Models(request, jgt_core::Harness::ClaudeCode, Ok(vec!["stale".into()])));
        assert!(matches!(&app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().result.is_none()));
        app.key(key(KeyCode::Esc), &client, &commands, &updates);
        assert!(matches!(&app.dialog, Some(Dialog::EditAgent(agent)) if agent.fields[0].value() == "third" && agent.picker.is_none()));
        app.key(key(KeyCode::Esc), &client, &commands, &updates);
        assert!(app.dialog.is_none());
    }

    #[tokio::test]
    async fn model_picker_keeps_failures_and_empty_results_in_editor() {
        let mut app = app();
        let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
        let mut editor = AgentEditor::new(jgt_core::COORDINATOR, agents.roles[jgt_core::COORDINATOR].clone());
        editor.fields[1] = Editor::default();
        editor.fields[1].insert("claude-code");
        app.dialog = Some(Dialog::EditAgent(editor));
        let client = HubClient::new("/unused".into());
        let (commands, _) = mpsc::unbounded_channel();
        let (updates, _) = mpsc::unbounded_channel();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        for result in [Err("discovery failed".into()), Ok(Vec::new())] {
            app.key(enter, &client, &commands, &updates);
            app.update(Update::Models(app.model_request, jgt_core::Harness::ClaudeCode, result));
            app.key(enter, &client, &commands, &updates);
            assert!(matches!(&app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.is_some()));
            app.key(esc, &client, &commands, &updates);
        }
    }

    struct SettingsFixture {
        app: App,
        client: HubClient,
        commands: mpsc::UnboundedSender<UiCommand>,
        updates: mpsc::UnboundedSender<Update>,
    }

    impl SettingsFixture {
        fn new(name: &str) -> Self {
            let mut app = app();
            app.workspace = std::env::temp_dir().join(format!("jgt-tui-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&app.workspace).unwrap();
            let mut agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
            for role in ["coordinator", "coder"] {
                agents.set_role(role, Some(jgt_core::Harness::ClaudeCode), Some("custom-model".into()), Some("medium".into())).unwrap();
            }
            agents.write(&app.workspace).unwrap();
            app.page = Page::Settings;
            app.settings = Some(WorkspaceSettings { agents, selected: 0, wip_limit: 1, auto_merge_pr: false });
            let (commands, _) = mpsc::unbounded_channel();
            let (updates, _) = mpsc::unbounded_channel();
            Self { app, client: HubClient::new("/unused".into()), commands, updates }
        }

        fn key(&mut self, code: KeyCode) {
            assert!(self.app.key(KeyEvent::new(code, KeyModifiers::NONE), &self.client, &self.commands, &self.updates));
        }

        fn open(&mut self, role: &str) {
            self.app.settings.as_mut().unwrap().selected = config::roles().position(|item| item == role).unwrap();
            self.key(KeyCode::Enter);
        }

        fn models(&mut self, models: &[&str]) {
            self.app.update(Update::Models(self.app.model_request, jgt_core::Harness::ClaudeCode, Ok(models.iter().map(|model| (*model).into()).collect())));
        }
    }

    impl Drop for SettingsFixture {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.app.workspace).unwrap();
        }
    }

    #[tokio::test]
    async fn picker_selection_requires_explicit_save_for_each_role() {
        for role in ["coordinator", "coder"] {
            let mut fixture = SettingsFixture::new(role);
            let before = TeamAgents::load(&fixture.app.workspace).unwrap();
            fixture.open(role);
            fixture.key(KeyCode::Enter);
            assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.is_some()));
            assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles, before.roles);
            fixture.models(&["first", "second"]);
            assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().selected == 0));
            fixture.key(KeyCode::Down);
            fixture.key(KeyCode::Enter);
            assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.fields[0].value() == "second" && agent.picker.is_none()));
            assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles, before.roles);
            let mut concurrent = before.clone();
            concurrent.set_role(role, None, None, Some("high".into())).unwrap();
            concurrent.write(&fixture.app.workspace).unwrap();
            fixture.key(KeyCode::Tab);
            fixture.key(KeyCode::Enter);
            let saved = TeamAgents::load(&fixture.app.workspace).unwrap();
            assert_eq!(saved.roles[role].model, "second");
            assert_eq!(saved.roles[role].effort, "high");
            for (other, settings) in &before.roles {
                if other != role { assert_eq!(&saved.roles[other], settings); }
            }
            let notice = if role == "coordinator" { "Saved Coordinator settings. Applies after a reset." } else { "Saved coder settings for new workers." };
            assert_eq!(fixture.app.notice.as_deref(), Some(notice));
        }
    }

    #[tokio::test]
    async fn picker_clamps_navigation_and_does_not_edit_the_form() {
        let mut fixture = SettingsFixture::new("navigation");
        fixture.open("coder");
        fixture.key(KeyCode::Enter);
        let models: Vec<String> = (0..40).map(|i| format!("model-{i}")).collect();
        fixture.app.update(Update::Models(fixture.app.model_request, jgt_core::Harness::ClaudeCode, Ok(models)));
        fixture.key(KeyCode::Up);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().selected == 0));
        for _ in 0..50 { fixture.key(KeyCode::Down); }
        fixture.key(KeyCode::Char('x'));
        fixture.key(KeyCode::Tab);
        fixture.app.paste("ignored");
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().selected == 39 && agent.field == 0 && agent.fields[0].value() == "custom-model"));
        let mut terminal = Terminal::new(TestBackend::new(60, 15)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut fixture.app)).unwrap();
        let screen = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
        assert!(screen.contains("model-39"));
        assert!(screen.contains("Enter Choose"));
        assert!(screen.contains("›"));
        let rows: Vec<String> = terminal.backend().buffer().content.chunks(60)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect()).collect();
        let previous = rows.iter().position(|row| row.contains("model-38")).unwrap();
        assert!(rows[previous + 1].contains("› model-39"));
        assert!(rows[previous + 2].contains("› model-39"));
        fixture.key(KeyCode::Esc);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.fields[0].value() == "custom-model" && agent.picker.is_none()));
        fixture.key(KeyCode::Tab);
        fixture.app.key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), &fixture.client, &fixture.commands, &fixture.updates);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.field == 0));
        fixture.app.paste("-edited");
        fixture.key(KeyCode::Enter);
        fixture.key(KeyCode::Esc);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.fields[0].value() == "custom-model-edited"));
        fixture.key(KeyCode::Esc);
        assert!(fixture.app.dialog.is_none());
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coder"].model, "custom-model");
    }

    #[tokio::test]
    async fn picker_rejects_stale_results_after_context_changes() {
        let mut fixture = SettingsFixture::new("stale-context");
        fixture.open("coder");
        fixture.key(KeyCode::Enter);
        let old = fixture.app.model_request;
        fixture.key(KeyCode::Esc);
        fixture.app.update(Update::Models(old, jgt_core::Harness::ClaudeCode, Ok(vec!["stale".into()])));
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.is_none()));
        fixture.key(KeyCode::Enter);
        fixture.app.update(Update::Models(old, jgt_core::Harness::ClaudeCode, Ok(vec!["stale".into()])));
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().result.is_none()));
        if let Some(Dialog::EditAgent(agent)) = &mut fixture.app.dialog {
            agent.fields[1] = Editor::default();
            agent.fields[1].insert("codex");
        }
        fixture.models(&["stale"]);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().result.is_none()));
        let old = fixture.app.model_request;
        fixture.key(KeyCode::Esc);
        fixture.key(KeyCode::Esc);
        fixture.open("coordinator");
        fixture.key(KeyCode::Enter);
        fixture.app.update(Update::Models(old, jgt_core::Harness::ClaudeCode, Ok(vec!["stale".into()])));
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.role == "coordinator" && agent.picker.as_ref().unwrap().result.is_none()));
    }

    #[tokio::test]
    async fn invalid_harness_and_loading_picker_cannot_save() {
        let mut fixture = SettingsFixture::new("invalid-harness");
        fixture.open("coordinator");
        fixture.key(KeyCode::Enter);
        fixture.key(KeyCode::Enter);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.as_ref().unwrap().result.is_none()));
        fixture.key(KeyCode::Esc);
        for harness in ["invalid-harness", "opencode"] {
            if let Some(Dialog::EditAgent(agent)) = &mut fixture.app.dialog {
                agent.fields[1] = Editor::default();
                agent.fields[1].insert(harness);
            }
            fixture.key(KeyCode::Enter);
            assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.picker.is_none() && agent.error.is_some()));
        }
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coordinator"].model, "custom-model");
    }

    #[test]
    fn manual_character_entry_saves_model() {
        let mut fixture = SettingsFixture::new("manual-character-entry");
        fixture.open("coder");
        for character in "-typed".chars() {
            fixture.key(KeyCode::Char(character));
        }
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.fields[0].value() == "custom-model-typed"));
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coder"].model, "custom-model");
        fixture.key(KeyCode::Tab);
        fixture.key(KeyCode::Enter);
        assert!(fixture.app.dialog.is_none());
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coder"].model, "custom-model-typed");
    }

    #[test]
    fn manual_entry_rejects_multiline_and_unchanged_form_closes() {
        let mut fixture = SettingsFixture::new("manual-entry");
        fixture.open("coder");
        fixture.app.paste("\ninvalid");
        fixture.key(KeyCode::Tab);
        fixture.key(KeyCode::Enter);
        assert!(matches!(&fixture.app.dialog, Some(Dialog::EditAgent(agent)) if agent.error.as_deref() == Some("Use one line per field.")));
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coder"].model, "custom-model");
        fixture.key(KeyCode::Esc);
        fixture.open("coder");
        fixture.key(KeyCode::Tab);
        fixture.key(KeyCode::Enter);
        assert!(fixture.app.dialog.is_none());
        assert!(fixture.app.notice.is_none());
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coder"].model, "custom-model");
    }

    #[test]
    fn unchanged_editor_save_keeps_concurrent_settings() {
        let fixture = SettingsFixture::new("unchanged");
        let agents = TeamAgents::load(&fixture.app.workspace).unwrap();
        let editor = AgentEditor::new("coder", agents.roles["coder"].clone());
        let mut concurrent = agents.clone();
        concurrent.set_role("coder", None, Some("concurrent".into()), None).unwrap();
        concurrent.write(&fixture.app.workspace).unwrap();
        assert!(editor.save(&fixture.app.workspace).unwrap().is_none());
        assert_eq!(TeamAgents::load(&fixture.app.workspace).unwrap().roles["coder"].model, "concurrent");
    }

    #[test]
    fn model_picker_renders_selected_option_at_constrained_sizes() {
        for width in [34, 100] {
            let mut app = app();
            let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
            let mut editor = AgentEditor::new("coder", agents.roles["coder"].clone());
            editor.picker = Some(ModelPicker {
                request: 1,
                harness: jgt_core::Harness::ClaudeCode,
                result: Some(Ok((0..40).map(|i| format!("model-{i}")).collect())),
                selected: 39,
            });
            app.dialog = Some(Dialog::EditAgent(editor));
            let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
            terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
            let screen = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
            assert!(screen.contains("model-39"));
        }
    }

    #[test]
    fn narrow_model_picker_shows_selected_long_identifier_suffix() {
        let mut app = app();
        let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
        let mut editor = AgentEditor::new("coder", agents.roles["coder"].clone());
        editor.picker = Some(ModelPicker {
            request: 1,
            harness: jgt_core::Harness::ClaudeCode,
            result: Some(Ok(vec![
                "shared-very-long-model-prefix-first".into(),
                "shared-very-long-model-prefix-second".into(),
            ])),
            selected: 1,
        });
        app.dialog = Some(Dialog::EditAgent(editor));
        let mut terminal = Terminal::new(TestBackend::new(34, 12)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
        assert!(screen.contains("second"));
        assert!(screen.contains("Esc Back"));
    }

    #[test]
    fn narrow_model_picker_keeps_manual_entry_guidance_visible_after_long_error() {
        let mut app = app();
        let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
        let mut editor = AgentEditor::new("coder", agents.roles["coder"].clone());
        editor.picker = Some(ModelPicker {
            request: 1,
            harness: jgt_core::Harness::ClaudeCode,
            result: Some(Err("provider error ".repeat(30))),
            selected: 0,
        });
        app.dialog = Some(Dialog::EditAgent(editor));
        let mut terminal = Terminal::new(TestBackend::new(34, 12)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
        assert!(screen.contains("Could not load models:"));
        assert!(screen.contains("Esc to enter a model"));
        assert!(screen.contains("manually."));
        assert!(screen.contains("Esc Back"));
    }

    #[test]
    fn narrow_agent_editor_keeps_save_and_validation_visible() {
        let mut app = app();
        let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
        let mut editor = AgentEditor::new("coder", agents.roles["coder"].clone());
        editor.fields[0].insert(&"long-model-value".repeat(10));
        editor.error = Some("model cannot be empty".into());
        app.dialog = Some(Dialog::EditAgent(editor));
        let mut terminal = Terminal::new(TestBackend::new(34, 12)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
        assert!(screen.contains("model cannot be empty"));
        assert!(screen.contains("Tab then Enter to save"));
        assert!(screen.contains("Esc Cancel"));

        if let Some(Dialog::EditAgent(editor)) = &mut app.dialog {
            editor.field = 1;
            editor.error = Some("Coordinator requires Claude Code or Codex. Change Harness to browse models.".into());
        }
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let screen = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>();
        assert!(screen.contains("browse models."));
        assert!(screen.contains("Enter Save"));
        assert!(screen.contains("Harness"));
    }

    #[test]
    fn narrow_agent_editor_keeps_long_model_cursor_visible() {
        let mut app = app();
        let agents = TeamAgents::resolve(&Config::default().team, &app.workspace);
        let mut editor = AgentEditor::new("coder", agents.roles["coder"].clone());
        editor.fields[0] = Editor::default();
        editor.fields[0].insert("beginning-middle-ending");
        editor.error = Some("model cannot be empty".into());
        app.dialog = Some(Dialog::EditAgent(editor));
        let mut terminal = Terminal::new(TestBackend::new(34, 12)).unwrap();
        let render = |terminal: &mut Terminal<TestBackend>, app: &mut App, expected: &str, cursor: &str| {
            terminal.draw(|frame| view::draw(frame, app)).unwrap();
            let buffer = terminal.backend().buffer();
            let screen = buffer.content.iter().map(|cell| cell.symbol()).collect::<String>();
            assert!(screen.contains(expected));
            assert!(screen.contains("model cannot be empty"));
            assert!(screen.contains("Tab then Enter to save"));
            assert!(screen.contains("Esc Cancel"));
            let row = buffer.content.chunks(34).find(|row| row.iter().map(|cell| cell.symbol()).collect::<String>().contains("Model")).unwrap();
            let selected = row.iter().find(|cell| cell.bg == ratatui::style::Color::Rgb(0x34, 0x2d, 0x4e)).unwrap();
            assert_eq!(selected.symbol(), cursor);
        };
        render(&mut terminal, &mut app, "ending", " ");
        if let Some(Dialog::EditAgent(editor)) = &mut app.dialog {
            editor.fields[0].handle(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        }
        render(&mut terminal, &mut app, "beginning", "b");
        if let Some(Dialog::EditAgent(editor)) = &mut app.dialog {
            for code in [KeyCode::Right, KeyCode::Char('X')] {
                editor.fields[0].handle(KeyEvent::new(code, KeyModifiers::NONE));
            }
        }
        render(&mut terminal, &mut app, "bXeginning", "e");
        if let Some(Dialog::EditAgent(editor)) = &mut app.dialog {
            editor.fields[0].handle(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
            editor.fields[0].handle(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        render(&mut terminal, &mut app, "ending", "g");
    }

    #[test]
    fn coordinator_modes_keep_the_draft_hidden_until_insert() {
        let mut app = app();
        let client = HubClient::new("/unused".into());
        let (commands, mut received) = mpsc::unbounded_channel();
        let (updates, _) = mpsc::unbounded_channel();
        let mut terminal = Terminal::new(TestBackend::new(34, 20)).unwrap();
        let render = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
            terminal.draw(|frame| view::draw(frame, app)).unwrap();
            terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect::<String>()
        };
        let press = |app: &mut App, code| app.key(KeyEvent::new(code, KeyModifiers::NONE), &client, &commands, &updates);
        let normal = render(&mut terminal, &mut app);
        assert!(normal.contains("NORMAL"));
        assert!(normal.contains("Press [i] to write a message"));
        assert!(!normal.contains('›'));

        assert!(press(&mut app, KeyCode::Char('i')));
        app.paste("draft in progress");
        assert!(render(&mut terminal, &mut app).contains("INSERT"));
        assert!(press(&mut app, KeyCode::Esc));
        assert!(!render(&mut terminal, &mut app).contains("draft in progress"));
        assert!(received.try_recv().is_err());
        assert!(press(&mut app, KeyCode::Char('i')));
        assert!(render(&mut terminal, &mut app).contains("draft in progress"));
        assert!(press(&mut app, KeyCode::Enter));
        assert!(matches!(received.try_recv(), Ok(UiCommand::Coordinator(text)) if text == "draft in progress"));
    }

    #[test]
    fn coordinator_aligns_sent_messages_and_leaves_room_above_the_composer() {
        for width in [34, 100] {
            let mut app = app();
            let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
            let rows = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
                terminal.draw(|frame| view::draw(frame, app)).unwrap();
                terminal.backend().buffer().content.chunks(width as usize)
                    .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                    .collect::<Vec<_>>()
            };
            for (source, label, body) in [
                (Source::User, "You", "My message"),
                (Source::Coordinator, "Coordinator", "The answer"),
            ] {
                app.push(Entry {
                    at: 0, source, label: label.into(), body: body.into(), worker: None, activity: None,
                });
            }
            let chat = rows(&mut terminal, &mut app);
            let column = |text| chat.iter().find_map(|row| row.find(text).map(|offset| row[..offset].chars().count())).unwrap();
            let frame_right = column("╮");
            assert!(column("You") > frame_right / 2);
            assert_eq!(column("You"), column("My message"));
            assert_eq!(column("The answer"), 4);
            let row = |text| chat.iter().position(|row| row.contains(text)).unwrap();
            let buffer = terminal.backend().buffer();
            let user_body = &buffer[(column("My message") as u16, row("My message") as u16)];
            let reply_body = &buffer[(column("The answer") as u16, row("The answer") as u16)];
            assert_ne!(user_body.bg, reply_body.bg);
            assert_eq!(buffer[(4, row("The answer") as u16 - 1)].bg, reply_body.bg);
            let user_edge = &buffer[(frame_right as u16 - 2, row("My message") as u16)];
            assert_eq!(user_edge.symbol(), "│");
            assert_eq!(user_edge.fg, ratatui::style::Color::Rgb(0x7d, 0xcf, 0xff));
            if width == 100 {
                assert!(column("Workspace") > frame_right);
            } else {
                assert!(!chat.iter().any(|row| row.contains("Workers (")));
                app.sidebar_focus = true;
                assert!(rows(&mut terminal, &mut app).iter().any(|row| row.contains("Workers (")));
                app.sidebar_focus = false;
            }

            app.entries.back_mut().unwrap().body = "Answer text  \n".repeat(30);
            app.drafting = true;
            app.paste("New draft");
            let chat = rows(&mut terminal, &mut app);
            let input = chat.iter().position(|row| row.contains("New draft")).unwrap();
            let inside_frame = |row: &str| row.chars().skip(1).take(frame_right - 1).collect::<String>();
            assert!(inside_frame(&chat[input - 1]).contains('─'));
            assert!(inside_frame(&chat[input - 2]).trim().is_empty());
            assert!(inside_frame(&chat[input - 3]).trim().is_empty());
            assert!(inside_frame(&chat[input - 4]).contains("Answer text"));
        }
    }

    #[test]
    fn coordinator_wraps_long_replies_and_advertises_the_full_message() {
        for width in [54, 120] {
            let mut app = app();
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            let render = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
                terminal.draw(|frame| view::draw(frame, app)).unwrap();
                terminal.backend().buffer().content.iter()
                    .map(|cell| cell.symbol()).collect::<String>()
            };
            app.push(Entry {
                at: 0,
                source: Source::User,
                label: "You".into(),
                body: "Earlier message\n".repeat(18),
                worker: None,
                activity: None,
            });
            app.push(Entry {
                at: 0,
                source: Source::Coordinator,
                label: "Coordinator".into(),
                body: format!("{}\n\nSecond paragraph\n\nThird paragraph\n\nFinal paragraph",
                    "A long reply should wrap in the Coordinator pane. ".repeat(3)),
                worker: None,
                activity: None,
            });
            let screen = render(&mut terminal, &mut app);
            assert!(screen.contains("Final paragraph"));
            assert_eq!(screen.matches("reply").count(), 3);

            let reply = app.entries.back_mut().unwrap();
            reply.body = format!("Beginning of reply\n\n{}End of reply", "More content\n\n".repeat(30));
            let screen = render(&mut terminal, &mut app);
            assert!(screen.contains("Beginning of reply"));
            assert!(screen.contains("Enter to read full message"));
            assert!(!screen.contains("End of reply"));

            let (updates, _) = mpsc::unbounded_channel();
            app.page_key(KeyCode::PageDown, &updates);
            assert!(app.event_scroll > 0);
            assert!(!render(&mut terminal, &mut app).contains("Beginning of reply"));
            app.page_key(KeyCode::PageUp, &updates);
            assert!(render(&mut terminal, &mut app).contains("Beginning of reply"));

            app.open_event(false);
            if let Some(Dialog::Detail { scroll, .. }) = &mut app.dialog {
                *scroll = 100;
            }
            assert!(render(&mut terminal, &mut app).contains("End of reply"));
        }
    }

    #[test]
    fn board_snapshot_emits_structured_activity_only_for_changes() {
        let mut app = app();
        let mut tasks = app.tasks.clone().unwrap();
        let mut created = Task::new("/project", 155, "New task", TaskStatus::Working);
        created.created_at = tasks[0].created_at + 1;
        tasks[0].blocked_by = vec![created.key.clone()];
        tasks.push(created);
        let refresh = |tasks| UiEvent::Workspace { coordinator: None, workers: Vec::new(), tasks: Some(tasks) };
        app.event(refresh(tasks.clone()));
        app.event(refresh(tasks.clone()));
        tasks[1].status = TaskStatus::Done;
        app.event(refresh(tasks.clone()));
        app.event(refresh(tasks));
        assert_eq!(app.entries.len(), 3);
        assert_eq!(app.entries[0].activity, Some(ChatActivity::Blocked));
        assert_eq!(app.entries[1].activity, Some(ChatActivity::TaskCreated));
        assert_eq!(app.entries[2].activity, Some(ChatActivity::TaskCompleted));
    }

    #[test]
    fn coordinator_can_reveal_and_copy_the_full_workspace_path() {
        let mut app = app();
        let path = "/project/路径名字/very-long-parent-folder/current-team";
        app.workspace = path.into();
        let mut terminal = Terminal::new(TestBackend::new(34, 20)).unwrap();
        terminal.draw(|frame| view::draw(frame, &mut app)).unwrap();
        let rendered: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains('…'));
        assert!(rendered.contains("current-team"));

        let client = HubClient::new("/unused".into());
        let (commands, _) = mpsc::unbounded_channel();
        let (updates, mut received) = mpsc::unbounded_channel();
        for code in [KeyCode::Char('p'), KeyCode::Char('y')] {
            assert!(app.key(KeyEvent::new(code, KeyModifiers::NONE), &client, &commands, &updates));
        }
        assert!(matches!(received.try_recv(), Ok(Update::Copy(text)) if text == path));
    }

    #[test]
    fn terminal_views_render_board_and_worker_on_wide_and_narrow_terminals() {
        for width in [54, 120] {
            let mut app = app();
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            let render = |terminal: &mut Terminal<TestBackend>, app: &mut App| {
                terminal.draw(|frame| view::draw(frame, app)).unwrap();
                terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
            };
            let dashboard = render(&mut terminal, &mut app);
            assert!(dashboard.contains("Coordinator"));
            assert!(dashboard.contains("Press [i] to write a message"));
            app.page(Page::Board);
            app.column = app
                .columns()
                .iter()
                .position(|column| *column == TaskStatus::Review)
                .unwrap();
            let board = render(&mut terminal, &mut app);
            assert!(board.contains("TEAM BOARD"));
            assert!(board.contains("JGT-154"));
            app.page(Page::Workers);
            app.worker_detail.result =
                Some("```json\n{\"decision\":\"approved\",\"findings\":[]}\n```".into());
            let worker = render(&mut terminal, &mut app);
            assert!(worker.contains("WORKER / reviewer"));
            assert!(worker.contains("Review findings"));
            assert!(worker.contains("approved"));
            app.page = Page::Settings;
            app.settings = Some(WorkspaceSettings {
                agents: TeamAgents::resolve(&Config::default().team, &app.workspace),
                selected: 1,
                wip_limit: 2,
                auto_merge_pr: true,
            });
            let settings = render(&mut terminal, &mut app);
            assert!(settings.contains("WORKSPACE SETTINGS"));
            assert!(settings.contains("Independent"));
            assert!(settings.contains("Auto-merge PR"));
            assert!(settings.contains("WIP limit  2"));
            assert!(settings.contains("spec-builder"));
        }
    }

    #[test]
    fn theme_names_match_desktop_styles() {
        for theme in ThemeName::ALL {
            let name = theme.to_possible_value().unwrap();
            assert_eq!(ThemeName::configured(name.get_name()), theme);
        }
    }
}
