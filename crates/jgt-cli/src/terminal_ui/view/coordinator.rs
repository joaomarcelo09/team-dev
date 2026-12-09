use super::*;
use ratatui::{text::Text, widgets::Borders};

pub(super) fn draw(frame: &mut Frame, area: Rect, app: &mut App, p: Colors) {
    let status = app
        .notice
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(clean)
        .or_else(|| (!app.filter.is_empty()).then(|| format!("Filter /{}", clean(&app.filter))));
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Min(0),
        Constraint::Length(1 + u16::from(status.is_some())),
    ])
    .areas(area);
    draw_header(
        frame,
        header.inner(Margin {
            horizontal: 1,
            vertical: 0,
        }),
        app,
        p,
    );

    let (main, side) = workspace_panels(body, app.sidebar_focus);
    let border = tint(p.accent, p.background, 32);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border));
    let inner = block.inner(main).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    frame.render_widget(block, main);
    if let Some(side) = side {
        sidebar(frame, side, app, p);
    }

    let width = inner.width.min(112);
    let inner = Rect::new(
        inner.x + (inner.width - width) / 2,
        inner.y,
        width,
        inner.height,
    );
    let empty_draft = Editor::default();
    let editor = app.draft().unwrap_or(&empty_draft);
    let wrap = Wrap { trim: false };
    let draft = app
        .drafting
        .then(|| Paragraph::new(editor_lines(editor, p)).wrap(wrap));
    let composer_height = draft.as_ref().map_or_else(
        || if inner.width < 36 { 2 } else { 1 },
        |draft| {
            let limit = inner.height.saturating_sub(4).clamp(1, 6) as usize;
            draft
                .line_count(inner.width.saturating_sub(9))
                .clamp(1, limit) as u16
        },
    );
    let [conversation, _, rule, composer] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(2),
        Constraint::Length(1),
        Constraint::Length(composer_height),
    ])
    .areas(inner);
    stream(frame, conversation, app, p);
    divider(frame, rule, p);
    if let Some(draft) = draft {
        let [mode, input] =
            Layout::horizontal([Constraint::Length(9), Constraint::Min(0)]).areas(composer);
        frame.render_widget(Paragraph::new(p.label("INSERT ›", p.success)), mode);
        let editor = app.draft().unwrap_or(&empty_draft);
        let mut prefix: String = editor.text[..editor.cursor].iter().collect();
        prefix.push(' ');
        let scroll = paragraph_height(&Paragraph::new(sanitized_lines(&prefix)).wrap(wrap), input);
        frame.render_widget(draft.scroll((scroll as u16, 0)), input);
    } else {
        let mode = p.label("NORMAL", p.accent);
        let hint = [
            Span::raw("Press "),
            Span::styled("[i]", p.selected()),
            Span::raw(" to write a message"),
        ];
        let lines = if composer_height == 1 {
            vec![Line::from(
                [mode, Span::raw("  ")]
                    .into_iter()
                    .chain(hint)
                    .collect::<Vec<_>>(),
            )]
        } else {
            vec![Line::from(mode), Line::from(hint.to_vec())]
        };
        frame.render_widget(Paragraph::new(lines), composer);
    }
    draw_footer(
        frame,
        footer.inner(Margin {
            horizontal: 1,
            vertical: 0,
        }),
        app,
        status,
        p,
    );
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App, p: Colors) {
    let [identity, path_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(area);
    let narrow = identity.width < 44;
    let label = if app.connected {
        app.coordinator.status.to_string()
    } else if narrow {
        "offline".into()
    } else {
        "reconnecting".into()
    };
    let color = if !app.connected {
        p.warning
    } else if app.coordinator.status.is_connected() {
        p.success
    } else {
        p.muted
    };
    let state = Line::from(Span::styled(format!("● {label}"), Style::new().fg(color)));
    let state_width = state.width() as u16;
    let [left, right] = Layout::horizontal([Constraint::Min(0), Constraint::Length(state_width)])
        .spacing(1)
        .areas(identity);
    let provider = match (narrow, app.coordinator.harness.label()) {
        (true, "Claude Code") => "Claude",
        (_, provider) => provider,
    };
    let name = app
        .coordinator
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Coordinator");
    let team = app
        .workspace
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Workspace");
    let budget = (left.width as usize).saturating_sub(Span::raw(provider).width() + 6);
    let name = shorten(&clean(name), budget.saturating_sub(1), false);
    let team = shorten(
        &clean(team),
        budget.saturating_sub(Span::raw(name.as_str()).width()),
        false,
    );
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            p.label(name, p.accent),
            p.muted(" · "),
            Span::raw(team),
            p.muted(format!(" · {provider}")),
        ])),
        left,
    );
    frame.render_widget(Paragraph::new(state), right);

    let path = clean(&app.workspace.to_string_lossy());
    frame.render_widget(
        Paragraph::new(p.muted(shorten(&path, path_area.width as usize, true))),
        path_area,
    );
}

