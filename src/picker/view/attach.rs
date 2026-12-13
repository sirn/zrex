use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::super::state::{AttachView, PickerState};
use super::super::style::{
    StyleRole, StyledSpan, styled_forward_row, styled_server_row, styled_tree_session_row,
};
use super::super::theme::Theme;
use super::super::tree::{TreeLine, build_tree_lines, scroll_tree_first};
use super::rows;
use crate::config::PickerLayout;
use crate::forward::tunnel::ForwardEntry;

pub(super) fn render(f: &mut Frame, area: Rect, state: &mut PickerState, theme: &Theme) {
    let block = Block::bordered()
        .border_style(theme.border(true))
        .title(Line::from(Span::styled(
            format!(" {} ", tab_title(state.view)),
            theme.heading(),
        )));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 5 {
        return;
    }
    let columns = usize::from(inner.width);
    let visible = usize::from(inner.height);
    f.render_widget(Paragraph::new(build(state, columns, visible, theme)), inner);
}

/// Borderless fallback for terminals too small for the framed layout.
pub(super) fn render_bare(f: &mut Frame, area: Rect, state: &mut PickerState, theme: &Theme) {
    if area.height == 0 || area.width < 6 {
        return;
    }
    let columns = usize::from(area.width);
    let visible = usize::from(area.height);
    f.render_widget(Paragraph::new(build(state, columns, visible, theme)), area);
}

fn build(
    state: &mut PickerState,
    columns: usize,
    visible: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if state.targets.is_empty() {
        return vec![rows::hint(&empty_message(state), theme)];
    }
    if state.view == AttachView::Agents && !state.has_agents() {
        return vec![rows::hint(
            "No active agents — press Esc or Ctrl-G for the windows tab",
            theme,
        )];
    }

    // Forwards are host-level facts: they only make sense next to the windows
    // tab, and a filtered list is about the windows that matched.
    let mut lines = {
        let forwards: &[(usize, ForwardEntry)] =
            if state.view == AttachView::All && state.attach_input.text().is_empty() {
                &state.forwards
            } else {
                &[]
            };
        build_tree_lines(
            &state.matches,
            &state.targets,
            &state.sessions,
            &state.servers,
            forwards,
        )
    };
    // The tree layout is grouping by definition, so it keeps the headings; the
    // flat layout drops them because every row carries its own server and
    // session prefix instead.
    let nested = state.layout == PickerLayout::Tree && state.attach_input.text().is_empty();
    if !nested {
        lines.retain(|line| !matches!(line, TreeLine::Host { .. } | TreeLine::Session { .. }));
    }
    state.attach_tree_first = scroll_tree_first(
        state.attach_tree_first,
        &lines,
        state.attach_selected,
        visible,
    );
    let first = state.attach_tree_first;

    let mut rendered = Vec::with_capacity(visible.min(lines.len()));
    for entry in lines.iter().skip(first).take(visible) {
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
                let target = &state.targets[*target_index];
                // Grouped rows lean on the headings above them, so they drop
                // the server/session prefix that flat rows must carry.
                let spans = if nested {
                    target.styled_tree_row(prefix, columns)
                } else {
                    target.styled_row(columns)
                };
                let matched = &state.matches[*match_pos].1;
                rows::line(
                    &spans,
                    matched,
                    *match_pos == state.attach_selected,
                    columns,
                    theme,
                )
            }
            TreeLine::Forward {
                entry_index,
                prefix,
            } => {
                let (server_index, entry) = &state.forwards[*entry_index];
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
                        state.servers.get(*server_index).map(String::as_str),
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
