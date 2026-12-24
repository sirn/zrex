mod attach;
mod dialog;
mod forwards;
mod rows;

use ratatui::Frame;
use ratatui::layout::{Alignment, Position, Rect};
use ratatui::style::{Color, Modifier};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::app::{App, AttachView, Mode, TextInput};
use super::listing::{DialogListing, FrameLayout, Listing, StatusKind};
use super::theme::Theme;
use crate::text::truncate_with_ellipsis;

pub(super) fn render(f: &mut Frame, state: &App, listing: &Listing, theme: &Theme) {
    let FrameLayout {
        framed,
        filter,
        body,
        footer,
    } = listing.layout;

    // The same fact that `App::prepare` keeps as `dialog_hidden`, read from
    // the listing that this frame draws.
    let dialog_hidden = listing
        .dialog
        .as_ref()
        .is_some_and(|dialog| dialog.height.is_none());

    let dialog_open = listing.dialog.is_some();
    let filter_focused = !dialog_open && matches!(state.mode, Mode::Attach);

    if let Some(filter) = filter {
        render_filter(f, filter, state, dialog_hidden, filter_focused, theme);
    }

    if framed {
        attach::render(f, body, state, listing, !dialog_open, theme);
    } else {
        attach::render_bare(f, body, state, listing, theme);
    }
    if let Some(dialog) = &listing.dialog {
        dialog::render(f, body, state, dialog, theme);
    }

    if let Some((text, kind)) = &listing.status
        && framed
    {
        render_notification(f, body, text, *kind, theme);
    }
    if let Some(footer) = footer {
        render_footer(
            f,
            footer,
            state,
            listing.dialog.as_ref(),
            dialog_hidden,
            theme,
        );
    }
}

/// Builds the list box, with the tab bar and its key hint on the top border,
/// the layout or mode label on the right, and the mode's bindings on the
/// bottom border.
fn list_block(
    area: Rect,
    state: &App,
    dialog: Option<&DialogListing>,
    dialog_hidden: bool,
    view_title: Option<Line<'static>>,
    focused: bool,
    theme: &Theme,
) -> Block<'static> {
    let interior = usize::from(area.width.saturating_sub(2));
    let left = over_border(top_left_title(state, view_title, theme, interior));
    let left_width = left.width();
    let right = over_border(right_title(state, theme));
    let bindings = footer_bindings(state, dialog, dialog_hidden, true);
    let mut block = Block::bordered()
        .border_style(theme.border(focused))
        .title_top(left)
        .title_bottom(over_border(border_hint(&bindings, area.width, theme)).right_aligned());
    // Drop the layout hint before it collides with the tab bar.
    if left_width + right.width() <= interior {
        block = block.title_top(right.right_aligned());
    }
    block
}

/// A title span is drawn over a border cell, so it inherits the border's
/// color and dim modifier. Reset what the span does not set so labels keep
/// their own color instead of turning into the border's primary color.
pub(super) fn over_border(line: Line<'static>) -> Line<'static> {
    Line::from(
        line.spans
            .into_iter()
            .map(|span| {
                let mut style = span.style;
                if style.fg.is_none() {
                    style.fg = Some(Color::Reset);
                }
                if style.bg.is_none() {
                    style.bg = Some(Color::Reset);
                }
                if !style.add_modifier.contains(Modifier::DIM) {
                    style = style.remove_modifier(Modifier::DIM);
                }
                Span::styled(span.content, style)
            })
            .collect::<Vec<_>>(),
    )
}

/// Chip per tab: the selected one is filled with the primary color, the rest
/// sit on grey. The chips sit in the list box border with a gap between them.
fn tab_bar(state: &App, theme: &Theme, spaced: bool) -> Line<'static> {
    let mut spans = Vec::with_capacity(AttachView::ORDER.len() * 2);
    for (index, tab) in AttachView::ORDER.iter().enumerate() {
        if spaced && index > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if *tab == state.view {
            theme.tab_active()
        } else {
            theme.tab_inactive()
        };
        spans.push(Span::styled(format!(" {} ", tab_title(*tab)), style));
    }
    Line::from(spans)
}

/// Tab labels are lowercase for messages, so the chips capitalize the first
/// letter.
fn tab_title(view: AttachView) -> String {
    let label = view.label();
    let mut title: String = label.chars().take(1).flat_map(char::to_uppercase).collect();
    title.push_str(&label[1..]);
    title
}

/// The left side of the top border: the tabs, the arrow hint in attach mode,
/// and then whatever title the view adds.
fn top_left_title(
    state: &App,
    view_title: Option<Line<'static>>,
    theme: &Theme,
    interior: usize,
) -> Line<'static> {
    let line = top_left_line(state, view_title.clone(), theme, true);
    if line.width() <= interior {
        return line;
    }
    top_left_line(state, view_title, theme, false)
}

