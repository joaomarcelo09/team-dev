mod coordinator;

use super::*;
use chrono::{Local, TimeZone};
use clap::ValueEnum;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Margin, Rect},
    style::{Color, Style},
    text::{Line, Span},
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
        coordinator::draw(frame, area, app, p);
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
    let (main, side) = workspace_panels(body, app.sidebar_focus);
    if let Some(side) = side {
        sidebar(frame, side, app, p);
    }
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

fn workspace_panels(area: Rect, focused: bool) -> (Rect, Option<Rect>) {
    let width = if area.width >= 96 {
        area.width.saturating_sub(2) / 5
    } else if focused {
        (area.width / 3).clamp(14, 24)
    } else {
        return (area, None);
    };
    let [main, sidebar] = Layout::horizontal([Constraint::Min(0), Constraint::Length(width)])
        .spacing(if area.width >= 96 { 2 } else { 1 })
        .areas(area);
    (main, Some(sidebar))
}

fn tint(base: Color, accent: Color, percent: u16) -> Color {
    match (base, accent) {
        (Color::Rgb(r, g, b), Color::Rgb(ar, ag, ab)) => {
            let mix = |base: u8, accent: u8| {
                ((u16::from(base) * (100 - percent) + u16::from(accent) * percent) / 100) as u8
            };
            Color::Rgb(mix(r, ar), mix(g, ag), mix(b, ab))
        }
        _ => base,
    }
}

