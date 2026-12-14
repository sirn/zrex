use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::super::app::{App, ListCursor, ManageChoice, Mode, TextInput};
use super::super::listing::{DialogListing, DialogRows, FIXED_DIALOG_ROWS, dialog_chrome};
use super::super::style::{
    styled_scope_row, styled_server_row, styled_tree_manage_row, styled_tree_session_row,
};
use super::super::theme::Theme;
use super::super::tree::{ManageTreeLine, SessionTreeLine};
use super::rows;

pub(super) fn render(
    f: &mut Frame,
    area: Rect,
    state: &App,
    listing: &DialogListing,
    theme: &Theme,
) {
    let Some(height) = listing.height else {
        return;
    };
    let columns = usize::from(modal_width(area)).saturating_sub(4);
    let picked = listing.selected.map(|index| &listing.choices[index]);
    let (title, input, hints) = match &state.mode {
        Mode::NewSession { server, input, .. } => (
            "New session".to_owned(),
            Some(("Name: ", input)),
            confirm_hint(
                server,
                "create here",
                "Enter create · Tab server · Esc cancel",
            ),
        ),
        Mode::NewWindow { session, input, .. } => (
            "New window".to_owned(),
            Some(("Name: ", input)),
            confirm_hint(
                session,
                "create here",
                "Enter create · Tab session · Esc cancel",
            ),
        ),
        // Step two is its own dialog: the picked scope alone above the name
        // box, so the list cannot be mistaken for still being navigable.
        Mode::Rename {
            input: Some(input), ..
        } => {
            let Some(choice) = picked else {
                return;
            };
            let scope = choice.target.scope.label().to_lowercase();
            (
                format!("Rename {scope}"),
                Some(("Name: ", input)),
                "Enter rename · Esc back".to_owned(),
            )
        }
        Mode::Rename {
            selected: cursor, ..
        } => (
            "Rename".to_owned(),
            None,
            confirm_hint(
                &cursor.row,
                "rename this one",
                "Enter name · ↑↓ select · Esc cancel",
            ),
        ),
        Mode::Kill {
            selected: cursor, ..
        } => (
            "Kill".to_owned(),
            None,
            confirm_hint(
                &cursor.row,
                "kill this one",
                "Enter kill · ↑↓ select · Esc cancel",
            ),
        ),
        Mode::Attach | Mode::Forwards(_) => return,
    };
    let lines = list_lines(listing, picked, columns, theme);
    dialog(
        f,
        area,
        theme,
        &title,
        lines,
        listing.first,
        height,
        input,
        &hints,
    );
}

/// Draws the rows that the listing built for the dialog's list.
fn list_lines(
    listing: &DialogListing,
    picked: Option<&ManageChoice>,
    columns: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let active = |row: usize| listing.selected_row == Some(row);
    match &listing.rows {
        DialogRows::Servers(names) => names
            .iter()
            .enumerate()
            .map(|(row, name)| {
                let spans = styled_server_row(name, columns);
                rows::line(&spans, &[], active(row), columns, theme)
            })
            .collect(),
        DialogRows::Sessions(lines) => lines
            .iter()
            .enumerate()
            .map(|(row, line)| match line {
                SessionTreeLine::Host { name } => rows::line(
                    &styled_server_row(name, columns),
                    &[],
                    false,
                    columns,
                    theme,
                ),
                SessionTreeLine::Session { name, is_last, .. } => {
                    let spans = styled_tree_session_row(name, *is_last, columns);
                    rows::line(&spans, &[], active(row), columns, theme)
                }
            })
            .collect(),
        DialogRows::Hint => {
            let hint: [_; FIXED_DIALOG_ROWS] = [rows::hint(
                "Type a window name, or press Enter for a default name",
                theme,
            )];
            hint.into()
        }
        DialogRows::Picked => picked
            .iter()
            .map(|choice| {
                let spans = styled_scope_row(&manage_tag(choice), &choice.display, "", columns);
                rows::line(&spans, &[], false, columns, theme)
            })
            .collect(),
        DialogRows::Scopes(lines) => manage_lines(&listing.choices, lines, active, columns, theme),
    }
}