fn top_left_line(
    state: &App,
    view_title: Option<Line<'static>>,
    theme: &Theme,
    spaced: bool,
) -> Line<'static> {
    let mut line = tab_bar(state, theme, spaced);
    line.spans.insert(0, Span::raw(" "));
    if matches!(state.mode, Mode::Attach) {
        line.spans.push(Span::raw(" "));
        line.spans.push(Span::styled("←/→", theme.key()));
        if spaced {
            line.spans.push(Span::raw(" "));
        }
    }
    if let Some(title) = view_title {
        line.spans.extend(title.spans);
    }
    line
}

/// The right side of the top border: the layout name and its toggle in attach
/// mode, or the mode's name.
fn right_title(state: &App, theme: &Theme) -> Line<'static> {
    match &state.mode {
        Mode::Attach => {
            let layout = match state.layout {
                crate::config::PickerLayout::Compact => "compact",
                crate::config::PickerLayout::Tree => "tree",
            };
            Line::from(vec![
                Span::raw(" "),
                Span::raw(layout.to_owned()),
                Span::raw(" "),
                Span::styled("^v".to_owned(), theme.key()),
                Span::raw(" "),
            ])
        }
        Mode::Forwards(_) => mode_title("forwards", theme),
        Mode::NewSession { .. } => mode_title("new session", theme),
        Mode::NewWindow { .. } => mode_title("new window", theme),
        Mode::Rename { .. } => mode_title("rename", theme),
        Mode::Kill { .. } => mode_title("kill", theme),
    }
}

fn mode_title(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(vec![
        Span::raw(" "),
        Span::styled(text.to_owned(), theme.muted()),
        Span::raw(" "),
    ])
}

/// The bindings, right-aligned in the bottom border with a cell on each side.
fn border_hint(bindings: &[(&str, &str)], width: u16, theme: &Theme) -> Line<'static> {
    let available = usize::from(width).saturating_sub(4);
    let mut line = rows::bindings(bindings, available, theme);
    line.spans.insert(0, Span::raw(" "));
    line.spans.push(Span::raw(" "));
    line
}

/// The key hints for the current mode. A framed list carries them in its
/// bottom border; a bare frame draws them on its last row.
fn footer_bindings(
    state: &App,
    dialog: Option<&DialogListing>,
    dialog_hidden: bool,
    framed: bool,
) -> Vec<(&'static str, &'static str)> {
    if dialog_hidden {
        return vec![("esc", "cancel")];
    }
    let mut items = if let Some(dialog) = dialog {
        let confirm = if state.mode.confirm_waits() {
            ("enter twice", "confirm")
        } else {
            ("enter", "confirm")
        };
        match &state.mode {
            Mode::Rename { input: Some(_), .. } => {
                return vec![("enter", "rename"), ("^u", "clear"), ("esc", "back")];
            }
            Mode::NewSession { .. } => {
                let mut items = vec![confirm];
                if state.servers.len() > 1 {
                    items.push(("tab", "server"));
                }
                if !state.sessions.is_empty() {
                    items.push(("^t", "new window"));
                }
                items.push(("^u", "clear"));
                items.push(("esc", "cancel"));
                items
            }
            Mode::NewWindow { .. } => {
                let mut items = vec![confirm];
                if state.sessions.len() > 1 {
                    items.push(("tab", "session"));
                }
                if !state.servers.is_empty() {
                    items.push(("^n", "new session"));
                }
                items.push(("^u", "clear"));
                items.push(("esc", "cancel"));
                items
            }
            Mode::Rename { input: None, .. } | Mode::Kill { .. } => {
                let mut items = vec![confirm];
                if dialog.choices.len() > 1 {
                    items.push(("tab", "next"));
                    items.push(("s/w/b", "scope"));
                }
                items.push(("esc", "cancel"));
                items
            }
            Mode::Forwards(view) => return forwards::bindings(view).to_vec(),
            Mode::Attach => unreachable!("dialog only opens in modal modes"),
        }
    } else {
        match &state.mode {
            Mode::Forwards(view) => forwards::bindings(view).to_vec(),
            Mode::Attach if state.view == AttachView::Agents => AGENTS_BINDINGS.to_vec(),
            _ => ATTACH_BINDINGS.to_vec(),
        }
    };
    // The arrows and the layout toggle sit on the top border of a framed
    // list, so the bottom border only names the rest.
    if framed {
        items.retain(|&(key, label)| !matches!((key, label), ("←/→", "tab") | ("^v", "layout")));
    }
    items
}

