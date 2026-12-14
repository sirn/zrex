use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::super::listing::{Listing, is_nested};
use super::super::state::{AttachView, PickerState};
use super::super::style::{
    StyleRole, StyledSpan, styled_forward_row, styled_server_row, styled_tree_session_row,
};
use super::super::theme::Theme;
use super::super::tree::TreeLine;
use super::rows;

pub(super) fn render(
    f: &mut Frame,
    area: Rect,
    app: &PickerState,
    listing: &Listing,
    theme: &Theme,
) {
    let block = Block::bordered()
        .border_style(theme.border(true))
        .title(Line::from(Span::styled(
            format!(" {} ", tab_title(app.view)),
            theme.heading(),
        )));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 5 {
        return;
    }
    let columns = usize::from(inner.width);
    let visible = usize::from(inner.height);
    let lines = build(app, listing, columns, visible, theme);
    f.render_widget(Paragraph::new(lines), inner);
}

/// Borderless fallback for terminals too small for the framed layout.
pub(super) fn render_bare(
    f: &mut Frame,
    area: Rect,
    app: &PickerState,
    listing: &Listing,
    theme: &Theme,
) {
    if area.height == 0 || area.width < 6 {
        return;
    }
    let columns = usize::from(area.width);
    let visible = usize::from(area.height);
    let lines = build(app, listing, columns, visible, theme);
    f.render_widget(Paragraph::new(lines), area);
}

fn build(
    app: &PickerState,
    listing: &Listing,
    columns: usize,
    visible: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if app.targets.is_empty() {
        return vec![rows::hint(&empty_message(app), theme)];
    }
    if app.view == AttachView::Agents && !app.has_agents() {
        return vec![rows::hint(
            "No active agents — press Esc or Ctrl-G for the windows tab",
            theme,
        )];
    }

    let nested = is_nested(app);
    let mut rendered = Vec::with_capacity(visible.min(listing.rows.len()));
    let shown = listing.rows.iter().enumerate().skip(listing.first);
    for (row, entry) in shown.take(visible) {
        rendered.push(match entry {
            TreeLine::Host { name } => {
                let spans = styled_server_row(name, columns);
                rows::line(&spans, &[], false, columns, theme)
            }
            TreeLine::Session {
                name,
                is_last_in_host,
            } => {
                let spans = styled_tree_session_row(name, *is_last_in_host, columns);
                rows::line(&spans, &[], false, columns, theme)
            }
            TreeLine::Target {
                match_pos,
                target_index,
                prefix,
            } => {
                let target = &app.targets[*target_index];
                // Grouped rows lean on the headings above them, so they drop
                // the server/session prefix that flat rows must carry.
                let spans = if nested {
                    target.styled_tree_row(prefix, columns)
                } else {
                    target.styled_row(columns)
                };
                let matched = &listing.matches[*match_pos].1;
                rows::line(
                    &spans,
                    matched,
                    listing.selected_row == Some(row),
                    columns,
                    theme,
                )
            }
            TreeLine::Forward {
                entry_index,
                prefix,
            } => {
                let (server_index, entry) = &app.forwards[*entry_index];
                let spans = if nested {
                    let prefix_width = prefix.width();
                    let mut spans = vec![StyledSpan {
                        role: StyleRole::Separator,
                        text: (*prefix).to_owned(),
                        search_offset: None,
                    }];
                    spans.extend(styled_forward_row(
                        None,
                        entry,
                        columns.saturating_sub(prefix_width),
                    ));
                    spans
                } else {
                    styled_forward_row(
                        app.servers.get(*server_index).map(String::as_str),
                        entry,
                        columns,
                    )
                };
                rows::line(&spans, &[], false, columns, theme)
            }
        });
    }
    rendered
}

/// Tab labels are lowercase for the bar, so the list title capitalizes the
/// first letter instead of repeating the list of names.
fn tab_title(view: AttachView) -> String {
    let label = view.label();
    let mut title: String = label.chars().take(1).flat_map(char::to_uppercase).collect();
    title.push_str(&label[1..]);
    title
}

fn empty_message(state: &PickerState) -> String {
    if state.servers.is_empty() {
        if state.loading.is_empty() {
            "No reachable servers — press Esc to quit".to_owned()
        } else {
            "Waiting for servers to respond…".to_owned()
        }
    } else if state.sessions.is_empty() {
        "No sessions yet — press Ctrl-N to create one".to_owned()
    } else {
        "No open windows — Ctrl-T new window, Ctrl-N new session, Ctrl-R rename, Ctrl-K kill"
            .to_owned()
    }
}
