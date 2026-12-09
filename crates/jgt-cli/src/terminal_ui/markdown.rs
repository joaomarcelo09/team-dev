use crate::terminal_chat::clean;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use ratatui::{
    style::{Color, Style},
    text::{Line, Span},
};

pub(super) struct Link {
    pub label: String,
    pub url: String,
}

pub(super) struct Message {
    pub lines: Vec<Line<'static>>,
    pub links: Vec<Link>,
}

fn link_host(url: &str) -> Option<&str> {
    if url.contains(char::is_control) || url.contains(char::is_whitespace) {
        return None;
    }
    let (_, rest) = url.split_once("://")?;
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty() && !host.contains('@')).then_some(host)
}

fn finish_line(line: &mut Vec<Span<'static>>, lines: &mut Vec<Line<'static>>) {
    lines.push(Line::from(std::mem::take(line)));
}

pub(super) fn render(text: &str, accent: Color, code: Color, panel: Color) -> Message {
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut links = Vec::new();
    let mut active_link: Option<Link> = None;
    let mut lists = Vec::new();
    let mut bold = 0;
    let mut italic = 0;
    let mut heading = false;
    let mut code_block = false;
    let link_style = Style::new().fg(code).underlined();
    let code_style = Style::new().fg(code).bg(panel);
    for event in Parser::new(text) {
        match event {
            Event::Start(Tag::Heading { .. }) => heading = true,
            Event::Start(Tag::Strong) => bold += 1,
            Event::End(TagEnd::Strong) => bold -= 1,
            Event::Start(Tag::Emphasis) => italic += 1,
            Event::End(TagEnd::Emphasis) => italic -= 1,
            Event::Start(Tag::CodeBlock(_)) => code_block = true,
            Event::End(TagEnd::CodeBlock) => {
                code_block = false;
                if !line.is_empty() {
                    finish_line(&mut line, &mut lines);
                }
                lines.push(Line::default());
            }
            Event::Start(Tag::List(number)) => {
                if !line.is_empty() {
                    finish_line(&mut line, &mut lines);
                }
                lists.push(number);
            }
            Event::Start(Tag::Item) => {
                let indent = "  ".repeat(lists.len().saturating_sub(1));
                let marker = match lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}. ");
                        *number = number.saturating_add(1);
                        marker
                    }
                    _ => "• ".to_owned(),
                };
                line.push(Span::raw(format!("{indent}{marker}")));
            }
            Event::End(TagEnd::Item) => {
                if !line.is_empty() {
                    finish_line(&mut line, &mut lines);
                }
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                if lists.is_empty() {
                    lines.push(Line::default());
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) if link_host(&dest_url).is_some() => {
                active_link = Some(Link {
                    label: String::new(),
                    url: dest_url.into_string(),
                });
            }
            Event::End(TagEnd::Link) => {
                if let Some(mut link) = active_link.take() {
                    if link.label.is_empty() {
                        link.label = link_host(&link.url).unwrap_or_default().to_owned();
                        line.push(Span::styled(link.label.clone(), link_style));
                    }
                    links.push(link);
                }
            }
            Event::Text(value) if code_block => {
                for piece in value.split_inclusive('\n') {
                    let content = piece
                        .strip_suffix('\n')
                        .unwrap_or(piece)
                        .replace('\t', "    ");
                    line.push(Span::styled(format!("  {}", clean(&content)), code_style));
                    if piece.ends_with('\n') {
                        finish_line(&mut line, &mut lines);
                    }
                }
            }
            Event::Text(value) => {
                let mut style = Style::new();
                if heading {
                    style = style.fg(accent);
                }
                if bold > 0 || heading {
                    style = style.bold();
                }
                if italic > 0 {
                    style = style.italic();
                }
                if let Some(link) = &mut active_link {
                    let label = clean(link_host(&value).unwrap_or(&value));
                    link.label.push_str(&label);
                    line.push(Span::styled(label, style.patch(link_style)));
                } else if value.contains("http://") || value.contains("https://") {
                    for piece in value.split_inclusive(char::is_whitespace) {
                        let token = piece.trim_end();
                        let url = token.trim_end_matches(['.', ',', ';', '!', ')', ']']);
                        if let Some(host) = link_host(url) {
                            let label = host.to_owned();
                            line.push(Span::styled(label.clone(), style.patch(link_style)));
                            line.push(Span::styled(clean(&piece[url.len()..]), style));
                            links.push(Link {
                                label,
                                url: url.to_owned(),
                            });
                        } else {
                            line.push(Span::styled(clean(piece), style));
                        }
                    }
                } else {
                    line.push(Span::styled(clean(&value), style));
                }
            }
            Event::Code(value) => {
                let value = clean(&value);
                if let Some(link) = &mut active_link {
                    link.label.push_str(&value);
                }
                let style = if active_link.is_some() {
                    code_style.patch(link_style)
                } else {
                    code_style
                };
                line.push(Span::styled(value, style));
            }
            Event::SoftBreak => line.push(Span::raw(" ")),
            Event::HardBreak => finish_line(&mut line, &mut lines),
            Event::End(TagEnd::Paragraph) | Event::End(TagEnd::Heading(_)) => {
                heading = false;
                finish_line(&mut line, &mut lines);
                if lists.is_empty() {
                    lines.push(Line::default());
                }
            }
            Event::Rule => {
                lines.push(Line::styled("────", Style::new().fg(panel)));
            }
            _ => {}
        }
    }
    if !line.is_empty() {
        finish_line(&mut line, &mut lines);
    }
    while lines.last().is_some_and(|line| line.spans.is_empty()) {
        lines.pop();
    }
    Message { lines, links }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    #[test]
    fn markdown_renders_native_styles_and_keeps_link_destinations() {
        let source = "## Heading\n\n**bold** and \x60code\x60\n\n- example\n\n\x60\x60\x60rust\n    let x = 1;\n\x60\x60\x60\n\n[Docs](https://example.test/help) <https://example.test/a/long/path> https://example.test/plain/path";
        let rendered = render(source, Color::Magenta, Color::Cyan, Color::DarkGray);
        let spans = rendered
            .lines
            .iter()
            .flat_map(|line| &line.spans)
            .collect::<Vec<_>>();
        let span = |value: &str| spans.iter().find(|span| span.content == value).unwrap();
        assert!(span("Heading").style.add_modifier.contains(Modifier::BOLD));
        assert!(span("bold").style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(span("code").style.bg, Some(Color::DarkGray));
        assert_eq!(span("      let x = 1;").style.bg, Some(Color::DarkGray));
        assert!(spans.iter().any(|span| span.content == "• "));
        assert!(
            span("Docs")
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );
        assert_eq!(
            rendered
                .links
                .iter()
                .map(|link| link.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://example.test/help",
                "https://example.test/a/long/path",
                "https://example.test/plain/path",
            ]
        );
        assert!(!spans.iter().any(|span| span.content.contains("https://")));
        assert!(
            render(
                "[unsafe](file:///etc/passwd)",
                Color::Magenta,
                Color::Cyan,
                Color::DarkGray
            )
            .links
            .is_empty()
        );
    }
}