fn divider(frame: &mut Frame, area: Rect, p: Colors) {
    frame.render_widget(
        Paragraph::new(Span::styled("─".repeat(area.width as usize), Style::new().fg(p.border))),
        area,
    );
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
    let background = tint(p.background, Color::Rgb(0, 0, 0), 12);
    frame.render_widget(Block::default().style(Style::new().bg(background)), area);
    let inner = area.inner(Margin { horizontal: 1, vertical: 0 });
    let compact_workers = inner.height < 10
        && app.sidebar_focus && app.navigation >= Page::ALL.len();
    let nav_rows = if compact_workers { 0 } else { Page::ALL.len() as u16 };
    let [title, nav, rule, workers_title, worker_area] = Layout::vertical([
        Constraint::Length(u16::from(!compact_workers)),
        Constraint::Length(nav_rows),
        Constraint::Length(u16::from(!compact_workers)),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);
    if !compact_workers {
        frame.render_widget(Paragraph::new(p.muted("Workspace")), title);
        let items = Page::ALL.iter().enumerate().map(|(index, page)| {
            let selected = if app.sidebar_focus { app.navigation == index } else { app.page == *page };
            let label = if *page == Page::Board {
                app.tasks.as_ref().map_or_else(|| page.label().into(), |tasks| format!("Board ({})", tasks.len()))
            } else {
                page.label().into()
            };
            let accent = if selected { p.label("▏", p.accent) } else { Span::raw(" ") };
            let title = if selected { p.label(label, p.text) } else { Span::raw(label) };
            let item = ListItem::new(Line::from(vec![accent, Span::raw(" "), title]));
            if selected { item.style(Style::new().bg(p.selection)) } else { item }
        });
        frame.render_widget(List::new(items), nav);
        divider(frame, rule, p);
    }

    let workers = app.visible_workers();
    frame.render_widget(Paragraph::new(p.muted(format!("Workers ({})", workers.len()))), workers_title);
    if workers.is_empty() {
        frame.render_widget(Paragraph::new(p.muted("  No workers yet")), worker_area);
        return;
    }
    let selected = if app.sidebar_focus {
        app.navigation.checked_sub(Page::ALL.len())
    } else {
        workers.iter().position(|w| Some(w.id.as_str()) == app.worker_id.as_deref())
    };
    let mut state = ListState::default().with_selected(selected.map(|index| index.min(workers.len() - 1)));
    let items = workers.iter().map(|worker| {
        let (status, color) = worker_state(worker, p);
        let symbol = status.split_once(' ').map_or("○", |(symbol, _)| symbol);
        let role = clean(worker.role.as_deref().unwrap_or("worker"));
        let duration = elapsed(worker);
        let role_width = Span::raw(role.as_str()).width();
        let detail_width = Span::raw(duration.as_str()).width();
        let width = worker_area.width as usize;
        let mut spans = vec![p.label(format!(" {symbol} "), color), Span::raw(role)];
        if width >= role_width + detail_width + 4 {
            let gap = width - role_width - detail_width - 3;
            spans.push(p.muted(format!("{:gap$}{duration}", "")));
        }
        ListItem::new(Line::from(spans))
    });
    frame.render_stateful_widget(
        List::new(items).highlight_style(Style::new().bg(p.selection)),
        worker_area,
        &mut state,
    );
}

pub(super) fn message_links(text: &str) -> Vec<markdown::Link> {
    markdown::render(text, Color::Reset, Color::Reset, Color::Reset).links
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
    let title = match app.tasks.as_deref().and_then(|tasks| tasks.first().map(|t| (tasks, t))) {
        Some((tasks, task)) => format!("TEAM BOARD · {}", jgt_core::insights::Insights::from_tasks(&task.workspace, tasks).summary()),
        None => "TEAM BOARD".to_string(),
    };
    let block = p.block(title, !app.sidebar_focus);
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
                Line::from(p.label(format!(" {}{badge}", card.card_label()), color)),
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
    let block = p.block(format!("{} · {}", task.card_label(), clean(&task.title)), true);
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
    frame.render_widget(
        Paragraph::new(vec![
            Line::from(p.muted(" Independent workspace")),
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
    }).chain(std::iter::once(ListItem::new(Line::from(vec![
        p.label(" Auto-merge PR  ", p.accent),
        Span::raw(if settings.auto_merge_pr { "On" } else { "Off" }),
    ]))));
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
            Page::Settings => "↑↓ Select   Enter Edit/Toggle   Esc Back",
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
        Dialog::EditAgent(agent) if agent.picker.is_some() => 20,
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
            " Tab                     Switch panel\n j/k or ↑/↓              Select or scroll\n h/l or ←/→              Columns or worker tabs\n Enter / o / p           Open selection / links / workspace path\n y                       Copy selected message or open detail\n i / Esc                 Compose / return\n Enter / Alt+Enter       Send / insert new line\n b / e / c / w           Board / IDE / Coordinator / Workers\n s                       Settings\n 1–4 / [ and ]           Worker tabs / previous and next worker\n v / f                   Full result / follow logs\n / / Ctrl+P              Search / commands and themes\n n / m                   Create or move a task on the Board\n q / Ctrl+D              Detach")).wrap(Wrap { trim: false }), inner),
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
    if let Some(picker) = &agent.picker {
        let [heading, options, footer] = Layout::vertical([
            Constraint::Length(1), Constraint::Min(0), Constraint::Length(2),
        ]).areas(area);
        frame.render_widget(Paragraph::new(clean(&format!(" {} · {}", agent.role, picker.harness.as_str()))), heading);
        match &picker.result {
            None => frame.render_widget(Paragraph::new(" Loading models…"), options),
            Some(Err(error)) => {
                let guidance = Paragraph::new(" Esc to enter a model manually.").wrap(Wrap { trim: false });
                let guidance_height = (guidance.line_count(options.width) as u16).min(options.height);
                let [error_area, guidance_area] = Layout::vertical([
                    Constraint::Min(0), Constraint::Length(guidance_height),
                ]).areas(options);
                frame.render_widget(Paragraph::new(format!(" Could not load models: {}", clean(error))).wrap(Wrap { trim: false }), error_area);
                frame.render_widget(guidance, guidance_area);
            }
            Some(Ok(models)) if models.is_empty() => frame.render_widget(Paragraph::new(" No models found. Esc to enter a model manually.").wrap(Wrap { trim: false }), options),
            Some(Ok(models)) => {
                let selected = models.get(picker.selected).map(|model| clean(model)).unwrap_or_default();
                let detail = Paragraph::new(format!(" › {selected}")).style(p.selected()).wrap(Wrap { trim: false });
                let detail_height = (detail.line_count(options.width) as u16).min(options.height.saturating_sub(1));
                let [list, detail_area] = Layout::vertical([
                    Constraint::Min(0), Constraint::Length(detail_height),
                ]).areas(options);
                let mut state = ListState::default().with_selected(Some(picker.selected));
                let items = models.iter().map(|model| ListItem::new(format!(" {}", clean(model))));
                frame.render_stateful_widget(List::new(items).highlight_style(p.selected()).highlight_symbol("›"), list, &mut state);
                let scroll = paragraph_height(&detail, detail_area) as u16;
                frame.render_widget(detail.scroll((scroll, 0)), detail_area);
            }
        }
        frame.render_widget(Paragraph::new(p.muted(" ↑↓ Select · Enter Choose · Esc Back")).wrap(Wrap { trim: false }), footer);
        return;
    }
    let lines: Vec<_> = AgentEditor::LABELS
        .into_iter()
        .zip(&agent.fields)
        .enumerate()
        .map(|(index, (label, editor))| {
            let active = index == agent.field;
            let name = format!(" {} {label:<8}", if active { "›" } else { " " });
            let value = if active {
                let spans = editor_lines(editor, p)
                    .into_iter()
                    .next()
                    .unwrap_or_default()
                    .spans;
                let width = (area.width as usize).saturating_sub(Span::raw(name.clone()).width());
                let mut cursor_width: usize = spans.iter().take(editor.cursor + 1).map(Span::width).sum();
                let mut start = 0;
                while cursor_width > width && start < editor.cursor && start < spans.len() {
                    cursor_width = cursor_width.saturating_sub(spans[start].width());
                    start += 1;
                }
                spans.into_iter().skip(start).collect()
            } else {
                vec![Span::raw(clean(&editor.value()))]
            };
            let mut spans = vec![p.label(name, if active { p.accent } else { p.muted })];
            spans.extend(value);
            Line::from(spans)
        })
        .collect();
    let error_height = agent.error.as_ref().map(|message| {
        Paragraph::new(clean(message)).wrap(Wrap { trim: false }).line_count(area.width)
            .min(area.height.saturating_sub(4) as usize) as u16
    }).unwrap_or(0);
    let fields_height = area.height.saturating_sub(3 + error_height).min(3);
    let [fields, capability, error, instruction_area] = Layout::vertical([
        Constraint::Length(fields_height), Constraint::Min(0), Constraint::Length(error_height), Constraint::Length(3),
    ]).areas(area);
    let field_scroll = (agent.field + 1).saturating_sub(fields_height as usize) as u16;
    frame.render_widget(Paragraph::new(lines).scroll((field_scroll, 0)), fields);
    if agent.role != jgt_core::COORDINATOR && let Ok(harness) = agent.fields[1].value().trim().parse() {
        frame.render_widget(Paragraph::new(p.muted(jgt_core::harness::capability_summary(harness))).wrap(Wrap { trim: false }), capability);
    }
    if let Some(message) = &agent.error {
        frame.render_widget(Paragraph::new(p.label(clean(message), p.danger)).wrap(Wrap { trim: false }), error);
    }
    let instructions = if agent.field == 0 {
        vec![" Enter Models · Tab Field", " Tab then Enter to save", " Ctrl+U Clear · Esc Cancel"]
    } else {
        vec![" Enter Save · Tab Field", " Ctrl+U Clear · Esc Cancel"]
    };
    frame.render_widget(Paragraph::new(instructions.into_iter().map(|line| Line::from(p.muted(line))).collect::<Vec<_>>()), instruction_area);
}
