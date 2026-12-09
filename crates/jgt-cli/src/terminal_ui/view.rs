use super::*;
use chrono::{Local, TimeZone};
use clap::ValueEnum;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span, Text},
    widgets::{Block, BorderType, Clear, List, ListItem, ListState, Paragraph, Wrap},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ThemeName {
    #[default]
    JgViolet,
    TokyoNight,
    Dracula,
    Default,
}

impl ThemeName {
    pub const ALL: [Self; 4] = [
        Self::JgViolet,
        Self::TokyoNight,
        Self::Dracula,
        Self::Default,
    ];

    pub fn configured(style: &str) -> Self {
        Self::from_str(style, true).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::JgViolet => "JG Violet",
            Self::TokyoNight => "Tokyo Night",
            Self::Dracula => "Dracula",
            Self::Default => "Default Dark",
        }
    }

    fn colors(self) -> Colors {
        let hex = match self {
            Self::JgViolet => [
                0x111319, 0x181821, 0x48405c, 0xe2e2eb, 0x9192a9, 0xc398f8, 0x34254f, 0x8cb1ff,
                0x78d9ed, 0x4edea3, 0xe0a63a, 0xffb4ab,
            ],
            Self::TokyoNight => [
                0x1c1d26, 0x222430, 0x414868, 0xc0caf5, 0x787c99, 0xbb9af7, 0x342d4e, 0x7aa2f7,
                0x7dcfff, 0x9ece6a, 0xe0af68, 0xf7768e,
            ],
            Self::Dracula => [
                0x282a36, 0x21222c, 0x6272a4, 0xf8f8f2, 0xa4accf, 0xbd93f9, 0x44475a, 0x8be9fd,
                0xff79c6, 0x50fa7b, 0xffb86c, 0xff5555,
            ],
            Self::Default => [
                0x16181d, 0x1d2129, 0x394457, 0xe6e8ee, 0x97a3b6, 0x84a7ff, 0x27395d, 0x87bcff,
                0x79d5db, 0x61cf90, 0xf2bf5e, 0xff827a,
            ],
        };
        let [
            background,
            panel,
            border,
            text,
            muted,
            accent,
            selection,
            worker,
            reviewer,
            success,
            warning,
            danger,
        ] = hex.map(|value| Color::Rgb((value >> 16) as u8, (value >> 8) as u8, value as u8));
        Colors {
            background,
            panel,
            border,
            text,
            muted,
            accent,
            selection,
            worker,
            reviewer,
            success,
            warning,
            danger,
        }
    }
}

#[derive(Clone, Copy)]
struct Colors {
    background: Color,
    panel: Color,
    border: Color,
    text: Color,
    muted: Color,
    accent: Color,
    selection: Color,
    worker: Color,
    reviewer: Color,
    success: Color,
    warning: Color,
    danger: Color,
}

impl Colors {
    fn block(self, title: impl Into<String>, active: bool) -> Block<'static> {
        let title = title.into();
        Block::bordered()
            .border_type(BorderType::Rounded)
            .title(Line::from(Span::styled(
                format!(" {title} "),
                Style::new().fg(self.accent).bold(),
            )))
            .border_style(Style::new().fg(if active { self.accent } else { self.border }))
            .style(Style::new().fg(self.text).bg(self.panel))
    }

    fn selected(self) -> Style {
        Style::new().fg(self.accent).bg(self.selection).bold()
    }
    fn muted(self, value: impl Into<String>) -> Span<'static> {
        Span::styled(value.into(), Style::new().fg(self.muted))
    }
    fn label(self, value: impl Into<String>, color: Color) -> Span<'static> {
        Span::styled(value.into(), Style::new().fg(color).bold())
    }
}

pub(super) fn time(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%H:%M").to_string())
        .unwrap_or_default()
}

fn elapsed(worker: &Session) -> String {
    let seconds = worker
        .run_secs
        .unwrap_or_else(|| {
            if worker.status.is_connected() {
                jgt_core::now_ms().saturating_sub(worker.created_at) / 1000
            } else {
                worker.updated_at.saturating_sub(worker.created_at) / 1000
            }
        })
        .max(0);
    format!("{}m{:02}s", seconds / 60, seconds % 60)
}

fn worker_state(worker: &Session, colors: Colors) -> (&'static str, Color) {
    if worker.status.is_connected() {
        ("● active", colors.warning)
    } else if worker.run_secs.is_some() {
        ("✓ finished", colors.success)
    } else {
        ("○ offline", colors.muted)
    }
}

fn status_color(status: TaskStatus, p: Colors) -> Color {
    match status {
        TaskStatus::Done => p.success,
        TaskStatus::Working | TaskStatus::Testing => p.warning,
        TaskStatus::Review => p.accent,
        TaskStatus::ToCommit | TaskStatus::ToPush | TaskStatus::ToOpenPr | TaskStatus::ToMerge => {
            p.reviewer
        }
        _ => p.worker,
    }
}

fn sanitized_lines(text: &str) -> Vec<Line<'static>> {
    text.lines().map(|line| Line::from(clean(line))).collect()
}

