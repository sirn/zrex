mod attach;
mod dialog;
mod forwards;
mod rows;

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::state::{AttachView, Feedback, Mode, PickerState, TextInput};
use super::theme::Theme;

pub(super) fn render(
    f: &mut Frame,
    state: &mut PickerState,
    theme: &Theme,
    status: Option<&Feedback>,
) {
    let area = f.area();
    if area.width < 8 || area.height < 2 {
        return;
    }
    let status = status_line(state, status);
    // Below this size the frame keeps only the list and the footer so the
    // picker still shows something instead of an empty screen.
    let framed = area.height >= 8 && area.width >= 24;
    let mut constraints = Vec::new();
    if framed {
        constraints.push(Constraint::Length(1));
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Min(1));
    if framed && status.is_some() {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(1));
    let areas = Layout::vertical(constraints).split(area);
    let mut next = 0;
    let header = framed.then(|| {
        let area = areas[next];
        next += 1;
        area
    });
    let filter = framed.then(|| {
        let area = areas[next];
        next += 1;
        area
    });
    let body = areas[next];
    next += 1;
    let status_area = (framed && status.is_some()).then(|| {
        let area = areas[next];
        next += 1;
        area
    });
    let footer = areas[next];

    if let Some(header) = header {
        render_header(f, header, state, theme);
    }
    if let Some(filter) = filter {
        render_filter(f, filter, state, theme);
    }

    let dialog_open = matches!(
        state.mode,
        Mode::NewSession { .. } | Mode::NewWindow { .. } | Mode::Rename { .. } | Mode::Kill { .. }
    );
    if matches!(state.mode, Mode::Forwards(_)) {
        if let Mode::Forwards(view) = &mut state.mode {
            if framed {
                forwards::render(f, body, view, theme);
            } else {
                forwards::render_bare(f, body, view, theme);
            }
        }
    } else if framed {
        attach::render(f, body, state, theme);
    } else {
        attach::render_bare(f, body, state, theme);
    }
    if dialog_open {
        dialog::render(f, body, state, theme);
    }

    if let (Some((text, kind)), Some(area)) = (status, status_area) {
        render_status(f, area, &text, kind, theme);
    }
    render_footer(f, footer, state, dialog_open, theme);
}

#[derive(Clone, Copy)]
enum StatusKind {
    Info,
    Error,
}

fn status_line(
    state: &PickerState,
    override_status: Option<&Feedback>,
) -> Option<(String, StatusKind)> {
    if let Some(feedback) = override_status.or(state.feedback.as_ref()) {
        return Some((
            one_line(&feedback.text),
            if feedback.is_error {
                StatusKind::Error
            } else {
                StatusKind::Info
            },
        ));
    }
    if let Mode::Forwards(view) = &state.mode
        && let Some(error) = &view.error
    {
        return Some((one_line(error), StatusKind::Error));
    }
    let loading = (!state.loading.is_empty())
        .then(|| format_loading(&state.loading, state.loading_is_refresh));
    if let Some(warning) = format_warnings(state.discovery_warnings.as_slice()) {
        return Some((
            match loading {
                Some(loading) => format!("{warning} · {loading}"),
                None => warning,
            },
            StatusKind::Error,
        ));
    }
    if let Some(loading) = loading {
        return Some((loading, StatusKind::Info));
    }
    state
        .refreshing
        .then(|| ("Refreshing…".to_owned(), StatusKind::Info))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn format_warnings(warnings: &[String]) -> Option<String> {
    let first = warnings.first()?;
    Some(match warnings.len() {
        1 => first.clone(),
        len => {
            let rest = len - 1;
            format!(
                "{first} (and {rest} more server warning{})",
                if rest == 1 { "" } else { "s" }
            )
        }
    })
}

fn format_loading(servers: &[String], is_refresh: bool) -> String {
    let prefix = if is_refresh {
        "Refreshing"
    } else {
        "Connecting to"
    };
    match servers {
        [] => format!("{prefix}…"),
        [one] => format!("{prefix} {one}…"),
        [first, second] => format!("{prefix} {first}, {second}…"),
        [first, second, rest @ ..] => {
            format!("{prefix} {first}, {second}, +{} more…", rest.len())
        }
    }
}

fn render_header(f: &mut Frame, area: Rect, state: &PickerState, theme: &Theme) {
    let tabs = tab_bar(state, theme);

    // The forwards badge is the one thing on this row that asks for action, so
    // it keeps the warning color while the layout name stays in the primary one.
    let mut right = Vec::new();
    if let Some(badge) = forwards_badge(state.active_forwards_count) {
        right.push(Span::styled(badge, theme.warning()));
        right.push(Span::raw("  "));
    }
    match &state.mode {
        Mode::Attach => {
            let layout = match state.layout {
                crate::config::PickerLayout::Compact => "compact",
                crate::config::PickerLayout::Tree => "tree",
            };
            right.push(Span::styled(layout.to_owned(), theme.accent()));
        }
        Mode::Forwards(view) => right.push(Span::styled(
            format!("forwards · {}", view.server_name),
            theme.muted(),
        )),
        Mode::NewSession { .. } => right.push(Span::styled("new session", theme.muted())),
        Mode::NewWindow { .. } => right.push(Span::styled("new window", theme.muted())),
        Mode::Rename { .. } => right.push(Span::styled("rename", theme.muted())),
        Mode::Kill { .. } => right.push(Span::styled("kill", theme.muted())),
    }
    let right = Line::from(right);

    let tabs_width = AttachView::ORDER
        .iter()
        .map(|tab| tab.label().width() + 2)
        .sum::<usize>()
        + AttachView::ORDER.len()
        - 1;
    let right_width = u16::try_from(right.width() + 1).unwrap_or(u16::MAX);
    // Drop the right-hand label rather than let it overwrite the tabs.
    if tabs_width.saturating_add(usize::from(right_width)) >= usize::from(area.width) {
        f.render_widget(Paragraph::new(tabs), area);
        return;
    }
    let [tabs_area, right_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(right_width)]).areas(area);
    f.render_widget(Paragraph::new(tabs), tabs_area);
    f.render_widget(Paragraph::new(right), right_area);
}