fn input_context(state: &App, dialog_hidden: bool) -> (String, Option<&TextInput>) {
    // A dialog that the frame has no room for takes no Enter, so the box
    // keeps the list's own prompt rather than the dialog's instruction.
    if dialog_hidden {
        return ("Filter: ".to_owned(), Some(&state.attach_input));
    }
    match &state.mode {
        Mode::Attach => ("Filter: ".to_owned(), Some(&state.attach_input)),
        // The dialog draws its own input row, so the filter box only labels it.
        Mode::NewSession { .. } => ("Enter a name, or accept the default".to_owned(), None),
        Mode::NewWindow { .. } => ("Enter a name, or accept the default".to_owned(), None),
        Mode::Rename { input, .. } => {
            if input.is_some() {
                ("Type the new name, then press Enter".to_owned(), None)
            } else {
                (press_enter(state, "rename"), None)
            }
        }
        Mode::Kill { .. } => (press_enter(state, "kill"), None),
        Mode::Forwards(view) => match &view.custom_input {
            Some(_) => ("Type the forward spec, then press Enter".to_owned(), None),
            None => ("Press n to add a -L or -R forward".to_owned(), None),
        },
    }
}

/// The first Enter only acknowledges a cursor that moved by itself.
fn press_enter(state: &App, verb: &str) -> String {
    let times = if state.mode.confirm_waits() {
        " twice"
    } else {
        ""
    };
    format!("Press Enter{times} to {verb} the selection")
}

fn render_filter(
    f: &mut Frame,
    area: Rect,
    state: &App,
    dialog_hidden: bool,
    focused: bool,
    theme: &Theme,
) {
    let block = Block::bordered().border_style(theme.border(focused));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height == 0 || inner.width < 2 {
        return;
    }
    let (prompt, input) = input_context(state, dialog_hidden);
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

/// Draws the notification as a popover in the bottom right corner of the
/// list, one cell inside its border.
fn render_notification(f: &mut Frame, body: Rect, text: &str, kind: StatusKind, theme: &Theme) {
    let style = match kind {
        StatusKind::Info => theme.muted(),
        StatusKind::Error => theme.error(),
    };
    let inner = Rect::new(
        body.x + 1,
        body.y + 1,
        body.width.saturating_sub(2),
        body.height.saturating_sub(2),
    );
    if inner.width < 6 || inner.height < 3 {
        return;
    }
    let max_width = usize::from(inner.width - 2);
    let width = u16::try_from(text.width() + 4)
        .unwrap_or(u16::MAX)
        .min(u16::try_from(max_width).unwrap_or(u16::MAX));
    let text = truncate_with_ellipsis(text, usize::from(width - 4));
    let area = Rect::new(inner.right() - 1 - width, inner.bottom() - 3, width, 3);
    let block = Block::bordered().border_style(style);
    let content = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw(" "),
            Span::styled(text, style),
            Span::raw(" "),
        ])),
        content,
    );
}