pub(super) fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let p = app.theme.colors();
    frame.render_widget(
        Block::default().style(Style::new().fg(p.text).bg(p.background)),
        area,
    );
    if area.width < 34 || area.height < 12 {
        frame.render_widget(Paragraph::new("Resize to at least 34 × 12. q quits."), area);
        return;
    }
    if app.page == Page::Coordinator {
        coordinator_view(frame, area, app, p);
        if let Some(dialog) = &mut app.dialog {
            draw_dialog(frame, area, dialog, p, &app.tasks, app.team_type);
        }
        return;
    }
    let [head, body, foot] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(area);
    header(frame, head, app, p);
    let main = if area.width >= 88 || app.sidebar_focus {
        let sidebar_width = if area.width < 88 {
            area.width.saturating_sub(22).min(30)
        } else {
            (area.width / 4).clamp(23, 34)
        };
        let [side, main] =
            Layout::horizontal([Constraint::Length(sidebar_width), Constraint::Min(0)])
                .spacing(1)
                .areas(body);
        sidebar(frame, side, app, p);
        main
    } else {
        body
    };
    let composer_size = if app.page == Page::Settings {
        0
    } else if app.drafting {
        5
    } else {
        3
    };
    let [content, composer] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(composer_size)]).areas(main);
    match app.page {
        Page::Coordinator => unreachable!(),
        Page::Workers => worker(frame, content, app, p),
        Page::Board if app.task_key.is_some() => task(frame, content, app, p),
        Page::Board => board(frame, content, app, p),
        Page::Ide => ide(frame, content, app, p),
        Page::Settings => settings(frame, content, app, p),
    }
    if composer_size > 0 {
        draw_composer(frame, composer, app, p);
    }
    footer(frame, foot, app, p);
    if let Some(dialog) = &mut app.dialog {
        draw_dialog(frame, area, dialog, p, &app.tasks, app.team_type);
    }
}

fn chat_width(area: Rect) -> Rect {
    let width = area.width.saturating_sub(2).min(112);
    Rect::new(area.x + (area.width - width) / 2, area.y, width, area.height)
}

fn coordinator_view(frame: &mut Frame, area: Rect, app: &mut App, p: Colors) {
    let narrow = chat_width(area).width < 46;
    let status = app.notice.as_deref().filter(|text| !text.is_empty()).map(clean)
        .or_else(|| (!app.filter.is_empty()).then(|| format!("Filter /{}", clean(&app.filter))));
    let [head, _, body, foot] = Layout::vertical([
        Constraint::Length(1), Constraint::Length(1), Constraint::Min(0),
        Constraint::Length(2 + u16::from(narrow) + u16::from(status.is_some())),
    ]).areas(area);

    let head = chat_width(head);
    let name = app.coordinator.title.as_deref().filter(|name| !name.trim().is_empty())
        .unwrap_or("Coordinator");
    let state = if app.connected {
        app.coordinator.status.to_string()
    } else if narrow {
        "offline".into()
    } else {
        "reconnecting".into()
    };
    let state_color = if !app.connected { p.warning } else if app.coordinator.status.is_connected() { p.success } else { p.muted };
    let state = format!("● {state}");
    let provider = match (narrow, app.coordinator.harness.label()) {
        (true, "Claude Code") => "Claude",
        (_, label) => label,
    };
    let provider = Line::from(p.muted(format!(" · {provider}")));
    let name = Line::from(p.label(clean(name), p.accent));
    let state_width = state.chars().count() as u16;
    let available = head.width.saturating_sub(state_width + provider.width() as u16 + 1);
    let [identity, provider_area, execution] = Layout::horizontal([
        Constraint::Length(available.min(name.width().min(u16::MAX as usize) as u16)),
        Constraint::Min(0), Constraint::Length(state_width),
    ]).areas(head);
    frame.render_widget(Paragraph::new(name), identity);
    frame.render_widget(Paragraph::new(provider), provider_area);
    frame.render_widget(Paragraph::new(Span::styled(state, Style::new().fg(state_color))), execution);

    let body = if app.sidebar_focus {
        let [nav, chat] = Layout::horizontal([
            Constraint::Length((body.width / 3).clamp(14, 30)), Constraint::Min(0),
        ]).spacing(1).areas(body);
        sidebar(frame, nav, app, p);
        chat
    } else { body };
    let body = chat_width(body);
    let empty_draft = Editor::default();
    let editor = app.draft().unwrap_or(&empty_draft);
    let draft_lines = app.drafting.then(|| editor_lines(editor, p));
    let composer_rows = draft_lines.as_ref().map_or(0, |lines| {
        Paragraph::new(lines.clone()).wrap(Wrap { trim: false })
            .line_count(body.width.saturating_sub(2)).clamp(1, 4) as u16
    });
    let [conversation, _, composer] = Layout::vertical([
        Constraint::Min(0), Constraint::Length(u16::from(app.drafting)),
        Constraint::Length(composer_rows),
    ]).areas(body);
    stream(frame, conversation, app, p);
    if let Some(lines) = draft_lines {
        let [prompt, input] = Layout::horizontal([Constraint::Length(2), Constraint::Min(0)]).areas(composer);
        frame.render_widget(Paragraph::new(p.label("›", p.success)), prompt);
        let editor = app.draft().unwrap_or(&empty_draft);
        let mut prefix: String = editor.text[..editor.cursor].iter().collect();
        prefix.push(' ');
        let wrap = Wrap { trim: false };
        let scroll = paragraph_height(&Paragraph::new(sanitized_lines(&prefix)).wrap(wrap), input) as u16;
        frame.render_widget(Paragraph::new(lines).wrap(wrap).scroll((scroll, 0)), input);
    }

    let foot = chat_width(foot);
    let (mode, mode_color, hint, keys) = if app.drafting {
        ("INSERT", p.success, "", "Enter Send   Alt+Enter New line   Esc Back")
    } else if app.sidebar_focus {
        ("NORMAL", p.accent, "Press i to write a message", "↑↓ Select   Enter Open   Tab Chat   ? Help")
    } else if app.event_overflow > 0 {
        ("NORMAL", p.accent, "Press i to write a message", "Enter to read full message   PgUp/PgDn Scroll   y Copy   o Links   ? Help")
    } else if foot.width < 51 {
        ("NORMAL", p.accent, "Press i to write a message", "↑↓ Select  y Copy  o Links  ? Help")
    } else {
        ("NORMAL", p.accent, "Press i to write a message", "↑↓ Select   Enter Open   y Copy   o Links   ? Help")
    };
    let mut footer = vec![Line::from(p.label(mode, mode_color))];
    if narrow {
        if app.drafting {
            footer.push(Line::from(p.muted("Enter Send   Esc Back")));
            footer.push(Line::from(p.muted("Alt+Enter New line")));
        } else {
            footer.push(Line::from(Span::raw(hint)));
            footer.push(Line::from(p.muted(if app.event_overflow > 0 && !app.sidebar_focus {
                "Enter to read full message"
            } else { keys })));
        }
    } else {
        if !hint.is_empty() {
            footer[0].spans.push(Span::raw(format!("  {hint}")));
        }
        footer.push(Line::from(p.muted(keys)));
    }
    if let Some(status) = status {
        footer.push(Line::from(p.muted(status)));
    }
    frame.render_widget(Paragraph::new(footer), foot);
}