/// Chip per tab: the selected one is filled with the primary color, the rest
/// sit on grey. No divider, so the row reads as a strip of tabs.
fn tab_bar(state: &PickerState, theme: &Theme) -> Line<'static> {
    let mut spans = Vec::with_capacity(AttachView::ORDER.len() * 2);
    for (index, tab) in AttachView::ORDER.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if *tab == state.view {
            theme.tab_active()
        } else {
            theme.tab_inactive()
        };
        spans.push(Span::styled(format!(" {} ", tab.label()), style));
    }
    Line::from(spans)
}

fn forwards_badge(count: usize) -> Option<String> {
    (count > 0).then(|| {
        format!(
            "{count} {} active",
            if count == 1 { "forward" } else { "forwards" }
        )
    })
}

fn filter_title(state: &PickerState) -> &'static str {
    match &state.mode {
        Mode::Attach => "Filter",
        Mode::NewSession { .. } => "New session",
        Mode::NewWindow { .. } => "New window",
        Mode::Rename { .. } => "Rename",
        Mode::Kill { .. } => "Kill",
        Mode::Forwards(_) => "Forwards",
    }
}

fn input_context(state: &PickerState) -> (String, Option<&TextInput>) {
    match &state.mode {
        Mode::Attach => ("Filter: ".to_owned(), Some(&state.attach_input)),
        // The dialog draws its own input row, so the filter box only labels it.
        Mode::NewSession { .. } => ("Enter a name, or accept the default".to_owned(), None),
        Mode::NewWindow { .. } => ("Enter a name, or accept the default".to_owned(), None),
        Mode::Rename { input, .. } => {
            if input.is_some() {
                ("Type the new name, then press Enter".to_owned(), None)
            } else {
                ("Press Enter to rename the selection".to_owned(), None)
            }
        }
        Mode::Kill { .. } => ("Press Enter to kill the selection".to_owned(), None),
        Mode::Forwards(view) => match &view.custom_input {
            Some(input) => ("Forward spec: ".to_owned(), Some(input)),
            None => (
                format!("[{}] {}", view.server_name, view.session_label),
                None,
            ),
        },
    }
}

fn render_filter(f: &mut Frame, area: Rect, state: &PickerState, theme: &Theme) {
    let block = Block::bordered()
        .border_style(theme.border(true))
        .title(Line::from(vec![
            Span::raw(" "),
            Span::styled(filter_title(state).to_owned(), theme.heading()),
            Span::raw(" "),
        ]));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 2 {
        return;
    }
    let (prompt, input) = input_context(state);
    let available = usize::from(inner.width).saturating_sub(prompt.width());
    let row = Rect::new(inner.x, inner.y, inner.width, 1);
    match input {
        Some(input) => {
            let (displayed, offset) = input.visible(available);
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(prompt.clone(), theme.accent()),
                    Span::raw(displayed),
                ])),
                row,
            );
            let x = inner.x + u16::try_from(prompt.width() + offset).unwrap_or(u16::MAX);
            f.set_cursor_position(Position::new(
                x.min(inner.right().saturating_sub(1)),
                inner.y,
            ));
        }
        None => {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(prompt, theme.muted()))),
                row,
            );
        }
    }
}

fn render_status(f: &mut Frame, area: Rect, text: &str, kind: StatusKind, theme: &Theme) {
    let style = match kind {
        StatusKind::Info => theme.muted(),
        StatusKind::Error => theme.error(),
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(text.to_owned(), style))),
        area,
    );
}

fn render_footer(f: &mut Frame, area: Rect, state: &PickerState, dialog_open: bool, theme: &Theme) {
    let bindings: &[(&str, &str)] = if dialog_open {
        &[("Enter", "confirm"), ("Tab", "next"), ("Esc", "cancel")]
    } else {
        match &state.mode {
            Mode::Forwards(_) => forwards::BINDINGS,
            Mode::Attach if state.view == AttachView::Agents => AGENTS_BINDINGS,
            _ => ATTACH_BINDINGS,
        }
    };
    f.render_widget(
        Paragraph::new(rows::bindings(bindings, usize::from(area.width), theme)),
        area,
    );
}

