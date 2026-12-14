use std::cmp::Reverse;
use std::collections::HashMap;

use fuzzy_matcher::FuzzyMatcher;
use ratatui::layout::{Constraint, Layout, Rect};

use super::forwards::ForwardsView;
use super::state::{AttachView, ManageChoice, Mode, PickerState};
use super::tree::{
    ManageTreeLine, SessionTreeLine, TreeLine, build_manage_tree_lines, build_session_tree_lines,
    build_tree_lines,
};
use crate::config::PickerLayout;
use crate::forward::tunnel::ForwardEntry;

/// Everything about one frame that follows from the picker state and the
/// terminal size, so key handling and drawing cannot disagree about it.
pub(super) struct Listing {
    pub(super) layout: FrameLayout,
    pub(super) rows: Vec<TreeLine>,
    /// Target index and matched character positions, in list order.
    pub(super) matches: Vec<(usize, Vec<usize>)>,
    /// First row of `rows` on screen.
    pub(super) first: usize,
    pub(super) selected_row: Option<usize>,
    /// Set while a dialog is open.
    pub(super) dialog: Option<DialogListing>,
    /// Set while the forwards tab is open.
    pub(super) forwards: Option<ForwardsListing>,
}

pub(super) struct DialogListing {
    /// The scopes a kill or rename dialog offers; empty for the other dialogs.
    pub(super) choices: Vec<ManageChoice>,
    /// First row of the dialog's list on screen.
    pub(super) first: usize,
}

pub(super) struct ForwardsListing {
    pub(super) entries: Vec<ForwardsLine>,
    /// First row of `entries` on screen.
    pub(super) first: usize,
}