fn header(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .style(Style::new().fg(p.text).bg(p.panel))
        .border_style(Style::new().fg(p.accent));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let active = app
        .workers
        .iter()
        .filter(|w| w.status.is_connected())
        .count();
    let status = if app.connected {
        "● connected"
    } else {
        "○ reconnecting"
    };
    let right = if area.width > 57 {
        format!("{status}   {active} working ")
    } else {
        let status = if app.connected {
            "● online"
        } else {
            "○ offline"
        };
        format!("{status} · {active} active ")
    };
    let color = if app.connected { p.success } else { p.warning };
    let [title, last] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(right.chars().count() as u16),
    ])
    .areas(inner);
    let workspace = app.workspace.file_name().map_or_else(
        || app.workspace.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let name = if area.width > 57 {
        " ◆ JG TEAM DEV "
    } else {
        " JG TEAM "
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            p.label(name, p.accent),
            p.muted("│ "),
            Span::raw(clean(&workspace)),
        ])),
        title,
    );
    frame.render_widget(Paragraph::new(p.label(right, color)).right_aligned(), last);
}

fn sidebar(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let [nav, worker_area] = Layout::vertical([
        Constraint::Length(Page::ALL.len() as u16 + 2),
        Constraint::Min(0),
    ])
    .areas(area);
    let items = Page::ALL.iter().enumerate().map(|(index, page)| {
        let selected =
            app.sidebar_focus && app.navigation == index || !app.sidebar_focus && app.page == *page;
        let marker = if selected { "›" } else { " " };
        let label = if *page == Page::Board {
            app.tasks
                .as_ref()
                .map_or_else(|| page.label().into(), |t| format!("Board ({})", t.len()))
        } else {
            page.label().into()
        };
        ListItem::new(format!(" {marker} {label} ")).style(if selected {
            p.selected()
        } else {
            Style::new().fg(p.text)
        })
    });
    frame.render_widget(
        List::new(items).block(p.block(
            "WORKSPACE",
            app.sidebar_focus && app.navigation < Page::ALL.len(),
        )),
        nav,
    );
    let workers = app.visible_workers();
    let block = p.block(
        format!("WORKERS ({})", workers.len()),
        app.sidebar_focus && app.navigation >= Page::ALL.len(),
    );
    if workers.is_empty() {
        frame.render_widget(
            Paragraph::new(p.muted(" No workers yet")).block(block),
            worker_area,
        );
        return;
    }
    let mut state = ListState::default();
    let selected = if app.sidebar_focus {
        app.navigation.checked_sub(Page::ALL.len())
    } else {
        workers
            .iter()
            .position(|w| Some(w.id.as_str()) == app.worker_id.as_deref())
    };
    state.select(selected.map(|i| i.min(workers.len() - 1)));
    let items = workers.iter().map(|worker| {
        let (status, color) = worker_state(worker, p);
        let role = worker.role.as_deref().unwrap_or("worker");
        let symbol = status.split(' ').next().unwrap_or("○");
        let detail = if worker_area.width >= 26 {
            format!(
                " {} {}",
                status.split(' ').nth(1).unwrap_or(""),
                elapsed(worker)
            )
        } else {
            format!(" {}", elapsed(worker))
        };
        ListItem::new(Line::from(vec![
            p.label(format!(" {symbol} "), color),
            Span::raw(clean(role)),
            p.muted(detail),
        ]))
    });
    frame.render_stateful_widget(
        List::new(items).block(block).highlight_style(p.selected()),
        worker_area,
        &mut state,
    );
}