fn shorten(text: &str, width: usize, keep_tail: bool) -> String {
    if Span::raw(text).width() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let budget = width - 1;
    if keep_tail {
        let start = text
            .char_indices()
            .rev()
            .take_while(|(start, _)| Span::raw(&text[*start..]).width() <= budget)
            .last()
            .map_or(text.len(), |(index, _)| index);
        format!("…{}", &text[start..])
    } else {
        let end = text
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|end| Span::raw(&text[..*end]).width() <= budget)
            .last()
            .unwrap_or(0);
        format!("{}…", &text[..end])
    }
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App, status: Option<String>, p: Colors) {
    let narrow = area.width < 54;
    let keys = if app.drafting {
        if narrow {
            "↵ Send  Alt+↵ Line  Esc Back"
        } else {
            "Enter Send   Alt+Enter New line   Esc Back"
        }
    } else if app.sidebar_focus {
        "↑↓ Select   ↵ Open   Tab Chat"
    } else if app.event_overflow > 0 {
        if narrow {
            "Enter to read full message"
        } else {
            "Enter to read full message   PgUp/PgDn Scroll   y Copy   o Links   ? Help"
        }
    } else if narrow {
        "↑↓ Select  y Copy  p Path  Tab  ?"
    } else {
        "↑↓ Select   ↵ Open   y Copy   o Links   p Path   Tab Sidebar   ? Help"
    };
    let mut lines = vec![Line::from(p.muted(keys))];
    if let Some(status) = status {
        lines.push(Line::from(p.muted(shorten(
            &status,
            area.width as usize,
            false,
        ))));
    }
    frame.render_widget(Paragraph::new(lines), area);
}

struct ChatMessage {
    paragraph: Paragraph<'static>,
    x: u16,
    width: u16,
    height: usize,
    horizontal_pad: u16,
    vertical_pad: usize,
    background: Color,
    accent: Option<(Borders, Color)>,
    mark_author: bool,
}