pub(super) enum ForwardsLine {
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

impl Listing {
    pub(super) fn of(app: &PickerState, area: Rect) -> Option<Self> {
        let layout = layout(area, app.has_status())?;
        let matches = ranked_matches(app);
        // Forwards are host-level facts: they only make sense next to the windows
        // tab, and a filtered list is about the windows that matched.
        let host_forwards: &[(usize, ForwardEntry)] =
            if app.view == AttachView::All && app.attach_input.text().is_empty() {
                &app.forwards
            } else {
                &[]
            };
        let mut rows = build_tree_lines(
            &matches,
            &app.targets,
            &app.sessions,
            &app.servers,
            host_forwards,
        );
        if !is_nested(app) {
            rows.retain(|row| !matches!(row, TreeLine::Host { .. } | TreeLine::Session { .. }));
        }
        let is_selected = |row: &TreeLine| matches!(row, TreeLine::Target { match_pos, .. } if *match_pos == app.attach_selected);
        let selected_row = rows.iter().position(is_selected);
        let visible = usize::from(if layout.framed {
            // The framed list sits inside a border.
            layout.body.height.saturating_sub(2)
        } else {
            layout.body.height
        });
        // A list that is not drawn keeps its origin, so scrolling stays sticky
        // across a short frame, a hint in place of the rows, or a visit to the
        // forwards tab.
        let hint_only =
            app.targets.is_empty() || (app.view == AttachView::Agents && !app.has_agents());
        let hidden = visible == 0 || hint_only || matches!(app.mode, Mode::Forwards(_));
        let first = if hidden {
            app.attach_first
        } else {
            scroll_tree_rows(
                app.attach_first,
                &rows,
                visible,
                |row| matches!(row, TreeLine::Target { .. }),
                is_selected,
            )
        };
        let dialog = dialog_listing(app, layout.body);
        let forwards = match &app.mode {
            Mode::Forwards(view) => Some(forwards_listing(view, visible)),
            _ => None,
        };
        Some(Self {
            layout,
            rows,
            matches,
            first,
            selected_row,
            dialog,
            forwards,
        })
    }
}

/// The tree layout is grouping by definition, so it keeps the headings; the flat
/// layout drops them because every row carries its own server and session prefix
/// instead. A query flattens the tree, since its matches are ranked by score.
pub(super) fn is_nested(app: &PickerState) -> bool {
    app.layout == PickerLayout::Tree && app.attach_input.text().is_empty()
}

pub(super) fn ranked_matches(app: &PickerState) -> Vec<(usize, Vec<usize>)> {
    let pattern = app.attach_input.text();
    let agents_only = app.view == AttachView::Agents;
    let mut ranked: Vec<_> = app
        .labels
        .iter()
        .enumerate()
        .filter(|&(index, _)| !agents_only || app.targets[index].is_agent())
        .filter_map(|(index, label)| {
            app.matcher
                .fuzzy_indices(label, &pattern)
                .map(|(score, indices)| {
                    let status_rank = if agents_only {
                        app.targets[index].status_rank()
                    } else {
                        0
                    };
                    (Reverse(score), status_rank, index, indices)
                })
        })
        .collect();
    if agents_only && is_nested(app) {
        // Group by host and session for the tree view while floating the
        // highest-priority host, session, and agent to the top.
        let mut host_rank: HashMap<usize, u8> = HashMap::new();
        let mut session_rank: HashMap<usize, u8> = HashMap::new();
        for &(_, status_rank, index, _) in &ranked {
            let target = &app.targets[index];
            host_rank
                .entry(target.server_index)
                .and_modify(|rank| *rank = (*rank).min(status_rank))
                .or_insert(status_rank);
            session_rank
                .entry(target.session_index)
                .and_modify(|rank| *rank = (*rank).min(status_rank))
                .or_insert(status_rank);
        }
        ranked.sort_unstable_by_key(|&(_, status_rank, index, _)| {
            let target = &app.targets[index];
            (
                host_rank[&target.server_index],
                target.server_index,
                session_rank[&target.session_index],
                target.session_index,
                status_rank,
                index,
            )
        });
    } else {
        ranked.sort_unstable_by_key(|&(score, status_rank, index, _)| (score, status_rank, index));
    }
    ranked
        .into_iter()
        .map(|(_, _, index, indices)| (index, indices))
        .collect()
}

fn dialog_listing(app: &PickerState, body: Rect) -> Option<DialogListing> {
    let mut choices = Vec::new();
    // `anchor` is a heading row that scrolling must not leave above the list.
    let (first, rows, selected, anchor, has_input) = match &app.mode {
        Mode::NewSession {
            server_index,
            first,
            ..
        } => (*first, app.servers.len(), *server_index, None, true),
        // With one session there is nothing to pick: a hint replaces the list.
        Mode::NewWindow { first, .. } if app.sessions.len() <= 1 => {
            (*first, FIXED_DIALOG_ROWS, 0, None, true)
        }
        Mode::NewWindow {
            session_index,
            first,
            ..
        } => {
            let lines = build_session_tree_lines(&app.sessions);
            let selected = lines.iter().position(|line| {
                matches!(line, SessionTreeLine::Session { index, .. } if index == session_index)
            });
            let anchor = lines
                .iter()
                .rposition(|line| matches!(line, SessionTreeLine::Host { .. }));
            (*first, lines.len(), selected.unwrap_or(0), anchor, true)
        }
        Mode::Rename {
            selected,
            first,
            input,
            ..
        } => {
            choices = manage_choices(app, false);
            if input.is_some() {
                // Only the picked scope is listed above the name box.
                (*first, FIXED_DIALOG_ROWS, 0, None, true)
            } else {
                let (rows, selected, anchor) = manage_rows(&choices, *selected);
                (*first, rows, selected, anchor, false)
            }
        }
        Mode::Kill {
            selected, first, ..
        } => {
            choices = manage_choices(app, true);
            let (rows, selected, anchor) = manage_rows(&choices, *selected);
            (*first, rows, selected, anchor, false)
        }
        Mode::Attach | Mode::Forwards(_) => return None,
    };
    // A dialog that does not fit is not drawn, so it keeps its origin.
    let first = match dialog_list_height(body, rows, has_input) {
        Some(height) => {
            let visible = usize::from(height);
            let mut first = scroll_first(first, selected, visible);
            if let Some(anchor) = anchor {
                first = first.min(anchor);
            }
            first.min(rows.saturating_sub(visible))
        }
        None => first,
    };
    Some(DialogListing { choices, first })
}

/// The view draws these rebuilt choices, while Enter acts on the copy that
/// `Mode` took when the dialog opened. That is safe only because discovery is
/// deferred while a dialog is open, until Task 8 removes the copy.
fn manage_choices(app: &PickerState, for_kill: bool) -> Vec<ManageChoice> {
    app.build_manage_choices(for_kill)
        .map(|(choices, _)| choices)
        .unwrap_or_default()
}

/// The row count of the manage tree, the row of the selected choice, and the
/// last host heading.
fn manage_rows(choices: &[ManageChoice], selected: usize) -> (usize, usize, Option<usize>) {
    let lines = build_manage_tree_lines(choices);
    let selected_row = lines.iter().position(
        |line| matches!(line, ManageTreeLine::Choice { index, .. } if *index == selected),
    );
    let anchor = lines
        .iter()
        .rposition(|line| matches!(line, ManageTreeLine::Host { .. }));
    (lines.len(), selected_row.unwrap_or(0), anchor)
}

/// Rows of list in a dialog with nothing to pick: the New window hint, or the
/// scope being renamed.
pub(super) const FIXED_DIALOG_ROWS: usize = 1;

/// Rows around a dialog's list: two borders, the hint line, and the name box.
pub(super) fn dialog_chrome(has_input: bool) -> u16 {
    2 + u16::from(has_input) + 1
}

/// Rows of list a dialog over `area` shows, or `None` when it does not fit.
pub(super) fn dialog_list_height(area: Rect, rows: usize, has_input: bool) -> Option<u16> {
    let chrome = dialog_chrome(has_input);
    if area.width < 16 || area.height < chrome + 1 {
        return None;
    }
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    Some(rows.min(area.height - chrome).max(1))
}

fn forwards_listing(view: &ForwardsView, visible: usize) -> ForwardsListing {
    // A hint replaces the list while it loads.
    if view.loading {
        return ForwardsListing {
            entries: Vec::new(),
            first: view.first,
        };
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

    let first = if visible == 0 {
        view.first
    } else {
        scroll_tree_rows(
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
        )
    };
    ForwardsListing { entries, first }
}

/// Scrolls no further than needed to show the selected row, and pulls the
/// unselectable rows above it (its headings) into view when they fit.
fn scroll_tree_rows<T>(
    mut first: usize,
    lines: &[T],
    visible: usize,
    is_selectable: impl Fn(&T) -> bool,
    is_selected: impl Fn(&T) -> bool,
) -> usize {
    if visible == 0 || lines.len() <= visible {
        return 0;
    }
    let Some(sel_row) = lines.iter().position(is_selected) else {
        return 0;
    };
    let mut group_start = sel_row;
    while group_start > 0 && !is_selectable(&lines[group_start - 1]) {
        group_start -= 1;
    }
    if sel_row >= first + visible {
        first = (sel_row + 1).saturating_sub(visible);
    }
    if group_start < first {
        first = group_start.max((sel_row + 1).saturating_sub(visible));
    }
    first.min(lines.len().saturating_sub(visible))
}

fn scroll_first(first: usize, selected: usize, visible: usize) -> usize {
    first
        .min(selected)
        .max((selected + 1).saturating_sub(visible))
}

pub(super) struct FrameLayout {
    pub(super) framed: bool,
    pub(super) header: Option<Rect>,
    pub(super) filter: Option<Rect>,
    pub(super) body: Rect,
    pub(super) status: Option<Rect>,
    pub(super) footer: Rect,
}

pub(super) fn layout(area: Rect, has_status: bool) -> Option<FrameLayout> {
    if area.width < 8 || area.height < 2 {
        return None;
    }
    // Below this size the frame keeps only the list and the footer so the
    // picker still shows something instead of an empty screen.
    let framed = area.height >= 8 && area.width >= 24;
    let show_status = framed && has_status;
    let mut constraints = Vec::new();
    if framed {
        constraints.push(Constraint::Length(1));
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Min(1));
    if show_status {
        constraints.push(Constraint::Length(1));
    }
    constraints.push(Constraint::Length(1));
    let rects = Layout::vertical(constraints).split(area);
    let mut areas = rects.iter().copied();
    let mut next = || areas.next().expect("one area per constraint");
    let header = framed.then(&mut next);
    let filter = framed.then(&mut next);
    let body = next();
    let status = show_status.then(&mut next);
    let footer = next();
    Some(FrameLayout {
        framed,
        header,
        filter,
        body,
        status,
        footer,
    })
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::layout::Rect;

    use super::layout;
    use crate::config::PickerLayout;
    use crate::picker::forwards::ForwardsView;
    use crate::picker::model::{ProgramState, SessionChoice, Target, test_target};
    use crate::picker::state::{
        Feedback, Mode, PickerState, sample_fixture, split_fixture, type_text,
    };
    use crate::picker::tree::TreeLine;
    use crate::picker::view::{render_rows, row_selected};
    use crate::session::ListeningPort;

    /// Framed, with room for seven rows inside the list border.
    const SEVEN_ROWS: Rect = Rect::new(0, 0, 100, 14);

    fn long_targets(name: &str) -> Vec<Target> {
        (0..20)
            .map(|index| {
                let label = format!("[local] {name} / {index}");
                test_target(0, 0, &label, "session:1", &format!("block:{index}"))
            })
            .collect()
    }

    fn long_list(targets: Vec<Target>) -> PickerState {
        let (_, sessions, servers) = sample_fixture();
        PickerState::new(targets, sessions, servers)
    }

    fn press(app: &mut PickerState, code: KeyCode, modifiers: KeyModifiers) {
        assert_eq!(app.handle_key(code, modifiers), None);
    }

    fn origin(app: &mut PickerState, area: Rect) -> usize {
        app.prepare(area).expect("listing").first
    }

    /// Scrolls partway down a long list, refreshes it to `targets`, and returns
    /// the origin of the next frame.
    fn origin_after_refresh(app: &mut PickerState, targets: Vec<Target>) -> usize {
        origin(app, SEVEN_ROWS);
        for _ in 0..12 {
            press(app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(origin(app, SEVEN_ROWS), 6);
        let (_, sessions, servers) = sample_fixture();
        app.apply_server_update(targets, sessions, servers, None, false);
        origin(app, SEVEN_ROWS)
    }

    /// The same keys that open the kill dialog over a split window.
    fn open_kill_dialog(app: &mut PickerState) {
        press(app, KeyCode::Down, KeyModifiers::NONE);
        press(app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert!(matches!(app.mode, Mode::Kill { .. }));
    }

    /// A loaded forwards view with more listening ports than a short frame holds.
    fn open_forwards_view(app: &mut PickerState) {
        let mut view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            Some("block:1".to_owned()),
        );
        let ports = (0..20)
            .map(|index| ListeningPort {
                port: 5000 + index,
                address: "127.0.0.1".to_owned(),
                protocol: "tcp".to_owned(),
                pid: None,
                process_label: None,
            })
            .collect();
        view.apply_loaded(Vec::new(), ports, None);
        app.mode = Mode::Forwards(Box::new(view));
    }

    fn dialog_origin(app: &mut PickerState, area: Rect) -> usize {
        let listing = app.prepare(area).expect("listing");
        listing.dialog.expect("dialog listing").first
    }

    fn forwards_origin(app: &mut PickerState, area: Rect) -> usize {
        let listing = app.prepare(area).expect("listing");
        listing.forwards.expect("forwards listing").first
    }

    #[test]
    fn dialog_and_forwards_stay_in_range_after_resize() {
        let (targets, sessions, servers) = split_fixture();
        let mut app = PickerState::new(targets, sessions, servers);
        open_kill_dialog(&mut app);
        for (width, height) in [(100, 30), (24, 8), (23, 8), (8, 2)] {
            let listing = app
                .prepare(Rect::new(0, 0, width, height))
                .expect("listing");
            let dialog = listing.dialog.expect("dialog listing");
            assert!(dialog.first < dialog.choices.len());
            render_rows(&mut app, width, height);
        }
        open_forwards_view(&mut app);
        assert_eq!(forwards_origin(&mut app, Rect::new(0, 0, 23, 8)), 0);
    }

    #[test]
    fn the_dialog_origin_is_sticky_and_clamped_to_its_list() {
        let servers = (0..20).map(|index| format!("host{index:02}")).collect();
        let mut app = PickerState::new(Vec::new(), Vec::new(), servers);
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        // Five servers fit between the borders, above the name box and hints.
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 0);
        for _ in 0..12 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 8);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 8);
        assert!(row_selected(&render_rows(&mut app, 100, 14), "[host11]"));
        // Too narrow for a dialog, so it keeps its place.
        assert_eq!(dialog_origin(&mut app, Rect::new(0, 0, 8, 2)), 8);
        // Every server fits, so the stored origin would run past the end.
        assert_eq!(dialog_origin(&mut app, Rect::new(0, 0, 100, 30)), 0);
    }

    /// Six sessions on each of two hosts and no windows, so a dialog's list is a
    /// heading, six rows, a second heading (row 7), and six more rows.
    fn two_host_sessions() -> PickerState {
        let servers = vec!["local".to_owned(), "office".to_owned()];
        let sessions = (0..12)
            .map(|index| SessionChoice {
                server_index: index / 6,
                server_name: servers[index / 6].clone(),
                session_id: format!("session:{index}"),
                label: format!("job{index:02}"),
            })
            .collect();
        PickerState::new(Vec::new(), sessions, servers)
    }

    #[test]
    fn the_kill_dialog_scrolls_to_a_selection_under_the_second_host() {
        let mut app = two_host_sessions();
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        for _ in 0..7 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        // Six rows fit, and the selection is on row 9.
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 4);
        assert!(row_selected(&render_rows(&mut app, 100, 14), "job07"));

        // An origin past the last heading is pulled back to it.
        let Mode::Kill { first, .. } = &mut app.mode else {
            panic!("kill dialog");
        };
        *first = 8;
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 7);
        assert!(row_selected(&render_rows(&mut app, 100, 14), "job07"));
    }

    #[test]
    fn the_new_window_dialog_scrolls_to_a_selection_under_the_second_host() {
        let mut app = two_host_sessions();
        press(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
        for _ in 0..8 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        // The name box leaves five rows, and the selection is on row 10.
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 6);
        assert!(row_selected(&render_rows(&mut app, 100, 14), "job08"));

        let Mode::NewWindow { first, .. } = &mut app.mode else {
            panic!("new window dialog");
        };
        *first = 9;
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 7);
        assert!(row_selected(&render_rows(&mut app, 100, 14), "job08"));
    }

    #[test]
    fn the_forwards_origin_is_sticky_and_clamped_to_its_list() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = PickerState::new(targets, sessions, servers);
        open_forwards_view(&mut app);
        assert_eq!(forwards_origin(&mut app, SEVEN_ROWS), 0);
        for _ in 0..12 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(forwards_origin(&mut app, SEVEN_ROWS), 9);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(forwards_origin(&mut app, SEVEN_ROWS), 9);
        assert!(row_selected(&render_rows(&mut app, 100, 14), ":5011"));

        // A status line leaves the list border and nothing inside it.
        app.set_busy("Refreshing forwards…");
        assert_eq!(forwards_origin(&mut app, Rect::new(0, 0, 100, 8)), 9);
        app.clear_busy();
        // Everything fits, so the origin returns to the top.
        assert_eq!(forwards_origin(&mut app, Rect::new(0, 0, 100, 40)), 0);
    }

    fn has_headings(rows: &[TreeLine]) -> bool {
        rows.iter()
            .any(|row| matches!(row, TreeLine::Host { .. } | TreeLine::Session { .. }))
    }

    #[test]
    fn rows_follow_the_query_and_the_layout() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = PickerState::new(targets, sessions, servers);
        let area = Rect::new(0, 0, 100, 30);
        app.set_layout(PickerLayout::Tree);
        let tree = app.prepare(area).expect("listing");
        assert!(has_headings(&tree.rows));

        type_text(&mut app, "api");
        let filtered = app.prepare(area).expect("listing");
        assert!(!has_headings(&filtered.rows));
        assert_eq!(app.match_targets, vec![1]);

        app.attach_input = Default::default();
        app.set_layout(PickerLayout::Compact);
        let compact = app.prepare(area).expect("listing");
        assert!(!has_headings(&compact.rows));
    }

    #[test]
    fn the_origin_is_clamped_so_the_selected_row_stays_visible() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = PickerState::new(targets, sessions, servers);
        app.set_layout(PickerLayout::Tree);
        // The last of the two windows is selected, below the two rows that fit.
        app.attach_selected = 1;
        let listing = app.prepare(Rect::new(0, 0, 100, 9)).expect("listing");
        let visible = usize::from(listing.layout.body.height) - 2;
        let selected = listing.selected_row.expect("selected row");
        assert!(listing.first > 0);
        assert!((listing.first..listing.first + visible).contains(&selected));
        assert_eq!(app.attach_first, listing.first);
    }

    #[test]
    fn the_origin_is_kept_while_the_list_has_no_room_to_draw() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = PickerState::new(targets, sessions, servers);
        app.attach_first = 1;
        // Eight rows with a status line leave the list border and nothing inside.
        app.set_feedback(Feedback {
            text: "Killing…".to_owned(),
            is_error: false,
        });
        let listing = app.prepare(Rect::new(0, 0, 100, 8)).expect("listing");
        assert_eq!(listing.layout.body.height, 2);
        assert_eq!((listing.first, app.attach_first), (1, 1));
    }

    #[test]
    fn the_origin_stops_at_the_tail_of_the_list() {
        let mut app = long_list(long_targets("work"));
        assert_eq!(origin(&mut app, SEVEN_ROWS), 0);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(origin(&mut app, SEVEN_ROWS), 20 - 7);
        // Four more rows appear, so the stored origin would run past the end.
        assert_eq!(origin(&mut app, Rect::new(0, 0, 100, 18)), 20 - 11);
    }

    #[test]
    fn the_origin_is_sticky_while_the_selection_stays_on_screen() {
        let mut app = long_list(long_targets("work"));
        origin(&mut app, SEVEN_ROWS);
        for _ in 0..12 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(origin(&mut app, SEVEN_ROWS), 6);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(origin(&mut app, SEVEN_ROWS), 6);
    }

    #[test]
    fn a_refresh_resets_the_origin_only_when_the_list_is_still_drawn() {
        // The query stops matching, and the list is drawn empty from the top.
        let mut app = long_list(long_targets("qqq"));
        type_text(&mut app, "qqq");
        assert_eq!(origin_after_refresh(&mut app, long_targets("other")), 0);

        // A hint replaces the list, so it keeps its place for when rows return.
        let mut app = long_list(long_targets("work"));
        assert_eq!(origin_after_refresh(&mut app, Vec::new()), 6);

        let agents = long_targets("work")
            .into_iter()
            .map(|target| target.with_status(ProgramState::Working, "working claude"))
            .collect();
        let mut app = long_list(agents);
        press(&mut app, KeyCode::Char('g'), KeyModifiers::CONTROL);
        assert_eq!(origin_after_refresh(&mut app, long_targets("work")), 6);
    }

    #[test]
    fn every_source_of_status_text_reserves_a_row() {
        let sources: [fn(&mut PickerState); 6] = [
            |app| app.set_busy("Starting forward…"),
            |app| {
                app.set_feedback(Feedback {
                    text: "done".to_owned(),
                    is_error: false,
                });
            },
            |app| {
                let mut view = ForwardsView::new(
                    0,
                    "local".to_owned(),
                    "session:1".to_owned(),
                    "work".to_owned(),
                    None,
                );
                view.error = Some("failed".to_owned());
                app.mode = Mode::Forwards(Box::new(view));
            },
            |app| app.discovery_warnings.push("unreachable".to_owned()),
            |app| app.loading.push("office".to_owned()),
            |app| app.refreshing = true,
        ];
        let has_row = |app: &mut PickerState| {
            let listing = app.prepare(SEVEN_ROWS).expect("listing");
            listing.layout.status.is_some()
        };
        let (targets, sessions, servers) = sample_fixture();
        let mut app = PickerState::new(targets, sessions, servers);
        assert!(!has_row(&mut app));
        for (index, set) in sources.iter().enumerate() {
            let (targets, sessions, servers) = sample_fixture();
            let mut app = PickerState::new(targets, sessions, servers);
            set(&mut app);
            assert!(has_row(&mut app), "source {index} reserved no status row");
        }
    }

    #[test]
    fn layout_matches_the_current_cutoffs() {
        let framed = layout(Rect::new(0, 0, 24, 8), false).expect("framed");
        assert!(framed.framed);
        assert!(framed.header.is_some() && framed.filter.is_some());
        assert_eq!(framed.body.height, 3);

        let bare = layout(Rect::new(0, 0, 23, 8), false).expect("bare");
        assert!(!bare.framed);
        assert!(bare.header.is_none() && bare.filter.is_none());
        assert_eq!(bare.body.height, 7);

        assert!(layout(Rect::new(0, 0, 8, 1), false).is_none());
    }

    #[test]
    fn status_only_takes_a_row_when_the_frame_is_drawn() {
        let framed = layout(Rect::new(0, 0, 24, 8), true).expect("framed");
        assert_eq!(framed.body.height, 2);
        assert!(framed.status.is_some());

        let bare = layout(Rect::new(0, 0, 23, 8), true).expect("bare");
        assert_eq!(bare.body.height, 7);
        assert!(bare.status.is_none());
    }

    #[test]
    fn layout_assigns_every_row_in_order() {
        let l = layout(Rect::new(0, 0, 30, 10), true).expect("framed");
        assert_eq!(l.header, Some(Rect::new(0, 0, 30, 1)));
        assert_eq!(l.filter, Some(Rect::new(0, 1, 30, 3)));
        assert_eq!(l.body, Rect::new(0, 4, 30, 4));
        assert_eq!(l.status, Some(Rect::new(0, 8, 30, 1)));
        assert_eq!(l.footer, Rect::new(0, 9, 30, 1));

        let bare = layout(Rect::new(0, 0, 23, 8), false).expect("bare");
        assert_eq!(bare.body, Rect::new(0, 0, 23, 7));
        assert_eq!(bare.footer, Rect::new(0, 7, 23, 1));
    }

    #[test]
    fn layout_stops_at_the_smallest_size_it_can_draw() {
        assert!(layout(Rect::new(0, 0, 24, 7), false).is_some_and(|l| !l.framed));
        assert!(layout(Rect::new(0, 0, 7, 2), false).is_none());
        assert!(layout(Rect::new(0, 0, 8, 2), false).is_some());
    }
}
