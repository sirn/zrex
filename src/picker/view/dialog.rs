use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::super::app::{App, ListCursor, ManageChoice, Mode, TextInput};
use super::super::listing::{
    DialogListing, DialogRows, FIXED_DIALOG_ROWS, ForwardsLine, dialog_chrome,
};
use super::super::style::{
    StyleRole, StyledSpan, styled_forwards_tab_row, styled_port_row, styled_scope_row,
    styled_server_row, styled_tree_manage_row, styled_tree_session_row,
};
use super::super::theme::Theme;
use super::super::tree::{ManageTreeLine, SessionTreeLine};
use super::forwards;
use super::rows;
use crate::text::truncate_with_ellipsis;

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
    let columns = usize::from(modal_width(area)).saturating_sub(3);
    let picked = listing.selected.map(|index| &listing.choices[index]);
    let (title, input, hint) = match &state.mode {
        Mode::NewSession { server, input, .. } => {
            let items: &[(&str, &str)] = if state.servers.len() > 1 {
                &[("enter", "create"), ("tab", "server"), ("esc", "cancel")]
            } else {
                &[("enter", "create"), ("esc", "cancel")]
            };
            (
                title_line("New session", theme),
                Some(("Name: ", input)),
                dialog_hint(server, "create here", items),
            )
        }
        Mode::NewWindow { session, input, .. } => {
            let items: &[(&str, &str)] = if state.sessions.len() > 1 {
                &[("enter", "create"), ("tab", "session"), ("esc", "cancel")]
            } else {
                &[("enter", "create"), ("esc", "cancel")]
            };
            (
                title_line("New window", theme),
                Some(("Name: ", input)),
                dialog_hint(session, "create here", items),
            )
        }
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
                title_line(&format!("Rename {scope}"), theme),
                Some(("Name: ", input)),
                DialogHint {
                    prefix: None,
                    items: vec![
                        ("enter", "rename".to_owned()),
                        ("^u", "clear".to_owned()),
                        ("esc", "back".to_owned()),
                    ],
                },
            )
        }
        Mode::Rename {
            selected: cursor, ..
        } => {
            let items: &[(&str, &str)] = if listing.choices.len() > 1 {
                &[("enter", "name"), ("↑↓", "select"), ("esc", "cancel")]
            } else {
                &[("enter", "name"), ("esc", "cancel")]
            };
            (
                title_line("Rename", theme),
                None,
                dialog_hint(&cursor.row, "rename this one", items),
            )
        }
        Mode::Kill {
            selected: cursor, ..
        } => {
            let items: &[(&str, &str)] = if listing.choices.len() > 1 {
                &[("enter", "kill"), ("↑↓", "select"), ("esc", "cancel")]
            } else {
                &[("enter", "kill"), ("esc", "cancel")]
            };
            (
                title_line("Kill", theme),
                None,
                dialog_hint(&cursor.row, "kill this one", items),
            )
        }
        Mode::Forwards(view) => {
            let items = forwards::bindings(view);
            (
                Line::from(vec![
                    Span::styled("Forwards ".to_owned(), theme.heading()),
                    Span::styled(format!("[{}] ", view.server_name), theme.accent()),
                    Span::styled(view.session_label.clone(), theme.muted()),
                ]),
                view.custom_input
                    .as_ref()
                    .map(|input| ("Forward spec: ", input)),
                DialogHint {
                    prefix: None,
                    items: items
                        .iter()
                        .map(|&(key, label)| (key, label.to_owned()))
                        .collect(),
                },
            )
        }
        Mode::Attach => return,
    };
    let lines = list_lines(listing, picked, columns, theme, state);
    dialog(
        f,
        area,
        theme,
        title,
        lines,
        listing.first,
        height,
        input,
        &hint,
    );
}

fn title_line(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(text.to_owned(), theme.heading()))
}