fn render_footer(
    f: &mut Frame,
    area: Rect,
    state: &App,
    dialog: Option<&DialogListing>,
    dialog_hidden: bool,
    theme: &Theme,
) {
    let bindings = footer_bindings(state, dialog, dialog_hidden, false);
    let width = area.width.saturating_sub(1);
    let area = Rect { width, ..area };
    f.render_widget(
        Paragraph::new(rows::bindings(&bindings, usize::from(width), theme))
            .alignment(Alignment::Right),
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
pub(super) fn render_buffer(state: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let listing = state.prepare(Rect::new(0, 0, width, height));
    frame_buffer(state, listing.as_ref(), width, height)
}

#[cfg(test)]
fn frame_buffer(
    state: &App,
    listing: Option<&Listing>,
    width: u16,
    height: u16,
) -> ratatui::buffer::Buffer {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    let theme = Theme::colored();
    terminal
        .draw(|frame| {
            if let Some(listing) = listing {
                render(frame, state, listing, &theme);
            }
        })
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

#[cfg(test)]
pub(super) fn render_rows(state: &mut App, width: u16, height: u16) -> Vec<TestRow> {
    buffer_rows(&render_buffer(state, width, height))
}

#[cfg(test)]
fn buffer_rows(buffer: &ratatui::buffer::Buffer) -> Vec<TestRow> {
    use ratatui::style::Color;

    let (width, height) = (buffer.area.width, buffer.area.height);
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
pub(super) fn render_text(state: &mut App, width: u16, height: u16) -> Vec<String> {
    row_texts(&render_rows(state, width, height))
}

/// The frame as a painter draws it from the listing it was given, if any.
#[cfg(test)]
pub(super) fn frame_text(
    state: &App,
    listing: Option<&Listing>,
    width: u16,
    height: u16,
) -> Vec<String> {
    row_texts(&buffer_rows(&frame_buffer(state, listing, width, height)))
}

const AGENTS_BINDINGS: &[(&str, &str)] = &[
    ("←/→", "tab"),
    ("^g", "windows"),
    ("^v", "layout"),
    ("^n", "new session"),
    ("^t", "new window"),
    ("^r", "rename"),
    ("^k", "kill"),
    ("^f", "forwards"),
    ("esc", "back"),
];

const ATTACH_BINDINGS: &[(&str, &str)] = &[
    ("←/→", "tab"),
    ("^g", "agents"),
    ("^v", "layout"),
    ("^n", "new session"),
    ("^t", "new window"),
    ("^r", "rename"),
    ("^k", "kill"),
    ("^f", "forwards"),
    ("esc", "quit"),
];

#[cfg(test)]
mod tests {
    use super::super::app::{sample_fixture, send_key};
    use super::{frame_text, render_buffer, render_text};
    use crate::picker::app::{App, Feedback, Mode};
    use crate::picker::forwards::ForwardsView;
    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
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
        use ratatui::style::Modifier;

        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        state.active_forwards_count = 2;
        let buffer = render_buffer(&mut state, 80, 12);

        // Selected tab is filled with the primary color, the other sits on
        // grey, both in the list box top border without the border's dim.
        let (x, y) = cell_of(&buffer, "Windows");
        assert_eq!(buffer[(x, y)].fg, Color::Black);
        assert_eq!(buffer[(x, y)].bg, Color::Cyan);
        assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));
        let (x, y) = cell_of(&buffer, "Agents");
        assert_eq!(buffer[(x, y)].fg, Color::Black);
        assert_eq!(buffer[(x, y)].bg, Color::Gray);
        assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));

        // Layout name and its toggle sit at the right of the top border. The
        // label keeps the accent color while only the key is bold.
        let (x, y) = cell_of(&buffer, "compact");
        assert_eq!(buffer[(x, y)].fg, Color::Reset);
        assert!(!buffer[(x, y)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));
        let (x, y) = cell_of(&buffer, "^v");
        assert_eq!(buffer[(x, y)].fg, Color::Cyan);
        assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));

        // The bottom border keeps hint labels in their muted color and only
        // keys in the primary one.
        let (x, y) = cell_of(&buffer, "^g");
        assert_eq!(buffer[(x, y)].fg, Color::Cyan);
        assert!(buffer[(x, y)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(x, y)].modifier.contains(Modifier::DIM));
        let (x, y) = cell_of(&buffer, "agents");
        assert_eq!(buffer[(x, y)].fg, Color::Reset);
        assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
        assert!(!buffer[(x, y)].modifier.contains(Modifier::BOLD));
        // The forwards count no longer has a badge.
        let screen = render_text(&mut state, 80, 12).join("\n");
        assert!(
            !screen.contains("forwards active") && !screen.contains("fwd"),
            "{screen}"
        );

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
    fn busy_text_reaches_the_notification() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        state.set_feedback(Feedback {
            text: "Closed forward".to_owned(),
            is_error: false,
        });
        state.set_busy("Starting forward…");
        let text = render_text(&mut state, 100, 30).join("\n");
        assert!(text.contains("Starting forward…"), "{text}");
        assert!(!text.contains("Closed forward"), "{text}");

        state.clear_busy();
        let text = render_text(&mut state, 100, 30).join("\n");
        assert!(!text.contains("Starting forward…"), "{text}");
        assert!(text.contains("Closed forward"), "{text}");
    }

    /// The terminal can shrink after the listing was derived and before it is
    /// drawn. The resize event then repaints it, so this frame only has to
    /// survive.
    #[test]
    fn a_listing_for_a_larger_terminal_does_not_panic() {
        for key in [None, Some('k'), Some('r'), Some('n'), Some('f')] {
            let (targets, sessions, servers) = sample_fixture();
            let mut state = App::new(targets, sessions, servers);
            if key == Some('f') {
                state.mode = Mode::Forwards(Box::new(ForwardsView::new(
                    0,
                    "local".to_owned(),
                    "session:1".to_owned(),
                    "work".to_owned(),
                    None,
                )));
            } else if let Some(key) = key {
                send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            }
            let listing = state.prepare(Rect::new(0, 0, 100, 30)).expect("listing");
            assert_eq!(listing.dialog.is_some(), key.is_some());
            for (width, height) in [(60, 12), (23, 8), (8, 2), (1, 1)] {
                frame_text(&state, Some(&listing), width, height);
            }
        }
    }

    #[test]
    fn renders_the_frame() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let text = render_text(&mut state, 80, 16);
        assert!(text.iter().any(|line| line.contains("Filter:")));
        let top = text
            .iter()
            .find(|line| line.contains("Windows"))
            .expect("list box top border");
        assert!(top.contains("Agents"), "{top}");
        assert!(top.starts_with("┌  Windows"), "{top}");
        assert!(top.contains("Agents  ←/→"), "{top}");
        assert!(top.contains("compact"), "{top}");
        assert!(top.contains("^v"), "{top}");
        assert!(text.iter().any(|line| line.contains("[office] api")));
    }

    #[test]
    fn dialog_focus_border_prompt_and_hints_match_frame_style() {
        use ratatui::style::Modifier;

        let (mut targets, mut sessions, mut servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
        send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
        send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL);
        let buffer = render_buffer(&mut state, 80, 18);

        // Background filter border drops accent color while the dialog holds focus.
        assert_eq!(buffer[(0, 1)].fg, Color::Reset);
        assert!(buffer[(0, 1)].modifier.contains(Modifier::DIM));

        // Dialog title border uses accent Cyan, and its Name: prompt matches Filter:.
        let (title_x, title_y) = (4..buffer.area.height)
            .find_map(|y| {
                let row: String = (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect();
                let index = row.find(" New session ")?;
                Some((u16::try_from(row[..index].chars().count()).unwrap_or(0), y))
            })
            .expect("dialog title row");
        assert_eq!(buffer[(title_x - 1, title_y)].fg, Color::Cyan);
        let (name_x, name_y) = cell_of(&buffer, "Name: ");
        assert_eq!(buffer[(name_x, name_y)].fg, Color::Cyan);

        // Dialog hint keys are bold Cyan, and their labels stay muted.
        let (enter_x, enter_y) = cell_of(&buffer, "enter create");
        assert_eq!(buffer[(enter_x, enter_y)].fg, Color::Cyan);
        assert!(buffer[(enter_x, enter_y)].modifier.contains(Modifier::BOLD));
        assert!(!buffer[(enter_x, enter_y)].modifier.contains(Modifier::DIM));
        let (create_x, create_y) = cell_of(&buffer, "create");
        assert_eq!(buffer[(create_x, create_y)].fg, Color::Reset);
        assert!(
            buffer[(create_x, create_y)]
                .modifier
                .contains(Modifier::DIM)
        );

        // Fallback warning prefix renders in Yellow.
        targets.pop();
        sessions.pop();
        servers.pop();
        state.apply_server_update(targets, sessions, servers, None, false);
        let buffer = render_buffer(&mut state, 80, 18);
        let (warn_x, warn_y) = cell_of(&buffer, "server gone");
        assert_eq!(buffer[(warn_x, warn_y)].fg, Color::Yellow);
    }

    /// The columns of the `├───┤` rule on row `y`, when that row is a rule.
    fn rule_columns(buffer: &Buffer, y: u16) -> Option<(u16, u16)> {
        let cells: Vec<&str> = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol())
            .collect();
        let left = cells.iter().position(|cell| *cell == "├")?;
        let right = cells.iter().rposition(|cell| *cell == "┤")?;
        if right <= left || !cells[left + 1..right].iter().all(|cell| *cell == "─") {
            return None;
        }
        Some((left as u16, right as u16))
    }

    #[test]
    fn dialog_draws_its_hint_in_the_bottom_border() {
        use ratatui::style::Modifier;

        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
        send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL);
        let buffer = render_buffer(&mut state, 80, 18);
        let (name_x, name_y) = cell_of(&buffer, "Name: ");
        let (hint_x, hint_y) = cell_of(&buffer, "enter create");
        // The hint shares the border row right below the name box.
        assert_eq!(hint_y, name_y + 1);
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, hint_y)].symbol().to_owned())
            .collect();
        let chars: Vec<char> = row.chars().collect();
        let corner = u16::try_from(chars.iter().position(|&c| c == '└').expect("dialog corner"))
            .unwrap_or(0);
        let end = chars[usize::from(corner)..]
            .iter()
            .position(|&c| c == '┘')
            .expect("dialog right corner")
            + usize::from(corner);
        let dialog: String = chars[usize::from(corner)..=end].iter().collect();
        // The hint ends one border cell before the right corner, with a space
        // between the text and that cell.
        assert!(dialog.ends_with("esc cancel ─┘"), "{dialog}");
        assert!(
            dialog.contains(" enter create · tab server · esc cancel ─┘"),
            "{dialog}"
        );
        assert_eq!(buffer[(hint_x - 1, hint_y)].symbol(), " ");
        // The rows sit on the title's column, one padding cell after the
        // corner, so "Name: " starts under "New session".
        let title_y = (0..hint_y)
            .find(|&y| buffer[(corner, y)].symbol() == "┌")
            .expect("dialog title row");
        assert_eq!(buffer[(corner + 1, title_y)].symbol(), " ");
        assert_eq!(buffer[(corner + 2, title_y)].symbol(), "N");
        assert_eq!(name_x, corner + 2);
        assert_eq!(buffer[(corner + 1, title_y + 1)].symbol(), " ");
        assert_eq!(buffer[(corner + 2, title_y + 1)].symbol(), "[");
        assert_eq!(buffer[(hint_x, hint_y)].fg, Color::Cyan);
        assert!(buffer[(hint_x, hint_y)].modifier.contains(Modifier::BOLD));
        let dot_x = (hint_x..buffer.area.width)
            .find(|&x| buffer[(x, hint_y)].symbol() == "·")
            .expect("separator between hints");
        assert!(buffer[(dot_x, hint_y)].modifier.contains(Modifier::DIM));

        // Only the name box is set off from the list by a rule.
        let (left, right) = rule_columns(&buffer, name_y - 1).expect("rule above the name box");
        assert_eq!(buffer[(left, name_y - 2)].symbol(), "│");
        assert_eq!(buffer[(right, name_y - 2)].symbol(), "│");
        assert_eq!(buffer[(left, name_y)].symbol(), "│");
        assert_eq!(buffer[(right, name_y)].symbol(), "│");
        assert_eq!(buffer[(left, name_y - 1)].fg, Color::Cyan);

        // A dialog with no name box keeps its hint in the border below the list.
        let mut state = App::new(targets, sessions, servers);
        send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let buffer = render_buffer(&mut state, 80, 18);
        let (_, hint_y) = cell_of(&buffer, "enter kill");
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, hint_y)].symbol().to_owned())
            .collect();
        assert!(row.contains('└') && row.contains('┘'), "{row}");
        assert!(row.contains("esc cancel ─┘"), "{row}");
        assert!(
            !(0..buffer.area.height).any(|y| rule_columns(&buffer, y).is_some()),
            "no rule without a name box"
        );
    }

    #[test]
    fn forwards_modal_uses_consistent_header_focus_and_row_styles() {
        use crate::forward::tunnel::{ForwardEntry, ForwardState};
        use crate::session::{ListeningPort, TunnelFlavor};
        use ratatui::style::Modifier;

        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let mut view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            Some("block:1".to_owned()),
        );
        view.apply_loaded(
            vec![
                ForwardEntry {
                    server: Some("local".to_owned()),
                    session_id: "session:1".to_owned(),
                    session_label: "work".to_owned(),
                    block_id: "block:f1".to_owned(),
                    state: ForwardState::Active,
                    flavor: TunnelFlavor::Dial,
                    ssh_agent: false,
                    client: None,
                    listen: Some("127.0.0.1:8080".to_owned()),
                    connect: Some("127.0.0.1:3000".to_owned()),
                    connections: 1,
                    owned_locally: true,
                },
                ForwardEntry {
                    server: Some("local".to_owned()),
                    session_id: "session:1".to_owned(),
                    session_label: "work".to_owned(),
                    block_id: "block:f2".to_owned(),
                    state: ForwardState::Away,
                    flavor: TunnelFlavor::Listen,
                    ssh_agent: false,
                    client: None,
                    listen: Some("0.0.0.0:9000".to_owned()),
                    connect: Some("127.0.0.1:4000".to_owned()),
                    connections: 0,
                    owned_locally: false,
                },
                ForwardEntry {
                    server: Some("local".to_owned()),
                    session_id: "session:1".to_owned(),
                    session_label: "work".to_owned(),
                    block_id: "block:f3".to_owned(),
                    state: ForwardState::Orphaned,
                    flavor: TunnelFlavor::Listen,
                    ssh_agent: true,
                    client: None,
                    listen: Some("remote.sock".to_owned()),
                    connect: Some("agent.sock".to_owned()),
                    connections: 0,
                    owned_locally: false,
                },
            ],
            vec![ListeningPort {
                port: 3000,
                address: "127.0.0.1".to_owned(),
                protocol: "tcp".to_owned(),
                pid: None,
                process_label: Some("node".to_owned()),
            }],
            None,
        );
        state.mode = Mode::Forwards(Box::new(view));

        let buffer = render_buffer(&mut state, 80, 18);
        // The list behind the modal keeps its selected tab.
        let (x, y) = cell_of(&buffer, "Windows");
        assert_eq!(buffer[(x, y)].fg, Color::Black);
        assert_eq!(buffer[(x, y)].bg, Color::Cyan);
        let (x, y) = cell_of(&buffer, "Agents");
        assert_eq!(buffer[(x, y)].bg, Color::Gray);
        // The list stays behind the modal, and its border names the mode.
        let screen = render_text(&mut state, 80, 18).join("\n");
        assert!(screen.contains("[office] api / 1 nvim"), "{screen}");
        let (x, y) = cell_of(&buffer, "forwards");
        assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
        // The modal border is accent Cyan and its title names the host and
        // session it acts on.
        let (x, y) = cell_of(&buffer, "Forwards [local] work");
        assert_eq!(buffer[(x - 2, y)].symbol(), "┌");
        assert_eq!(buffer[(x - 2, y)].fg, Color::Cyan);
        assert!(x > 2, "the modal should not fill the frame");
        // The filter box is unfocused while browsing.
        let (tx, ty) = cell_of(&buffer, "Press n to add a -L or -R forward");
        assert!(buffer[(tx, ty)].modifier.contains(Modifier::DIM));
        assert_eq!(buffer[(0, 0)].fg, Color::Reset);
        // Status colors reflect forward state.
        let (x, y) = cell_of(&buffer, "active · 1 conn · local");
        assert_eq!(buffer[(x, y)].fg, Color::Green);
        let (x, y) = cell_of(&buffer, "away · 0 conns");
        assert_eq!(buffer[(x, y)].fg, Color::Yellow);
        let (x, y) = cell_of(&buffer, "orphaned · 0 conns");
        assert_eq!(buffer[(x, y)].fg, Color::Red);
        // Forwarded port badge renders in Green.
        let (x, y) = cell_of(&buffer, "forwarded");
        assert_eq!(buffer[(x, y)].fg, Color::Green);

        // Opening custom input keeps the modal in front and moves the input
        // into its own box.
        send_key(&mut state, KeyCode::Char('n'), KeyModifiers::NONE);
        let buffer = render_buffer(&mut state, 80, 18);
        assert_eq!(buffer[(0, 0)].fg, Color::Reset);
        assert!(buffer[(0, 0)].modifier.contains(Modifier::DIM));
        let (x, y) = cell_of(&buffer, "Forward spec: ");
        assert_eq!(buffer[(x, y)].fg, Color::Cyan);
        let (x, y) = cell_of(&buffer, "Type the forward spec, then press Enter");
        assert!(buffer[(x, y)].modifier.contains(Modifier::DIM));
    }

    #[test]
    fn a_narrow_box_title_drops_the_layout_hint_before_the_tabs() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let buffer = render_buffer(&mut state, 24, 8);
        let (_, y) = cell_of(&buffer, "Windows");
        assert_eq!(y, 3);
        cell_of(&buffer, "Agents");
        let screen = render_text(&mut state, 24, 8).join("\n");
        assert!(!screen.contains("compact"), "{screen}");
        // Wide enough, the layout hint shares the border with the tabs.
        let screen = render_text(&mut state, 38, 12).join("\n");
        assert!(
            screen.contains("Agents") && screen.contains("compact"),
            "{screen}"
        );
    }

    #[test]
    fn the_border_hint_aligns_with_the_layout_hint() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let buffer = render_buffer(&mut state, 80, 18);
        let y = buffer.area.height - 1;
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, y)].symbol().to_owned())
            .collect();
        // Skip the right corner cell so the trailing padding cell shows.
        let last = (0..buffer.area.width - 1)
            .rev()
            .find(|&x| buffer[(x, y)].symbol() != " ")
            .expect("border hint");
        assert_eq!(last, buffer.area.width - 3, "{row}");
        // The layout hint on the top border ends on the same column.
        let top_last = (0..buffer.area.width - 1)
            .rev()
            .find(|&x| buffer[(x, 3)].symbol() != " ")
            .expect("layout hint");
        assert_eq!(last, top_last, "{row}");
    }

    #[test]
    fn notification_is_a_popover_in_the_bottom_right_of_the_list() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        state.set_feedback(Feedback {
            text: "Port forward restored".to_owned(),
            is_error: false,
        });
        let buffer = render_buffer(&mut state, 80, 18);
        // The list body spans rows 3..17 with its border, so the popover
        // ends on row 16, one column inside the right border.
        let width = u16::try_from("Port forward restored".len() + 4).expect("dialog width");
        let left = 80 - 2 - width;
        let top = 14;
        assert_eq!(buffer[(left, top)].symbol(), "┌");
        assert_eq!(buffer[(left + width - 1, top)].symbol(), "┐");
        assert_eq!(buffer[(left, top + 2)].symbol(), "└");
        assert_eq!(buffer[(left + width - 1, top + 2)].symbol(), "┘");
        assert_eq!(buffer[(78, top + 1)].symbol(), " ");
        assert_eq!(buffer[(79, top + 1)].symbol(), "│");
        let (x, y) = cell_of(&buffer, "Port forward restored");
        assert_eq!((x, y), (left + 2, top + 1));
        assert_eq!(buffer[(x, y)].fg, Color::Reset);
    }

    #[test]
    fn a_long_notification_stays_inside_the_list_border() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let message = "x".repeat(200);
        state.set_busy(&message);
        let buffer = render_buffer(&mut state, 40, 12);
        // The list inner area is 38 columns wide, so the popover takes 36
        // columns with one margin column on each side.
        assert_eq!(buffer[(2, 8)].symbol(), "┌");
        assert_eq!(buffer[(37, 8)].symbol(), "┐");
        assert_eq!(buffer[(38, 9)].symbol(), " ");
        assert_eq!(buffer[(39, 9)].symbol(), "│");
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 9)].symbol().to_owned())
            .collect();
        assert!(row.contains('…'), "{row}");
    }

    #[test]
    fn footer_bindings_match_active_mode_and_selection() {
        use crate::forward::tunnel::{ForwardEntry, ForwardState};
        use crate::session::{ListeningPort, TunnelFlavor};

        let footer_of = |state: &mut App| {
            let rows = render_text(state, 100, 18);
            let row = rows.last().cloned().unwrap_or_default();
            row.trim_start_matches(['└', '─', ' '])
                .trim_end_matches([' ', '┘'])
                .to_owned()
        };

        // NewSession with 2 servers vs 1 server.
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
        send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL);
        let footer = footer_of(&mut state);
        assert!(footer.contains("tab server"), "{footer}");
        assert!(footer.contains("^t new window"), "{footer}");

        let one_server = vec![servers[0].clone()];
        let one_session = vec![sessions[0].clone()];
        let one_target = vec![targets[0].clone()];
        let mut state = App::new(one_target.clone(), one_session.clone(), one_server.clone());
        send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL);
        let footer = footer_of(&mut state);
        assert!(!footer.contains("tab server"), "{footer}");
        assert!(footer.contains("^t new window"), "{footer}");

        // NewWindow with 2 sessions vs 1 session.
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
        send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL);
        let footer = footer_of(&mut state);
        assert!(footer.contains("tab session"), "{footer}");
        assert!(footer.contains("^n new session"), "{footer}");

        let mut state = App::new(one_target, one_session, one_server);
        send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL);
        let footer = footer_of(&mut state);
        assert!(!footer.contains("tab session"), "{footer}");
        assert!(footer.contains("^n new session"), "{footer}");

        // Rename step 1 advertises scope shortcuts; step 2 shows input bindings.
        let (targets, sessions, servers) = super::super::app::split_fixture();
        let mut state = App::new(targets, sessions, servers);
        send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL);
        let footer = footer_of(&mut state);
        assert!(footer.contains("s/w/b scope"), "{footer}");
        send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        let footer = footer_of(&mut state);
        assert_eq!(footer, "enter rename · ^u clear · esc back");

        // Forwards view footers: openable forward, unforwarded port, custom input, empty.
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let mut view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            Some("block:1".to_owned()),
        );
        view.apply_loaded(
            vec![ForwardEntry {
                server: Some("local".to_owned()),
                session_id: "session:1".to_owned(),
                session_label: "work".to_owned(),
                block_id: "block:f1".to_owned(),
                state: ForwardState::Active,
                flavor: TunnelFlavor::Dial,
                ssh_agent: false,
                client: None,
                listen: Some("127.0.0.1:8080".to_owned()),
                connect: Some("127.0.0.1:3000".to_owned()),
                connections: 0,
                owned_locally: true,
            }],
            vec![ListeningPort {
                port: 5173,
                address: "127.0.0.1".to_owned(),
                protocol: "tcp".to_owned(),
                pid: None,
                process_label: None,
            }],
            None,
        );
        state.mode = Mode::Forwards(Box::new(view));
        let footer = footer_of(&mut state);
        assert!(
            footer.contains("o open") && footer.contains("d close"),
            "{footer}"
        );
        assert!(!footer.contains("enter forward"), "{footer}");

        send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
        let footer = footer_of(&mut state);
        assert!(
            footer.contains("enter forward") && footer.contains("o open"),
            "{footer}"
        );
        assert!(!footer.contains("d close"), "{footer}");

        send_key(&mut state, KeyCode::Char('n'), KeyModifiers::NONE);
        let footer = footer_of(&mut state);
        assert_eq!(footer, "enter start · ^u clear · esc cancel");

        // Empty forwards list omits Enter/o/d.
        let mut empty_view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            None,
        );
        empty_view.apply_loaded(Vec::new(), Vec::new(), None);
        state.mode = Mode::Forwards(Box::new(empty_view));
        let footer = footer_of(&mut state);
        assert_eq!(footer, "n custom · a ssh-agent · r refresh · esc close");
    }
}