fn entry_lines(entry: &Entry, selected: bool, p: Colors) -> Vec<Line<'static>> {
    let (label, color) = match entry.activity {
        Some(ChatActivity::TaskCreated) => ("Task created", p.success),
        Some(ChatActivity::Blocked) => ("Blocked", p.warning),
        Some(ChatActivity::Approval) => ("Approval requested", p.warning),
        Some(ChatActivity::Question) => ("Question", p.warning),
        Some(ChatActivity::Error) => ("Error", p.danger),
        None => {
            let color = match entry.source {
                Source::Coordinator => p.accent,
                Source::User | Source::Reviewer => p.reviewer,
                Source::Worker => p.worker,
                Source::System => p.muted,
            };
            (entry.label.as_str(), color)
        }
    };
    let author = Style::new().fg(color).bold();
    let author = if selected { author.bg(p.selection) } else { author };
    let mut lines = vec![Line::from(vec![
        Span::styled(clean(label), author),
        p.muted(format!("  {}", time(entry.at))),
    ])];
    if entry.activity.is_some() || entry.source == Source::System {
        lines.extend(sanitized_lines(&entry.body));
    } else {
        lines.extend(markdown::render(&entry.body, p.accent, p.reviewer, p.panel).lines);
    }
    lines
}

pub(super) fn message_links(text: &str) -> Vec<markdown::Link> {
    markdown::render(text, Color::Reset, Color::Reset, Color::Reset).links
}

fn stream(frame: &mut Frame, area: Rect, app: &mut App, p: Colors) {
    let events = app.visible_events();
    if events.is_empty() {
        if !app.filter.is_empty() {
            frame.render_widget(Paragraph::new(p.muted("No matching messages.")), area);
        }
        app.event_overflow = 0;
        return;
    }
    let selected = if app.event_follow {
        events.len() - 1
    } else {
        app.event_index.min(events.len() - 1)
    };
    let mut entries = Vec::new();
    let mut rows = 0;
    let mut selected_rows = 0;
    let wrap = Wrap { trim: false };
    for (index, entry) in events.iter().enumerate().take(selected + 1).rev() {
        let text = Text::from(entry_lines(entry, index == selected, p));
        let sent = entry.source == Source::User;
        let width = if sent {
            let limit = area.width - area.width / 5;
            text.width().min(limit as usize).max(1) as u16
        } else {
            area.width
        };
        let x = if sent { area.right() - width } else { area.x };
        let paragraph = Paragraph::new(text).wrap(wrap);
        let height = paragraph.line_count(width);
        if index == selected {
            selected_rows = height;
        }
        rows += height + usize::from(!entries.is_empty());
        entries.push((paragraph, x, width, height));
        if rows >= area.height as usize {
            break;
        }
    }
    app.event_overflow = selected_rows.saturating_sub(area.height as usize).min(u16::MAX as usize);
    app.event_scroll = app.event_scroll.min(app.event_overflow);
    let mut scroll = if app.event_overflow > 0 {
        app.event_scroll
    } else {
        rows.saturating_sub(area.height as usize).min(u16::MAX as usize)
    };
    let mut y = area.y;
    for (paragraph, x, width, height) in entries.into_iter().rev() {
        let hidden = scroll.min(height);
        scroll -= hidden;
        let visible = (height - hidden).min((area.bottom() - y) as usize) as u16;
        if visible > 0 {
            frame.render_widget(paragraph.scroll((hidden as u16, 0)), Rect::new(x, y, width, visible));
            y += visible;
        }
        if y == area.bottom() {
            break;
        }
        if scroll == 0 {
            y += 1;
        } else {
            scroll -= 1;
        }
    }
}