/// Draws the rows that the listing built for the dialog's list.
fn list_lines(
    listing: &DialogListing,
    picked: Option<&ManageChoice>,
    columns: usize,
    theme: &Theme,
    state: &App,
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
        DialogRows::Forwards(listing) => {
            let Mode::Forwards(view) = &state.mode else {
                return Vec::new();
            };
            listing
                .entries
                .iter()
                .enumerate()
                .map(|(row, entry)| match entry {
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
                    ForwardsLine::Forward { entry_index, .. } => {
                        let spans = styled_forwards_tab_row(&view.forwards[*entry_index], columns);
                        rows::line(&spans, &[], active(row), columns, theme)
                    }
                    ForwardsLine::Port { port_index, .. } => {
                        let port = &view.ports[*port_index];
                        let forwarded = view.is_port_forwarded(port.port);
                        let spans = styled_port_row(port, forwarded, columns);
                        rows::line(&spans, &[], active(row), columns, theme)
                    }
                })
                .collect()
        }
    }
}

struct DialogHint {
    prefix: Option<String>,
    items: Vec<(&'static str, String)>,
}

/// The `usual` hint items, or the warning that says why Enter needs another
/// press.
fn dialog_hint(cursor: &ListCursor, action: &str, usual: &[(&'static str, &str)]) -> DialogHint {
    match cursor.confirm_again {
        Some(gone) => DialogHint {
            prefix: Some(format!("{gone} gone")),
            items: vec![
                ("enter", format!("again to {action}")),
                ("esc", "cancel".to_owned()),
            ],
        },
        None => DialogHint {
            prefix: None,
            items: usual
                .iter()
                .map(|&(key, label)| (key, label.to_owned()))
                .collect(),
        },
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
    title: Line<'static>,
    lines: Vec<Line<'static>>,
    first: usize,
    body_height: u16,
    input: Option<(&str, &TextInput)>,
    hint: &DialogHint,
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
    let border = theme.accent();
    let mut title_spans = vec![Span::raw(" ")];
    title_spans.extend(title.spans);
    title_spans.push(Span::raw(" "));
    let block = Block::bordered()
        .border_style(border)
        .title(Line::from(title_spans))
        .title_bottom(bottom_hint(hint, width, theme));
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

    let inset_x = inner.x + 1;
    let inset_w = inner.width.saturating_sub(1);
    if let Some((prompt, text_input)) = input {
        y = divider(f, rect, y, border);
        if inset_w > 0 {
            let available = usize::from(inset_w).saturating_sub(prompt.width());
            let (displayed, offset) = text_input.visible(available);
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(prompt.to_owned(), theme.accent()),
                    Span::raw(displayed),
                ])),
                Rect::new(inset_x, y, inset_w, 1),
            );
            let x = inset_x + u16::try_from(prompt.width() + offset).unwrap_or(u16::MAX);
            f.set_cursor_position(Position::new(x.min(inner.right().saturating_sub(1)), y));
        }
    }
}

/// The hint, right-aligned in the bottom border so the box keeps its rows for
/// the list and the name box.
fn bottom_hint(hint: &DialogHint, width: u16, theme: &Theme) -> Line<'static> {
    let items: Vec<(&str, &str)> = hint
        .items
        .iter()
        .map(|(key, label)| (*key, label.as_str()))
        .collect();
    let prefix = hint.prefix.as_deref().map(|text| (text, theme.warning()));
    // Keep the corners, a padding cell beside the text, and one border cell
    // before the right corner the way the title keeps one after the left.
    let available = usize::from(width).saturating_sub(5);
    let mut line = rows::bindings_with_prefix(prefix, &items, available, theme);
    line.spans.insert(0, Span::raw(" "));
    line.spans.push(Span::raw(" "));
    line.spans.push(Span::styled("─", theme.accent()));
    super::over_border(line).right_aligned()
}

/// Draws the rule between the dialog's list and its name box and returns the
/// row below it. The ends join the outer border so the dialog stays one frame.
fn divider(f: &mut Frame, rect: Rect, y: u16, style: Style) -> u16 {
    let line = Line::from(vec![
        Span::styled("├", style),
        Span::styled("─".repeat(usize::from(rect.width.saturating_sub(2))), style),
        Span::styled("┤", style),
    ]);
    f.render_widget(Paragraph::new(line), Rect::new(rect.x, y, rect.width, 1));
    y + 1
}

fn dim(f: &mut Frame, area: Rect) {
    f.buffer_mut()
        .set_style(area, Style::default().add_modifier(Modifier::DIM));
}
