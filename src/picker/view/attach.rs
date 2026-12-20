use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use super::super::app::App;
use super::super::listing::{Listing, is_nested};
use super::super::style::{
    StyleRole, StyledSpan, styled_forward_row, styled_server_row, styled_tree_session_row,
};
use super::super::theme::Theme;
use super::super::tree::TreeLine;
use super::rows;

pub(super) fn render(
    f: &mut Frame,
    area: Rect,
    app: &App,
    listing: &Listing,
    focused: bool,
    theme: &Theme,
) {
    let dialog_hidden = listing
        .dialog
        .as_ref()
        .is_some_and(|dialog| dialog.height.is_none());
    let block = super::list_block(
        area,
        app,
        listing.dialog.as_ref(),
        dialog_hidden,
        None,
        focused,
        theme,
    );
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
pub(super) fn render_bare(f: &mut Frame, area: Rect, app: &App, listing: &Listing, theme: &Theme) {
    if area.height == 0 || area.width < 5 {
        return;
    }
    let columns = usize::from(area.width);
    let visible = usize::from(area.height);
    let lines = build(app, listing, columns, visible, theme);
    f.render_widget(Paragraph::new(lines), area);
}

fn build(
    app: &App,
    listing: &Listing,
    columns: usize,
    visible: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if let Some(hint) = &listing.hint {
        return vec![rows::hint(hint, theme)];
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
                    styled_forward_row(app.server_name(*server_index).as_deref(), entry, columns)
                };
                rows::line(&spans, &[], false, columns, theme)
            }
        });
    }
    rendered
}