fn worker(frame: &mut Frame, area: Rect, app: &mut App, p: Colors) {
    let Some(worker) = app.worker() else {
        frame.render_widget(
            Paragraph::new(p.muted(" Select a worker in the sidebar."))
                .block(p.block("WORKER", true)),
            area,
        );
        return;
    };
    let block = p.block(
        format!("WORKER / {}", worker.role.as_deref().unwrap_or("worker")),
        !app.sidebar_focus,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let [metadata, tabs, content] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Length(2),
        Constraint::Min(0),
    ])
    .areas(inner);
    let detail = &app.worker_detail;
    let report = detail.report();
    let decision = report.as_ref().and_then(|r| r["decision"].as_str());
    let (state, color) = match report
        .as_ref()
        .and_then(|r| r["status"].as_str())
        .or(decision)
    {
        Some("approved") => ("✓ approved", p.success),
        Some("changes_requested" | "changes") => ("! changes requested", p.warning),
        Some("failed") => ("× failed", p.danger),
        Some("blocked") => ("! blocked", p.warning),
        _ => worker_state(worker, p),
    };
    let task_title = worker
        .title
        .as_deref()
        .unwrap_or_else(|| worker.role.as_deref().unwrap_or("Worker"));
    let worktree = worker.cwd.as_deref().and_then(|cwd| {
        std::path::Path::new(cwd)
            .strip_prefix(app.workspace.join(".team/worktrees"))
            .ok()?
            .iter()
            .next()?
            .to_str()
    });
    let task = app.tasks.iter().flatten().find(|task| {
        task.worktree
            .as_deref()
            .is_some_and(|name| Some(name) == worktree)
    });
    let task_label = task
        .map(|task| format!("{}   ", task.key))
        .unwrap_or_default();
    let round = task
        .and_then(|task| {
            task.review_history
                .iter()
                .find(|review| review.worker == worker.id)
        })
        .map(|review| format!("   Review round {}", review.round))
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![
                Span::raw(" "),
                p.label(task_label, p.accent),
                p.label(clean(task_title), p.text),
            ]),
            Line::from(vec![
                Span::raw(" "),
                p.label(state, color),
                p.muted(format!(
                    "   {}   {} {}{round}",
                    elapsed(worker),
                    worker.harness.label(),
                    worker.model.as_deref().unwrap_or("")
                )),
            ]),
        ]),
        metadata,
    );
    let tab_line = WorkerTab::ALL
        .iter()
        .enumerate()
        .map(|(i, tab)| {
            let label = format!(" {} {} ", i + 1, tab.label());
            Span::styled(
                label,
                if *tab == app.worker_tab {
                    p.selected()
                } else {
                    Style::new().fg(p.muted)
                },
            )
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(Line::from(tab_line)), tabs);
    match app.worker_tab {
        WorkerTab::Overview => {
            let mut lines = Vec::new();
            if let Some(summary) = report.as_ref().and_then(|r| r["summary"].as_str()) {
                lines.push(Line::from(p.label(" Summary", p.accent)));
                lines.extend(sanitized_lines(summary));
                lines.push(Line::default());
            }
            if let Some(report) = &report
                && (decision.is_some() || report["findings"].is_array())
            {
                lines.extend(findings(report, p));
            }
            for last in detail.messages.iter().rev().take(3).rev() {
                lines.push(Line::from(p.muted(format!(
                    " {} · {}",
                    time(last.created_at),
                    last.kind
                ))));
                lines.extend(sanitized_lines(&last.body).into_iter().take(2));
            }
            if lines.is_empty() {
                lines.push(Line::from(p.muted(" Waiting for worker output.")));
            }
            if let Some(path) = &detail.result_path {
                lines.push(Line::default());
                lines.push(Line::from(p.muted(format!(
                    " Result · {}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ))));
            }
            let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
            let offset = app.worker_scroll.min(paragraph_height(&paragraph, content));
            frame.render_widget(paragraph.scroll((offset as u16, 0)), content);
        }
        WorkerTab::Logs | WorkerTab::Result => {
            let text = if app.worker_tab == WorkerTab::Logs {
                detail
                    .log
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("No execution log available yet.")
            } else {
                detail
                    .full_result()
                    .unwrap_or("No completed result available yet.")
            };
            let paragraph = Paragraph::new(sanitized_lines(text)).wrap(Wrap { trim: false });
            let last = paragraph_height(&paragraph, content);
            let offset = if app.worker_tab == WorkerTab::Logs && app.follow_logs {
                last
            } else {
                app.worker_scroll.min(last)
            };
            app.worker_scroll = offset;
            frame.render_widget(paragraph.scroll((offset as u16, 0)), content);
        }
        WorkerTab::Files => file_list(
            frame,
            content,
            &detail.files.iter().collect::<Vec<_>>(),
            app.worker_file,
            p,
        ),
    }
}

fn findings(report: &serde_json::Value, p: Colors) -> Vec<Line<'static>> {
    let mut lines = vec![Line::from(p.label(" Review findings", p.accent))];
    let parsed = report["findings"].as_array();
    for (group, color) in [
        ("Critical", p.danger),
        ("High", p.warning),
        ("Other", p.muted),
    ] {
        let findings: Vec<_> = parsed
            .iter()
            .flat_map(|a| a.iter())
            .filter(|finding| {
                let severity = finding["severity"].as_str().unwrap_or("");
                let actual = if finding["critical"].as_bool() == Some(true)
                    || matches!(severity, "blocking" | "critical")
                {
                    "Critical"
                } else if severity == "high" {
                    "High"
                } else {
                    "Other"
                };
                actual == group
            })
            .collect();
        lines.push(Line::from(
            p.label(format!(" {group} · {}", findings.len()), color),
        ));
        for finding in findings {
            let location = finding["location"].as_str().unwrap_or("");
            let problem = finding["problem"].as_str().unwrap_or("");
            let action = finding["requiredAction"]
                .as_str()
                .or_else(|| finding["required_action"].as_str())
                .unwrap_or("");
            lines.push(Line::from(format!(
                "   {} · {}",
                clean(location),
                clean(problem)
            )));
            if !action.is_empty() {
                lines.push(Line::from(format!("   Fix · {}", clean(action))));
            }
        }
    }
    lines
}

fn board(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let block = p.block("TEAM BOARD", !app.sidebar_focus);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if app.tasks.is_none() {
        frame.render_widget(Paragraph::new(p.muted(" Loading Board…")), inner);
        return;
    }
    let columns = app.columns();
    let count = (inner.width as usize / 20).clamp(1, columns.len());
    let first = app
        .column
        .saturating_sub(count / 2)
        .min(columns.len() - count);
    let [main, hint] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
    let areas = Layout::horizontal(std::iter::repeat_n(
        Constraint::Ratio(1, count as u32),
        count,
    ))
    .spacing(1)
    .split(main);
    for (index, area) in areas.iter().enumerate() {
        let index = index + first;
        let status = columns[index];
        let cards = app.cards(status);
        let color = status_color(status, p);
        let block = p
            .block(
                format!("{} ({})", status.label(), cards.len()),
                index == app.column,
            )
            .title_style(Style::new().fg(color).bold());
        let items = cards.iter().map(|card| {
            let badge = if card.waiting.is_some() {
                " · waiting"
            } else if !card.blocked_by.is_empty() {
                " · blocked"
            } else if card.dependency_paused {
                " · paused"
            } else {
                ""
            };
            ListItem::new(vec![
                Line::from(p.label(format!(" {}{badge}", card.key), color)),
                Line::from(format!(" {}", clean(&card.title))),
                Line::default(),
            ])
        });
        let mut state = ListState::default();
        if index == app.column && !cards.is_empty() {
            state.select(Some(app.card.min(cards.len() - 1)));
        }
        frame.render_stateful_widget(
            List::new(items).block(block).highlight_style(p.selected()),
            *area,
            &mut state,
        );
    }
    if count < columns.len() {
        frame.render_widget(
            Paragraph::new(p.muted(format!(
                " ‹ Columns {}–{} of {} ›",
                first + 1,
                first + count,
                columns.len()
            ))),
            hint,
        );
    }
}

fn task(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let Some(task) = app.detail_task() else {
        frame.render_widget(
            Paragraph::new("Task unavailable. Esc returns to the Board.")
                .block(p.block("TASK", true)),
            area,
        );
        return;
    };
    let block = p.block(format!("{} · {}", task.key, clean(&task.title)), true);
    let inner = block.inner(area);
    let mut lines = vec![Line::from(vec![
        p.label(task.status.label(), status_color(task.status, p)),
        p.muted(format!(
            "   Priority {}   Review {}/{}",
            task.priority,
            task.review_rounds + 1,
            task.round_limit
        )),
    ])];
    if let Some(wait) = &task.waiting {
        lines.push(Line::from(
            p.label(format!("Waiting · {}", clean(&wait.reason)), p.warning),
        ));
    }
    if !task.blocked_by.is_empty() {
        lines.push(Line::from(p.label(
            format!("Blocked by · {}", task.blocked_by.join(", ")),
            p.danger,
        )));
    }
    if !task.depends_on.is_empty() {
        lines.push(Line::from(
            p.muted(format!("Prerequisites · {}", task.depends_on.join(", "))),
        ));
    }
    if let Some(pr) = &task.pr_url {
        lines.push(Line::from(p.muted(format!(
            "PR · {}  ·  CI {}",
            clean(pr),
            task.pipeline_status
        ))));
    }
    lines.push(Line::default());
    lines.extend(sanitized_lines(&task.description));
    if let Some(details) = &task.details {
        lines.push(Line::default());
        lines.extend(sanitized_lines(details));
    }
    if let Some(review) = &task.review_result {
        lines.push(Line::default());
        lines.push(Line::from(
            p.label(format!("Latest review · {}", review.decision), p.accent),
        ));
        if let Ok(review) = serde_json::to_value(review) {
            lines.extend(findings(&review, p));
        }
    }
    let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
    let offset = app.task_scroll.min(paragraph_height(&paragraph, inner));
    frame.render_widget(block, area);
    frame.render_widget(paragraph.scroll((offset as u16, 0)), inner);
}

fn ide(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let block = p.block("IDE · WORKSPACE CHANGES", !app.sidebar_focus);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    file_list(frame, inner, &app.visible_files(), app.file, p);
}

fn settings(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let Some(settings) = &app.settings else {
        return;
    };
    let block = p.block("WORKSPACE SETTINGS", !app.sidebar_focus);
    let [summary, roles] =
        Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(block.inner(area));
    frame.render_widget(block, area);
    let mode = match app.team_type {
        TeamType::Default => "Default",
        TeamType::Independent => "Independent",
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(vec![p.muted(" Team mode  "), p.label(mode, p.accent)]),
            Line::from(p.muted(format!(" WIP limit  {}", settings.wip_limit))),
        ]),
        summary,
    );
    let items = config::roles().filter_map(|role| {
        let agent = settings.agents.roles.get(role)?;
        let label = p.label(format!(" {role:<13}"), p.accent);
        let model = Span::raw(clean(&agent.model));
        let execution = p.muted(format!(
            "{} · {}",
            agent.harness.label(),
            clean(&agent.effort)
        ));
        Some(if roles.width >= 66 {
            ListItem::new(Line::from(vec![label, model, Span::raw("   "), execution]))
        } else {
            ListItem::new(vec![
                Line::from(label),
                Line::from(vec![Span::raw("   "), model, Span::raw(" · "), execution]),
            ])
        })
    });
    let mut state =
        ListState::default().with_selected((!app.sidebar_focus).then_some(settings.selected));
    frame.render_stateful_widget(
        List::new(items).highlight_style(p.selected()),
        roles,
        &mut state,
    );
}

fn file_list(
    frame: &mut Frame,
    area: Rect,
    files: &[&data::ChangedFile],
    selected: usize,
    p: Colors,
) {
    if files.is_empty() {
        frame.render_widget(
            Paragraph::new(p.muted(" No changed files available.")),
            area,
        );
        return;
    }
    let items = files.iter().map(|file| {
        ListItem::new(Line::from(vec![
            p.label(format!(" {:<9}", file.status), p.worker),
            Span::raw(clean(&file.path)),
        ]))
    });
    let mut state = ListState::default().with_selected(Some(selected.min(files.len() - 1)));
    frame.render_stateful_widget(
        List::new(items).highlight_style(p.selected()),
        area,
        &mut state,
    );
}

fn editor_lines(editor: &Editor, p: Colors) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = Vec::new();
    for (at, ch) in editor.text.iter().copied().chain([' ']).enumerate() {
        if ch == '\n' {
            if at == editor.cursor {
                spans.push(Span::styled(" ", p.selected()));
            }
            lines.push(Line::from(std::mem::take(&mut spans)));
        } else {
            spans.push(Span::styled(
                ch.to_string(),
                if at == editor.cursor {
                    p.selected()
                } else {
                    Style::new().fg(p.text)
                },
            ));
        }
    }
    lines.push(Line::from(spans));
    lines
}

