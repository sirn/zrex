use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};

use super::super::forwards::ForwardsView;
use super::super::model::ProgramState;
use super::super::style::{StyleRole, StyledSpan};
use super::super::theme::Theme;
use super::super::tree::scroll_tree_rows;
use super::rows;
use crate::forward::tunnel::{ForwardEntry, ForwardState};
use crate::session::ListeningPort;
use crate::text::truncate_with_ellipsis;

pub(super) const BINDINGS: &[(&str, &str)] = &[
    ("Enter", "forward"),
    ("o", "open"),
    ("n", "custom"),
    ("a", "ssh-agent"),
    ("d", "close"),
    ("r", "refresh"),
    ("Esc", "back"),
];

pub(super) fn render(f: &mut Frame, area: Rect, view: &mut ForwardsView, theme: &Theme) {
    let title = Line::from(vec![
        Span::styled(" Forwards ", theme.heading()),
        Span::styled(format!("[{}] ", view.server_name), theme.accent()),
        Span::styled(view.session_label.clone(), theme.muted()),
    ]);
    let block = Block::bordered()
        .border_style(theme.border(true))
        .title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 5 {
        return;
    }
    let columns = usize::from(inner.width);
    let visible = usize::from(inner.height);
    f.render_widget(Paragraph::new(build(view, columns, visible, theme)), inner);
}

/// Borderless fallback for terminals too small for the framed layout.
pub(super) fn render_bare(f: &mut Frame, area: Rect, view: &mut ForwardsView, theme: &Theme) {
    if area.height == 0 || area.width < 6 {
        return;
    }
    let columns = usize::from(area.width);
    let visible = usize::from(area.height);
    f.render_widget(Paragraph::new(build(view, columns, visible, theme)), area);
}

enum ForwardsLine {
    Header(&'static str),
    Empty(&'static str),
    Forward {
        row_index: usize,
        entry_index: usize,
    },
    Port {
        row_index: usize,
        port_index: usize,
    },
}

fn build(
    view: &mut ForwardsView,
    columns: usize,
    visible: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if view.loading {
        return vec![rows::hint("Loading forwards and listening ports…", theme)];
    }
    let mut entries = vec![ForwardsLine::Header("Active Forwards")];
    if view.forwards.is_empty() {
        entries.push(ForwardsLine::Empty("No active forwards"));
    } else {
        for entry_index in 0..view.forwards.len() {
            entries.push(ForwardsLine::Forward {
                row_index: entry_index,
                entry_index,
            });
        }
    }
    entries.push(ForwardsLine::Header("Listening Ports"));
    if view.block_id.is_none() {
        entries.push(ForwardsLine::Empty("No terminal selected"));
    } else if view.ports.is_empty() {
        entries.push(ForwardsLine::Empty("No listening TCP ports detected"));
    } else {
        for port_index in 0..view.ports.len() {
            entries.push(ForwardsLine::Port {
                row_index: view.forwards.len() + port_index,
                port_index,
            });
        }
    }

    view.first = scroll_tree_rows(
        view.first,
        &entries,
        visible,
        |line| {
            matches!(
                line,
                ForwardsLine::Forward { .. } | ForwardsLine::Port { .. }
            )
        },
        |line| {
            matches!(
                line,
                ForwardsLine::Forward { row_index, .. } | ForwardsLine::Port { row_index, .. }
                    if *row_index == view.selected
            )
        },
    );

    let first = view.first;
    entries
        .iter()
        .skip(first)
        .take(visible)
        .map(|entry| match entry {
            ForwardsLine::Header(title) => rows::line(
                &[StyledSpan {
                    role: StyleRole::Server,
                    text: truncate_with_ellipsis(title, columns),
                    search_offset: None,
                }],
                &[],
                false,
                columns,
                theme,
            ),
            ForwardsLine::Empty(text) => rows::hint(text, theme),
            ForwardsLine::Forward {
                row_index,
                entry_index,
            } => {
                let spans = forward_row(&view.forwards[*entry_index], columns);
                rows::line(&spans, &[], *row_index == view.selected, columns, theme)
            }
            ForwardsLine::Port {
                row_index,
                port_index,
            } => {
                let port = &view.ports[*port_index];
                let forwarded = view.is_port_forwarded(port.port);
                let spans = port_row(port, forwarded, columns);
                rows::line(&spans, &[], *row_index == view.selected, columns, theme)
            }
        })
        .collect()
}

fn forward_row(entry: &ForwardEntry, columns: usize) -> Vec<StyledSpan> {
    let dir = if entry.ssh_agent {
        "ssh-agent"
    } else if entry.flavor.is_dial() {
        "-L"
    } else {
        "-R"
    };
    let listen = entry.listen.as_deref().unwrap_or("-");
    let connect = entry.connect.as_deref().unwrap_or("-");
    let mut text = format!(
        "{:<8} {:<9} {} -> {} ({} {})",
        entry.state.as_str(),
        dir,
        listen,
        connect,
        entry.connections,
        if entry.connections == 1 {
            "conn"
        } else {
            "conns"
        },
    );
    if entry.owned_locally {
        text.push_str(" [local]");
    }
    let role = match entry.state {
        ForwardState::Active => StyleRole::Label,
        ForwardState::Away => StyleRole::Status(ProgramState::Blocked),
        ForwardState::Orphaned => StyleRole::Status(ProgramState::Error),
    };
    vec![StyledSpan {
        role,
        text: truncate_with_ellipsis(&text, columns),
        search_offset: None,
    }]
}

fn port_row(port: &ListeningPort, forwarded: bool, columns: usize) -> Vec<StyledSpan> {
    let mut text = format!(":{:<5} {}", port.port, port.address);
    if let Some(label) = &port.process_label
        && !label.is_empty()
    {
        text.push_str("  ");
        text.push_str(label);
    }
    if forwarded {
        text.push_str(" [forwarded]");
    }
    vec![StyledSpan {
        role: StyleRole::Label,
        text: truncate_with_ellipsis(&text, columns),
        search_offset: None,
    }]
}