/// The `usual` hint, or the one that says why Enter needs another press.
fn confirm_hint(cursor: &ListCursor, action: &str, usual: &str) -> String {
    match cursor.confirm_again {
        Some(gone) => format!("{gone} gone · Enter again to {action} · Esc cancel"),
        None => usual.to_owned(),
    }
}

/// The scope word, padded so the rows below it line up whatever the mix of
/// sessions, windows and blocks in the list.
fn manage_tag(choice: &ManageChoice) -> String {
    format!(
        "{:<width$}",
        choice.target.scope.label(),
        width = super::super::app::SCOPE_COLUMN_WIDTH
    )
}

/// Managing always reads as a tree, whichever layout the list behind it uses:
/// the choice is about which level of the hierarchy to touch, and a flat list
/// of scopes hides that.
fn manage_lines(
    choices: &[ManageChoice],
    lines: &[ManageTreeLine],
    active: impl Fn(usize) -> bool,
    columns: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut rendered = Vec::new();
    for (row, entry) in lines.iter().enumerate() {
        match entry {
            ManageTreeLine::Host { name } => {
                rendered.push(rows::line(
                    &styled_server_row(name, columns),
                    &[],
                    false,
                    columns,
                    theme,
                ));
            }
            ManageTreeLine::Choice { index, prefix } => {
                let choice = &choices[*index];
                let spans = styled_tree_manage_row(
                    prefix,
                    &manage_tag(choice),
                    &choice.leaf_label,
                    &choice.detail,
                    columns,
                );
                rendered.push(rows::line(&spans, &[], active(row), columns, theme));
            }
        }
    }
    rendered
}

fn modal_width(area: Rect) -> u16 {
    area.width.saturating_sub(2).clamp(16, 72)
}

#[allow(clippy::too_many_arguments)]
fn dialog(
    f: &mut Frame,
    area: Rect,
    theme: &Theme,
    title: &str,
    lines: Vec<Line<'static>>,
    first: usize,
    body_height: u16,
    input: Option<(&str, &TextInput)>,
    hints: &str,
) {
    let height = body_height + dialog_chrome(input.is_some());
    // The listing can be from a larger terminal than this frame.
    if area.width < 16 || area.height < height {
        return;
    }
    dim(f, area);
    let width = modal_width(area);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_style(theme.accent())
        .title(Line::from(vec![
            Span::raw(" "),
            Span::styled(title.to_owned(), theme.heading()),
            Span::raw(" "),
        ]));
    let inner = block.inner(rect);
    f.render_widget(block, rect);

    let mut y = inner.y;
    let body = Rect::new(inner.x, y, inner.width, body_height);
    f.render_widget(
        Paragraph::new(
            lines
                .into_iter()
                .map(rows::inset)
                .skip(first)
                .take(usize::from(body_height))
                .collect::<Vec<_>>(),
        ),
        body,
    );
    y += body_height;

    if let Some((prompt, text_input)) = input {
        let available = usize::from(inner.width).saturating_sub(prompt.width());
        let (displayed, offset) = text_input.visible(available);
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(prompt.to_owned(), theme.muted()),
                Span::raw(displayed),
            ])),
            Rect::new(inner.x, y, inner.width, 1),
        );
        let x = inner.x + u16::try_from(prompt.width() + offset).unwrap_or(u16::MAX);
        f.set_cursor_position(Position::new(x.min(inner.right().saturating_sub(1)), y));
        y += 1;
    }
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(hints.to_owned(), theme.muted()))),
        Rect::new(inner.x, y, inner.width, 1),
    );
}

fn dim(f: &mut Frame, area: Rect) {
    f.buffer_mut()
        .set_style(area, Style::default().add_modifier(Modifier::DIM));
}