fn draw_composer(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let target = if app.drafting {
        app.draft_target.as_ref()
    } else if app.page == Page::Workers {
        app.worker()
    } else {
        None
    };
    let target = target
        .map(|w| clean(w.role.as_deref().unwrap_or("worker")))
        .unwrap_or_else(|| "Coordinator".into());
    let block = p.block(format!("Message · {target}"), app.drafting);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if let Some(editor) = app
        .draft()
        .filter(|editor| app.drafting || !editor.text.is_empty())
    {
        let lines = if app.drafting {
            editor_lines(editor, p)
        } else {
            sanitized_lines(&editor.value())
        };
        let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
        let scroll = paragraph_height(&paragraph, inner) as u16;
        frame.render_widget(paragraph.scroll((scroll, 0)), inner);
    } else {
        frame.render_widget(Paragraph::new(p.muted(" ›  i to compose")), inner);
    }
}

fn footer(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let help = if app.drafting {
        "Enter Send   Alt+Enter New line   Esc Navigate"
    } else if app.sidebar_focus {
        "↑↓ Select   Enter Open   Tab Content   Ctrl+P Commands   ? Help   q Quit"
    } else {
        match app.page {
            Page::Board if app.task_key.is_some() => "↑↓ Scroll   m Move task   Esc Board   ? Help",
            Page::Board => {
                "h/l Columns   j/k Cards   Enter Open   n New   m Move   / Search   ? Help   q Quit"
            }
            Page::Workers if app.worker_tab == WorkerTab::Logs && app.follow_logs => {
                "1–4 Tabs   [/] Worker   f Pause following   i Message   ? Help   q Quit"
            }
            Page::Workers if app.worker_tab == WorkerTab::Logs => {
                "1–4 Tabs   [/] Worker   f Follow live   i Message   ? Help   q Quit"
            }
            Page::Workers => "1–4 Tabs   [/] Worker   v Result   i Message   ? Help   q Quit",
            Page::Ide => "↑↓ Files   Enter Diff   / Search   c Coordinator   ? Help   q Quit",
            Page::Settings => "↑↓ Select role   Enter Edit   Esc Back",
            Page::Coordinator => {
                "i Message   ↑↓ Select   Enter Open   y Copy   v Result   ? Help   q Quit"
            }
        }
    };
    let filter = (!app.filter.is_empty()).then(|| format!("  /{}", clean(&app.filter)));
    let second = app
        .notice
        .as_deref()
        .map(clean)
        .or(filter)
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(p.label(format!(" {help}"), p.accent)),
            Line::from(p.muted(format!(" {second}"))),
        ])
        .style(Style::new().bg(p.background)),
        area,
    );
}