#[cfg(test)]
pub(super) struct TestRow {
    pub(super) text: String,
    /// True when the row is drawn with the selection background. Tests read
    /// this from the buffer because the marker glyph is gone.
    pub(super) selected: bool,
}

#[cfg(test)]
pub(super) fn render_buffer(
    state: &mut PickerState,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    let theme = Theme::colored();
    terminal
        .draw(|frame| render(frame, state, &theme, None))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

#[cfg(test)]
pub(super) fn render_rows(state: &mut PickerState, width: u16, height: u16) -> Vec<TestRow> {
    use ratatui::style::Color;

    let buffer = render_buffer(state, width, height);
    (0..height)
        .map(|y| {
            let text = (0..width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned();
            let selected = (0..width).any(|x| buffer[(x, y)].bg == Color::DarkGray);
            TestRow { text, selected }
        })
        .collect()
}

#[cfg(test)]
pub(super) fn row_texts(rows: &[TestRow]) -> Vec<String> {
    rows.iter().map(|row| row.text.clone()).collect()
}

/// True when the row containing `needle` is the one drawn with the selection
/// background. Several rows can be selected at once (a dialog over the list),
/// so tests name the row they mean.
#[cfg(test)]
pub(super) fn row_selected(rows: &[TestRow], needle: &str) -> bool {
    rows.iter()
        .any(|row| row.selected && row.text.contains(needle))
}

#[cfg(test)]
pub(super) fn render_text(state: &mut PickerState, width: u16, height: u16) -> Vec<String> {
    row_texts(&render_rows(state, width, height))
}

const AGENTS_BINDINGS: &[(&str, &str)] = &[
    ("←/→", "tab"),
    ("^G", "windows"),
    ("^V", "layout"),
    ("^N", "new session"),
    ("^T", "new window"),
    ("^R", "rename"),
    ("^K", "kill"),
    ("^F", "forwards"),
    ("Esc", "back"),
];

const ATTACH_BINDINGS: &[(&str, &str)] = &[
    ("←/→", "tab"),
    ("^G", "agents"),
    ("^V", "layout"),
    ("^N", "new session"),
    ("^T", "new window"),
    ("^R", "rename"),
    ("^K", "kill"),
    ("^F", "forwards"),
    ("Esc", "quit"),
];

#[cfg(test)]
mod tests {
    use super::super::state::sample_fixture;
    use super::{render_buffer, render_text};
    use crate::picker::state::PickerState;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;

    /// Coordinates of the first cell of `needle`, found by scanning the buffer
    /// row by row the way a reader would.
    fn cell_of(buffer: &Buffer, needle: &str) -> (u16, u16) {
        let (width, height) = (buffer.area.width, buffer.area.height);
        for y in 0..height {
            let row: String = (0..width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect();
            if let Some(index) = row.find(needle) {
                // The row holds box-drawing glyphs, so the byte index is not
                // the column: count the characters before the match instead.
                let x = u16::try_from(row[..index].chars().count()).unwrap_or(0);
                return (x, y);
            }
        }
        panic!("missing {needle:?} in the frame");
    }

    #[test]
    fn styles_tabs_selection_and_header_labels() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        state.active_forwards_count = 2;
        let buffer = render_buffer(&mut state, 80, 12);

        // Selected tab is filled with the primary color, the other sits on grey.
        let (x, y) = cell_of(&buffer, "windows");
        assert_eq!(buffer[(x, y)].bg, Color::Cyan);
        let (x, y) = cell_of(&buffer, "agents");
        assert_eq!(buffer[(x, y)].bg, Color::Gray);

        // Layout name in the primary color, forwards badge in yellow.
        let (x, y) = cell_of(&buffer, "compact");
        assert_eq!(buffer[(x, y)].fg, Color::Cyan);
        let (x, y) = cell_of(&buffer, "2 forwards active");
        assert_eq!(buffer[(x, y)].fg, Color::Yellow);

        // The selection is a background strip, not a marker glyph: rows sit
        // flush against the border and the strip runs to the right edge.
        let (x, y) = cell_of(&buffer, "[local] work");
        assert_eq!(x, 1, "rows should sit flush against the border");
        assert_eq!(buffer[(x, y)].bg, Color::DarkGray);
        assert_eq!(buffer[(x - 1, y)].bg, Color::Reset, "strip hit the border");
        assert_eq!(buffer[(78, y)].bg, Color::DarkGray, "strip is short");
        assert!(!(0..80).any(|x| buffer[(x, y)].symbol() == ">"));
    }

    #[test]
    fn renders_the_frame() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        let text = render_text(&mut state, 80, 16);
        assert!(text.iter().any(|line| line.contains("Filter:")));
        assert!(text[0].contains("windows"));
        assert!(text[0].contains("agents"));
        assert!(text[0].trim_end().ends_with("compact"));
        assert!(text.iter().any(|line| line.contains("[office] api")));
    }
}
