use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::super::app::App;
use super::super::forwards::ForwardsView;
use super::super::listing::{ForwardsLine, ForwardsListing};
use super::super::style::{StyleRole, StyledSpan, styled_forwards_tab_row, styled_port_row};
use super::super::theme::Theme;
use super::rows;
use crate::text::truncate_with_ellipsis;

pub(super) fn bindings(view: &ForwardsView) -> &'static [(&'static str, &'static str)] {
    if view.custom_input.is_some() {
        &[("enter", "start"), ("^u", "clear"), ("esc", "cancel")]
    } else if view.loading {
        &[("r", "refresh"), ("esc", "back")]
    } else if view.selected_forward().is_some() {
        if view.can_open_selected() {
            &[
                ("o", "open"),
                ("d", "close"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "back"),
            ]
        } else {
            &[
                ("d", "close"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "back"),
            ]
        }
    } else if let Some(port) = view.selected_port() {
        if view.is_port_forwarded(port.port) {
            &[
                ("o", "open"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "back"),
            ]
        } else {
            &[
                ("enter", "forward"),
                ("o", "open"),
                ("n", "custom"),
                ("a", "ssh-agent"),
                ("r", "refresh"),
                ("esc", "back"),
            ]
        }
    } else {
        &[
            ("n", "custom"),
            ("a", "ssh-agent"),
            ("r", "refresh"),
            ("esc", "back"),
        ]
    }
}

pub(super) fn render(
    f: &mut Frame,
    area: Rect,
    state: &App,
    view: &ForwardsView,
    listing: &ForwardsListing,
    theme: &Theme,
) {
    let focused = view.custom_input.is_none();
    let title = if focused {
        Line::from(vec![
            Span::styled("Forwards ".to_owned(), theme.heading()),
            Span::styled(format!("[{}] ", view.server_name), theme.accent()),
            Span::styled(format!("{} ", view.session_label), theme.muted()),
        ])
    } else {
        Line::from(vec![
            Span::styled("Forwards ".to_owned(), theme.muted()),
            Span::styled(format!("[{}] ", view.server_name), theme.muted()),
            Span::styled(format!("{} ", view.session_label), theme.muted()),
        ])
    };
    let block = super::list_block(area, state, None, false, Some(title), focused, theme);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 5 {
        return;
    }
    let columns = usize::from(inner.width);
    let visible = usize::from(inner.height);
    let lines = build(view, listing, columns, visible, theme);
    f.render_widget(Paragraph::new(lines), inner);
}

/// Borderless fallback for terminals too small for the framed layout.
pub(super) fn render_bare(
    f: &mut Frame,
    area: Rect,
    view: &ForwardsView,
    listing: &ForwardsListing,
    theme: &Theme,
) {
    if area.height == 0 || area.width < 5 {
        return;
    }
    let columns = usize::from(area.width);
    let visible = usize::from(area.height);
    let lines = build(view, listing, columns, visible, theme);
    f.render_widget(Paragraph::new(lines), area);
}

fn build(
    view: &ForwardsView,
    listing: &ForwardsListing,
    columns: usize,
    visible: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if view.loading {
        return vec![rows::hint("Loading forwards and listening ports…", theme)];
    }
    listing
        .entries
        .iter()
        .skip(listing.first)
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
            ForwardsLine::Empty(text) => rows::hint(&format!("  {text}"), theme),
            ForwardsLine::Forward {
                row_index,
                entry_index,
            } => {
                let spans = styled_forwards_tab_row(&view.forwards[*entry_index], columns);
                rows::line(&spans, &[], *row_index == view.selected, columns, theme)
            }
            ForwardsLine::Port {
                row_index,
                port_index,
            } => {
                let port = &view.ports[*port_index];
                let forwarded = view.is_port_forwarded(port.port);
                let spans = styled_port_row(port, forwarded, columns);
                rows::line(&spans, &[], *row_index == view.selected, columns, theme)
            }
        })
        .collect()
}