fn paragraph_height(paragraph: &Paragraph<'_>, area: Rect) -> usize {
    paragraph
        .line_count(area.width)
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize)
}

fn draw_dialog(
    frame: &mut Frame,
    area: Rect,
    dialog: &mut Dialog,
    p: Colors,
    tasks: &Option<Vec<Task>>,
    mode: TeamType,
) {
    let title = match dialog {
        Dialog::Help => "KEYBOARD SHORTCUTS".into(),
        Dialog::Search(_) => "SEARCH".into(),
        Dialog::Palette { .. } => "COMMAND PALETTE".into(),
        Dialog::NewTask(_) => "NEW BACKLOG TASK".into(),
        Dialog::EditAgent(agent) => format!("EDIT {}", agent.role),
        Dialog::MoveTask { key, .. } => format!("MOVE {key}"),
        Dialog::Links { .. } => "MESSAGE LINKS".into(),
        Dialog::Detail { title, .. } => clean(title),
    };
    let height = match dialog {
        Dialog::Search(_) => 5,
        Dialog::Palette { .. } => 17,
        Dialog::NewTask(_) => 10,
        Dialog::EditAgent(_) => 12,
        Dialog::MoveTask { .. } => 15,
        Dialog::Help => 16,
        Dialog::Links { links, .. } => links.len().min(12) as u16 + 2,
        Dialog::Detail { .. } => area.height.saturating_sub(6),
    }
    .min(area.height.saturating_sub(2));
    let width = area
        .width
        .saturating_sub(4)
        .min(if matches!(dialog, Dialog::Detail { .. }) {
            114
        } else {
            76
        });
    let dialog_area = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, dialog_area);
    let mut block = p.block(title, true);
    if matches!(dialog, Dialog::Detail { .. }) {
        block = block.title_bottom(Line::from(p.muted(" y Copy · Esc Close ")));
    } else if matches!(dialog, Dialog::Links { .. }) {
        block = block.title_bottom(Line::from(p.muted(" Enter Open · Esc Close ")));
    }
    let inner = block.inner(dialog_area);
    frame.render_widget(block, dialog_area);
    match dialog {
        Dialog::Links { links, selected } => {
            let mut state = ListState::default().with_selected(Some(*selected));
            let items = links.iter().map(|link| ListItem::new(link.label.as_str()));
            frame.render_stateful_widget(List::new(items).highlight_style(p.selected()), inner, &mut state);
        }
        Dialog::Detail { text, scroll, .. } => {
            let paragraph = Paragraph::new(sanitized_lines(text)).wrap(Wrap { trim: false });
            *scroll = (*scroll).min(paragraph_height(&paragraph, inner));
            frame.render_widget(paragraph.scroll((*scroll as u16, 0)), inner);
        }
        Dialog::Help => frame.render_widget(Paragraph::new(sanitized_lines(
            " Tab                     Switch panel\n j/k or ↑/↓              Select or scroll\n h/l or ←/→              Columns or worker tabs\n Enter / o               Open selection / show links\n y                       Copy selected message or open detail\n i / Esc                 Compose / return\n Enter / Alt+Enter       Send / insert new line\n b / e / c / w           Board / IDE / Coordinator / Workers\n s                       Settings\n 1–4 / [ and ]           Worker tabs / previous and next worker\n v / f                   Full result / follow logs\n / / Ctrl+P              Search / commands and themes\n n / m                   Create or move a task on the Board\n q / Ctrl+D              Detach")).wrap(Wrap { trim: false }), inner),
        Dialog::EditAgent(agent) => edit_agent(frame, inner, agent, p),
        Dialog::Search(editor) | Dialog::NewTask(editor) => {
            let mut lines = editor_lines(editor, p);
            lines.insert(0, Line::from(p.muted(if matches!(dialog, Dialog::Search(_)) {
                " Enter to apply · Esc to cancel"
            } else { " Title on the first line · Alt+Enter for description · Enter to create" })));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
        }
        Dialog::Palette { query, selected } => {
            let [search, options] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);
            frame.render_widget(Paragraph::new(editor_lines(query, p)), search);
            let actions = palette(query);
            let mut state = ListState::default().with_selected(Some(*selected));
            frame.render_stateful_widget(List::new(actions.into_iter().map(|action| ListItem::new(format!(" {}", action.label()))))
                .highlight_style(p.selected()).highlight_symbol("›"), options, &mut state);
        }
        Dialog::MoveTask { column, .. } => {
            let columns = TaskStatus::ALL.iter().copied().filter(|status| {
                mode != TeamType::Independent || !matches!(status, TaskStatus::Testing | TaskStatus::ToCommit | TaskStatus::ToPush | TaskStatus::ToOpenPr)
                    || tasks.as_ref().is_some_and(|tasks| tasks.iter().any(|task| task.status == *status))
            });
            let mut state = ListState::default().with_selected(Some(*column));
            frame.render_stateful_widget(List::new(columns.map(|status| ListItem::new(format!(" {}", status.label()))))
                .highlight_style(p.selected()).highlight_symbol("›"), inner, &mut state);
        }
    }
}

fn edit_agent(frame: &mut Frame, area: Rect, agent: &AgentEditor, p: Colors) {
    let mut lines: Vec<_> = AgentEditor::LABELS
        .into_iter()
        .zip(&agent.fields)
        .enumerate()
        .map(|(index, (label, editor))| {
            let active = index == agent.field;
            let name = format!(" {} {label:<8}", if active { "›" } else { " " });
            let value = if active {
                editor_lines(editor, p)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
                    .spans
            } else {
                vec![Span::raw(clean(&editor.value()))]
            };
            let mut spans = vec![p.label(name, if active { p.accent } else { p.muted })];
            spans.extend(value);
            Line::from(spans)
        })
        .collect();
    lines.push(Line::default());
    if let Some(error) = &agent.error {
        lines.push(Line::from(p.label(clean(error), p.danger)));
    }
    lines.push(Line::from(p.muted(" Tab Field · Ctrl+U Clear")));
    lines.push(Line::from(p.muted(" Enter Save · Esc Cancel")));
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}