impl ChatMessage {
    fn new(entry: &Entry, selected: bool, area: Rect, p: Colors) -> Self {
        let event = match entry.activity {
            Some(ChatActivity::TaskCreated) => Some(("Task created", p.success)),
            Some(ChatActivity::TaskCompleted) => Some(("Task completed", p.success)),
            Some(ChatActivity::Blocked) => Some(("Blocked", p.warning)),
            Some(ChatActivity::Approval) => Some(("Approval requested", p.warning)),
            Some(ChatActivity::Question) => Some(("Question", p.warning)),
            Some(ChatActivity::Error) => Some(("Error", p.danger)),
            None => None,
        };
        let sent = entry.source == Source::User;
        let plain = event.is_some() || entry.source == Source::System;
        let (label, color) = event.unwrap_or_else(|| {
            (
                entry.label.as_str(),
                match entry.source {
                    Source::Coordinator => p.accent,
                    Source::User | Source::Reviewer => p.reviewer,
                    Source::Worker => p.worker,
                    Source::System => p.muted,
                },
            )
        });
        let mut lines = vec![Line::from(vec![
            p.label(clean(label), color),
            p.muted(format!("  {}", time(entry.at))),
        ])];
        if plain {
            lines.extend(sanitized_lines(&entry.body));
        } else {
            let code_background = tint(p.panel, p.border, 28);
            lines
                .extend(markdown::render(&entry.body, p.accent, p.reviewer, code_background).lines);
        }
        let text = Text::from(lines);
        let limit = if sent {
            area.width - area.width.div_ceil(4)
        } else {
            area.width
        };
        let horizontal_pad = if limit >= 16 { 2 } else { 1 };
        let vertical_pad = usize::from(!plain && area.height >= 10);
        let width = (text.width() + 2 * usize::from(horizontal_pad)).min(limit as usize) as u16;
        let content_width = width.saturating_sub(2 * horizontal_pad);
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        let height = paragraph.line_count(content_width) + 2 * vertical_pad;
        let (background, accent) = if sent {
            (
                tint(p.panel, p.worker, 10),
                Some((Borders::RIGHT, p.reviewer)),
            )
        } else if let Some((_, color)) = event {
            (p.background, Some((Borders::LEFT, color)))
        } else {
            let background = if plain { p.background } else { p.panel };
            (background, selected.then_some((Borders::LEFT, p.accent)))
        };
        Self {
            paragraph,
            x: if sent { area.right() - width } else { area.x },
            width,
            height,
            horizontal_pad,
            vertical_pad,
            background,
            accent,
            mark_author: selected && (sent || event.is_some()),
        }
    }

    fn render(self, frame: &mut Frame, y: u16, hidden: usize, visible: u16, p: Colors) {
        let area = Rect::new(self.x, y, self.width, visible);
        let mut block = Block::default().style(Style::new().bg(self.background));
        if let Some((side, color)) = self.accent {
            block = block.borders(side).border_style(Style::new().fg(color));
        }
        frame.render_widget(block, area);
        let start = hidden.max(self.vertical_pad);
        let end = (hidden + visible as usize).min(self.height - self.vertical_pad);
        if start >= end {
            return;
        }
        let content = Rect::new(
            self.x + self.horizontal_pad,
            y + (start - hidden) as u16,
            self.width.saturating_sub(2 * self.horizontal_pad),
            (end - start) as u16,
        );
        frame.render_widget(
            self.paragraph
                .scroll(((start - self.vertical_pad).min(u16::MAX as usize) as u16, 0)),
            content,
        );
        if self.mark_author && start == self.vertical_pad && self.horizontal_pad > 1 {
            frame.render_widget(
                Paragraph::new(p.label("›", p.accent)),
                Rect::new(self.x + 1, content.y, 1, 1),
            );
        }
    }
}

fn stream(frame: &mut Frame, area: Rect, app: &mut App, p: Colors) {
    let events = app.visible_events();
    if events.is_empty() || area.width < 6 || area.height == 0 {
        if events.is_empty() && !app.filter.is_empty() {
            frame.render_widget(Paragraph::new(p.muted("No matching messages.")), area);
        }
        app.event_overflow = 0;
        app.event_scroll = 0;
        return;
    }
    let selected = if app.event_follow {
        events.len() - 1
    } else {
        app.event_index.min(events.len() - 1)
    };
    let mut visible_messages = Vec::new();
    let mut rows = 0;
    for (index, entry) in events.iter().enumerate().take(selected + 1).rev() {
        let message = ChatMessage::new(entry, index == selected, area, p);
        rows += message.height + usize::from(!visible_messages.is_empty());
        visible_messages.push(message);
        if rows >= area.height as usize {
            break;
        }
    }
    app.event_overflow = visible_messages[0]
        .height
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize);
    app.event_scroll = app.event_scroll.min(app.event_overflow);
    let mut scroll = if app.event_overflow > 0 {
        app.event_scroll
    } else {
        rows.saturating_sub(area.height as usize)
    };
    let mut y = area.y;
    for message in visible_messages.into_iter().rev() {
        let hidden = scroll.min(message.height);
        scroll -= hidden;
        let visible = (message.height - hidden).min((area.bottom() - y) as usize) as u16;
        if visible > 0 {
            message.render(frame, y, hidden, visible, p);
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
