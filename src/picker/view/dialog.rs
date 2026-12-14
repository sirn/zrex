use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::super::listing::{DialogListing, FIXED_DIALOG_ROWS, dialog_chrome, dialog_list_height};
use super::super::state::{ManageChoice, Mode, PickerState, TextInput};
use super::super::style::{
    styled_scope_row, styled_server_row, styled_tree_manage_row, styled_tree_session_row,
};
use super::super::theme::Theme;
use super::super::tree::{
    ManageTreeLine, SessionTreeLine, build_manage_tree_lines, build_session_tree_lines,
};
use super::rows;

pub(super) fn render(
    f: &mut Frame,
    area: Rect,
    state: &PickerState,
    listing: &DialogListing,
    theme: &Theme,
) {
    let columns = usize::from(modal_width(area)).saturating_sub(4);
    let DialogListing { choices, first } = listing;
    let first = *first;
    match &state.mode {
        Mode::NewSession {
            server_index,
            input,
            ..
        } => {
            let lines: Vec<Line<'static>> = state
                .servers
                .iter()
                .enumerate()
                .map(|(index, name)| {
                    let active = index == *server_index;
                    rows::line(
                        &styled_server_row(name, columns),
                        &[],
                        active,
                        columns,
                        theme,
                    )
                })
                .collect();
            dialog(
                f,
                area,
                theme,
                "New session",
                lines,
                first,
                Some(("Name: ", input)),
                "Enter create · Tab server · Esc cancel",
            );
        }
        Mode::NewWindow {
            session_index,
            input,
            ..
        } => {
            let mut lines = Vec::new();
            if state.sessions.len() > 1 {
                for entry in &build_session_tree_lines(&state.sessions) {
                    match entry {
                        SessionTreeLine::Host { name } => {
                            lines.push(rows::line(
                                &styled_server_row(name, columns),
                                &[],
                                false,
                                columns,
                                theme,
                            ));
                        }
                        SessionTreeLine::Session {
                            index,
                            name,
                            is_last,
                        } => {
                            let active = *index == *session_index;
                            lines.push(rows::line(
                                &styled_tree_session_row(name, *is_last, columns),
                                &[],
                                active,
                                columns,
                                theme,
                            ));
                        }
                    }
                }
            } else {
                let hint: [_; FIXED_DIALOG_ROWS] = [rows::hint(
                    "Type a window name, or press Enter for a default name",
                    theme,
                )];
                lines.extend(hint);
            }
            dialog(
                f,
                area,
                theme,
                "New window",
                lines,
                first,
                Some(("Name: ", input)),
                "Enter create · Tab session · Esc cancel",
            );
        }
        Mode::Rename {
            selected, input, ..
        } => match input {
            // Step two is its own dialog: the picked scope alone above the name
            // box, so the list cannot be mistaken for still being navigable.
            Some(input) => {
                let Some(choice) = choices.get(*selected) else {
                    return;
                };
                let scope = choice.target.scope.label().to_lowercase();
                let lines: [_; FIXED_DIALOG_ROWS] = [rows::line(
                    &styled_scope_row(&manage_tag(choice), &choice.display, "", columns),
                    &[],
                    false,
                    columns,
                    theme,
                )];
                dialog(
                    f,
                    area,
                    theme,
                    &format!("Rename {scope}"),
                    lines.into(),
                    first,
                    Some(("Name: ", input)),
                    "Enter rename · Esc back",
                );
            }
            None => {
                let lines = manage_lines(choices, *selected, columns, theme);
                dialog(
                    f,
                    area,
                    theme,
                    "Rename",
                    lines,
                    first,
                    None,
                    "Enter name · ↑↓ select · Esc cancel",
                );
            }
        },
        Mode::Kill { selected, .. } => {
            let lines = manage_lines(choices, *selected, columns, theme);
            dialog(
                f,
                area,
                theme,
                "Kill",
                lines,
                first,
                None,
                "Enter kill · ↑↓ select · Esc cancel",
            );
        }
        Mode::Attach | Mode::Forwards(_) => {}
    }
}

/// The scope word, padded so the rows below it line up whatever the mix of
/// sessions, windows and blocks in the list.
fn manage_tag(choice: &ManageChoice) -> String {
    format!(
        "{:<width$}",
        choice.target.scope.label(),
        width = super::super::state::SCOPE_COLUMN_WIDTH
    )
}

/// Managing always reads as a tree, whichever layout the list behind it uses:
/// the choice is about which level of the hierarchy to touch, and a flat list
/// of scopes hides that.
fn manage_lines(
    choices: &[ManageChoice],
    selected: usize,
    columns: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for entry in &build_manage_tree_lines(choices) {
        match entry {
            ManageTreeLine::Host { name } => {
                lines.push(rows::line(
                    &styled_server_row(name, columns),
                    &[],
                    false,
                    columns,
                    theme,
                ));
            }
            ManageTreeLine::Choice { index, prefix } => {
                let active = *index == selected;
                let choice = &choices[*index];
                let spans = styled_tree_manage_row(
                    prefix,
                    &manage_tag(choice),
                    &choice.leaf_label,
                    &choice.detail,
                    columns,
                );
                lines.push(rows::line(&spans, &[], active, columns, theme));
            }
        }
    }
    lines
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
    input: Option<(&str, &TextInput)>,
    hints: &str,
) {
    let Some(body_height) = dialog_list_height(area, lines.len(), input.is_some()) else {
        return;
    };
    dim(f, area);
    let width = modal_width(area);
    let height = body_height + dialog_chrome(input.is_some());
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
