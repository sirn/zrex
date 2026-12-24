use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use fuzzy_matcher::FuzzyMatcher;
use ratatui::layout::{Constraint, Layout, Rect};

use super::app::{App, AttachView, ManageChoice, Mode};
use super::forwards::ForwardsView;
use super::model::{ManageScope, ManageTarget, SessionChoice, Target};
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
    /// The line drawn instead of the list when it has no rows to show.
    pub(super) hint: Option<String>,
    /// The notification text, drawn as a popover over the list when there is
    /// one.
    pub(super) status: Option<(String, StatusKind)>,
    /// Set while a dialog is open.
    pub(super) dialog: Option<DialogListing>,
}

/// The centered box over the list: its rows, its cursor, and where its list
/// starts. A dialog that does not fit gets no height and is not drawn.
pub(super) struct DialogListing {
    /// The scopes a kill or rename dialog offers; empty for the other dialogs.
    pub(super) choices: Vec<ManageChoice>,
    /// The entry of `choices` that the cursor is on.
    pub(super) selected: Option<usize>,
    pub(super) rows: DialogRows,
    /// The entry of `rows` that the cursor is on.
    pub(super) selected_row: Option<usize>,
    /// First row of the dialog's list on screen.
    pub(super) first: usize,
    /// Rows of the list on screen, or `None` when the dialog does not fit and
    /// is not drawn.
    pub(super) height: Option<u16>,
}

/// The rows of a dialog's list.
pub(super) enum DialogRows {
    Servers(Vec<String>),
    Sessions(Vec<SessionTreeLine>),
    /// The New Window hint, when there is no session to pick.
    Hint,
    /// The scope being renamed, above the name box.
    Picked,
    Scopes(Vec<ManageTreeLine>),
    /// The port forwards and listening ports of the selected window.
    Forwards(ForwardsListing),
}

impl DialogRows {
    fn len(&self) -> usize {
        match self {
            Self::Servers(names) => names.len(),
            Self::Sessions(lines) => lines.len(),
            Self::Hint | Self::Picked => FIXED_DIALOG_ROWS,
            Self::Scopes(lines) => lines.len(),
            Self::Forwards(listing) => listing.entries.len(),
        }
    }
}

pub(super) struct ForwardsListing {
    pub(super) entries: Vec<ForwardsLine>,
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
    pub(super) fn of(app: &App, area: Rect) -> Option<Self> {
        let status = status_line(app);
        let layout = layout(area)?;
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
            &app.server_names(),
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
        // across a short frame or a hint in place of the rows.
        // Keep scroll origin sticky only when the list itself is absent, not
        // when a filter query stops matching (which resets the origin to 0).
        let list_missing = list_hint(app);
        let hidden = visible == 0 || list_missing.is_some();
        let hint = list_missing.or_else(|| {
            (matches.is_empty() && !app.attach_input.text().is_empty()).then(|| {
                format!(
                    "No matching {} — press Ctrl-U to clear filter",
                    app.view.label()
                )
            })
        });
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
        Some(Self {
            layout,
            rows,
            matches,
            first,
            selected_row,
            hint,
            status,
            dialog,
        })
    }
}

/// The line drawn instead of the list when it has no rows to show.
fn list_hint(app: &App) -> Option<String> {
    if app.targets.is_empty() {
        return Some(empty_message(app));
    }
    (app.view == AttachView::Agents && !app.has_agents())
        .then(|| "No active agents — press Esc or Ctrl-G for the windows tab".to_owned())
}

fn empty_message(state: &App) -> String {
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

#[derive(Clone, Copy)]
pub(super) enum StatusKind {
    Info,
    Error,
}

fn status_line(state: &App) -> Option<(String, StatusKind)> {
    if let Some(busy) = &state.busy {
        return Some((one_line(busy), StatusKind::Info));
    }
    if let Some(feedback) = &state.feedback {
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

/// The tree layout is grouping by definition, so it keeps the headings; the flat
/// layout drops them because every row carries its own server and session prefix
/// instead. A query flattens the tree, since its matches are ranked by score.
pub(super) fn is_nested(app: &App) -> bool {
    app.layout == PickerLayout::Tree && app.attach_input.text().is_empty()
}

pub(super) fn ranked_matches(app: &App) -> Vec<(usize, Vec<usize>)> {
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

fn dialog_listing(app: &App, body: Rect) -> Option<DialogListing> {
    let choices = manage_choices(app);
    let selected_choice = match &app.mode {
        Mode::Rename { selected, .. } | Mode::Kill { selected, .. } => selected.position(&choices),
        _ => None,
    };
    let selected_forwards = match &app.mode {
        Mode::Forwards(view) => Some(view.selected),
        _ => None,
    };
    // `anchor` is a heading row that scrolling must not leave above the list.
    let (first, rows, selected_row, anchor, has_input) = match &app.mode {
        Mode::NewSession { server, first, .. } => (
            *first,
            DialogRows::Servers(app.server_names()),
            Some(server.index),
            None,
            true,
        ),
        // With one session there is nothing to pick: a hint replaces the list.
        // After a fallback the session stays, so that Enter says where.
        Mode::NewWindow { session, first, .. }
            if app.sessions.len() <= 1 && session.confirm_again.is_none() =>
        {
            (*first, DialogRows::Hint, None, None, true)
        }
        Mode::NewWindow { session, first, .. } => {
            let lines = build_session_tree_lines(&app.sessions);
            let selected = lines.iter().position(|line| {
                matches!(line, SessionTreeLine::Session { index, .. } if *index == session.index)
            });
            let anchor = lines
                .iter()
                .rposition(|line| matches!(line, SessionTreeLine::Host { .. }));
            (*first, DialogRows::Sessions(lines), selected, anchor, true)
        }
        // Only the picked scope is listed above the name box.
        Mode::Rename {
            first,
            input: Some(_),
            ..
        } => (*first, DialogRows::Picked, None, None, true),
        Mode::Rename { first, .. } | Mode::Kill { first, .. } => {
            let lines = build_manage_tree_lines(&choices);
            let selected = lines.iter().position(|line| {
                matches!(line, ManageTreeLine::Choice { index, .. } if Some(*index) == selected_choice)
            });
            let anchor = lines
                .iter()
                .rposition(|line| matches!(line, ManageTreeLine::Host { .. }));
            (*first, DialogRows::Scopes(lines), selected, anchor, false)
        }
        Mode::Forwards(view) => {
            let entries = forwards_entries(view);
            let selected = entries.iter().position(|line| {
                matches!(
                    line,
                    ForwardsLine::Forward { row_index, .. }
                        | ForwardsLine::Port { row_index, .. }
                        if *row_index == view.selected
                )
            });
            (
                view.first,
                DialogRows::Forwards(ForwardsListing { entries }),
                selected,
                None,
                view.custom_input.is_some(),
            )
        }
        Mode::Attach => return None,
    };
    let len = rows.len();
    let height = dialog_list_height(body, len, has_input);
    // A dialog that does not fit is not drawn, so it keeps its origin.
    let first = match (height, &rows) {
        (None, _) => first,
        (Some(height), DialogRows::Forwards(listing)) => {
            let visible = usize::from(height);
            scroll_tree_rows(
                first,
                &listing.entries,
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
                        ForwardsLine::Forward { row_index, .. }
                            | ForwardsLine::Port { row_index, .. }
                            if Some(*row_index) == selected_forwards
                    )
                },
            )
        }
        (Some(height), _) => {
            let visible = usize::from(height);
            let selected = selected_row.unwrap_or(0);
            let mut first = scroll_first(first, selected, visible);
            // Up to the last heading, but never so far that the cursor drops
            // off the bottom.
            if let Some(anchor) = anchor {
                first = first.min(anchor.max((selected + 1).saturating_sub(visible)));
            }
            first.min(len.saturating_sub(visible))
        }
    };
    Some(DialogListing {
        choices,
        selected: selected_choice,
        rows,
        selected_row,
        first,
        height,
    })
}

/// What an open rename or kill dialog offers, as the servers are listed now:
/// the anchored session, its window and block, and the sessions that have no
/// row of their own in the list. Empty while no such dialog is open.
pub(super) fn manage_choices(app: &App) -> Vec<ManageChoice> {
    let (anchor, selected, for_kill) = match &app.mode {
        Mode::Rename {
            anchor, selected, ..
        } => (anchor, selected, false),
        Mode::Kill {
            anchor, selected, ..
        } => (anchor, selected, true),
        _ => return Vec::new(),
    };
    let in_anchor = |server_index: usize, session_id: &str| {
        server_index == anchor.server_index && session_id == anchor.session_id
    };
    let is_selected = |session: &SessionChoice| {
        session.server_index == selected.target.server_index
            && session.session_id == selected.target.session_id
    };

    let mut choices = Vec::new();
    // Sessions on the anchor's server come right after it, so each host stays
    // under a single tree header.
    let mut same_server = Vec::new();
    let mut other_servers = Vec::new();
    for (index, session) in app.sessions.iter().enumerate() {
        if in_anchor(session.server_index, &session.session_id) {
            choices.push(session_choice(app, index, for_kill));
            let find = |matches: &dyn Fn(&Target) -> bool| {
                app.targets.iter().find(|target| {
                    in_anchor(target.server_index, &target.session_id) && matches(target)
                })
            };
            let window = find(&|target| Some(&target.window_id) == anchor.window_id.as_ref());
            let block = find(&|target| Some(&target.block_id) == anchor.block_id.as_ref());
            choices.extend(window.map(|target| window_choice(session, target, for_kill)));
            choices.extend(block.map(|target| block_choice(session, target, for_kill)));
        // A session that gets its first window leaves the dialog, except from
        // under the cursor: it is still there to act on.
        } else if is_selected(session) || app.targets.iter().all(|t| t.session_index != index) {
            let choice = session_choice(app, index, for_kill);
            if session.server_index == anchor.server_index {
                same_server.push(choice);
            } else {
                other_servers.push(choice);
            }
        }
    }
    choices.extend(same_server);
    choices.extend(other_servers);
    choices
}

fn session_choice(app: &App, session_index: usize, for_kill: bool) -> ManageChoice {
    let session = &app.sessions[session_index];
    let mut windows = HashSet::new();
    let mut blocks = 0;
    for target in &app.targets {
        if target.session_index == session_index {
            windows.insert(target.window_id.as_str());
            blocks += 1;
        }
    }
    let detail = if blocks == 0 {
        "(no windows)".to_owned()
    } else if for_kill {
        format!(
            "({} {}, {blocks} {})",
            windows.len(),
            plural(windows.len(), "window", "windows"),
            plural(blocks, "block", "blocks"),
        )
    } else {
        String::new()
    };
    ManageChoice {
        target: ManageTarget {
            server_index: session.server_index,
            session_id: session.session_id.clone(),
            scope: ManageScope::Session,
        },
        server_name: session.server_name.clone(),
        display: session.display_name(),
        leaf_label: session.label.clone(),
        detail,
        initial_label: session.label.clone(),
    }
}

fn window_choice(session: &SessionChoice, target: &Target, for_kill: bool) -> ManageChoice {
    let leaf_label = match &target.window_label {
        Some(label) => format!("{} {label}", target.window_number),
        None => target.window_number.to_string(),
    };
    let detail = if for_kill {
        format!(
            "({} {})",
            target.window_block_count,
            plural(target.window_block_count, "block", "blocks"),
        )
    } else {
        String::new()
    };
    ManageChoice {
        target: ManageTarget {
            server_index: target.server_index,
            session_id: target.session_id.clone(),
            scope: ManageScope::Window(target.window_id.clone()),
        },
        server_name: session.server_name.clone(),
        display: format!("{} / {leaf_label}", session.display_name()),
        leaf_label,
        detail,
        initial_label: target.window_label.clone().unwrap_or_default(),
    }
}

fn block_choice(session: &SessionChoice, target: &Target, for_kill: bool) -> ManageChoice {
    let index_text = if target.window_block_count > 1 {
        format!("{}.{}", target.window_number, target.block_number)
    } else {
        target.window_number.to_string()
    };
    let name = target
        .block_label
        .as_deref()
        .or(target.process.as_deref())
        .or((!target.block_raw_label.is_empty()).then_some(target.block_raw_label.as_str()));
    let leaf_label = match name {
        Some(name) => format!("{index_text} {name}"),
        None => index_text,
    };
    let detail = if for_kill && target.window_block_count == 1 {
        "(closes window)".to_owned()
    } else {
        String::new()
    };
    ManageChoice {
        target: ManageTarget {
            server_index: target.server_index,
            session_id: target.session_id.clone(),
            scope: ManageScope::Block(target.block_id.clone()),
        },
        server_name: session.server_name.clone(),
        display: format!("{} / {leaf_label}", session.display_name()),
        leaf_label,
        detail,
        initial_label: target.block_label.clone().unwrap_or_default(),
    }
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

/// Rows of list in a dialog with nothing to pick: the New window hint, or the
/// scope being renamed.
pub(super) const FIXED_DIALOG_ROWS: usize = 1;

/// Rows around a dialog's list: two borders, and the name box under its own
/// divider when there is one. The hint lives in the bottom border.
pub(super) fn dialog_chrome(has_input: bool) -> u16 {
    2 + 2 * u16::from(has_input)
}

/// Rows of list a dialog over `area` shows, or `None` when it does not fit.
fn dialog_list_height(area: Rect, rows: usize, has_input: bool) -> Option<u16> {
    let chrome = dialog_chrome(has_input);
    if area.width < 16 || area.height < chrome + 1 {
        return None;
    }
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    Some(rows.min(area.height - chrome).max(1))
}

/// Rows of the forwards dialog: the active forwards, then the listening ports
/// of the selected terminal.
fn forwards_entries(view: &ForwardsView) -> Vec<ForwardsLine> {
    // The loading hint takes the place of the list until the fetch lands.
    if view.loading {
        return vec![ForwardsLine::Empty("Loading forwards and listening ports…")];
    }
    let mut entries = vec![ForwardsLine::Header("Active forwards")];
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
    entries.push(ForwardsLine::Header("Listening ports"));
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

    entries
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
    pub(super) filter: Option<Rect>,
    pub(super) body: Rect,
    /// The hint line of a bare frame. A framed list carries its hint in the
    /// bottom border instead.
    pub(super) footer: Option<Rect>,
}

pub(super) fn layout(area: Rect) -> Option<FrameLayout> {
    if area.width < 8 || area.height < 2 {
        return None;
    }
    // Below this size the frame drops the filter box and the list border so
    // the picker still shows something instead of an empty screen.
    let framed = area.height >= 8 && area.width >= 24;
    let mut constraints = Vec::new();
    if framed {
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Min(1));
    if !framed {
        constraints.push(Constraint::Length(1));
    }
    let rects = Layout::vertical(constraints).split(area);
    let mut areas = rects.iter().copied();
    let mut next = || areas.next().expect("one area per constraint");
    let filter = framed.then(&mut next);
    let body = next();
    let footer = (!framed).then(&mut next);
    Some(FrameLayout {
        framed,
        filter,
        body,
        footer,
    })
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::layout::Rect;

    use super::layout;
    use crate::config::PickerLayout;
    use crate::picker::app::{
        App, Feedback, Mode, sample_fixture, send_key, split_fixture, type_text,
    };
    use crate::picker::forwards::ForwardsView;
    use crate::picker::model::{ProgramState, SessionChoice, Target, test_servers, test_target};
    use crate::picker::tree::TreeLine;
    use crate::picker::view::{render_rows, row_selected};
    use crate::session::ListeningPort;

    /// Framed, with room for seven rows inside the list border.
    const SEVEN_ROWS: Rect = Rect::new(0, 0, 100, 12);

    fn long_targets(name: &str) -> Vec<Target> {
        (0..20)
            .map(|index| {
                let label = format!("[local] {name} / {index}");
                test_target(0, 0, &label, "session:1", &format!("block:{index}"))
            })
            .collect()
    }

    fn long_list(targets: Vec<Target>) -> App {
        let (_, sessions, servers) = sample_fixture();
        App::new(targets, sessions, servers)
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        assert_eq!(send_key(app, code, modifiers), vec![]);
    }

    /// At 80x14 the kill dialog shows seven rows of its tree, and the New
    /// Window dialog five.
    #[test]
    fn a_dialog_with_one_host_keeps_its_cursor_on_screen() {
        let servers = test_servers(&["local"]);
        let sessions: Vec<_> = (0..12)
            .map(|index| SessionChoice {
                server_index: 0,
                server_name: "local".to_owned(),
                session_id: format!("session:{index}"),
                label: format!("name{index}"),
            })
            .collect();
        for key in ['k', 't'] {
            let mut app = App::new(Vec::new(), sessions.clone(), servers.clone());
            press(&mut app, KeyCode::Char(key), KeyModifiers::CONTROL);
            for index in 1..12 {
                press(&mut app, KeyCode::Down, KeyModifiers::NONE);
                let rows = render_rows(&mut app, 80, 14);
                let cursor = format!("name{index} ");
                assert!(
                    row_selected(&rows, &cursor),
                    "Ctrl-{key} on {cursor}: {:#?}",
                    rows.iter().map(|row| &row.text).collect::<Vec<_>>()
                );
            }
        }
    }

    fn origin(app: &mut App, area: Rect) -> usize {
        app.prepare(area).expect("listing").first
    }

    /// Scrolls partway down a long list, refreshes it to `targets`, and returns
    /// the origin of the next frame.
    fn origin_after_refresh(app: &mut App, targets: Vec<Target>) -> usize {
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
    fn open_kill_dialog(app: &mut App) {
        press(app, KeyCode::Down, KeyModifiers::NONE);
        press(app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert!(matches!(app.mode, Mode::Kill { .. }));
    }

    /// A loaded forwards dialog with more listening ports than a short frame holds.
    fn open_forwards_view(app: &mut App) {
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

    fn dialog_origin(app: &mut App, area: Rect) -> usize {
        let listing = app.prepare(area).expect("listing");
        listing.dialog.expect("dialog listing").first
    }

    fn forwards_origin(app: &mut App, area: Rect) -> usize {
        let listing = app.prepare(area).expect("listing");
        listing.dialog.expect("forwards dialog").first
    }

    #[test]
    fn dialog_and_forwards_stay_in_range_after_resize() {
        let (targets, sessions, servers) = split_fixture();
        let mut app = App::new(targets, sessions, servers);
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
        let names: Vec<String> = (0..20).map(|index| format!("host{index:02}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut app = App::new(Vec::new(), Vec::new(), test_servers(&names));
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        // Five servers fit between the borders, above the name box.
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
    fn two_host_sessions() -> App {
        let servers = test_servers(&["local", "office"]);
        let sessions = (0..12)
            .map(|index| SessionChoice {
                server_index: index / 6,
                server_name: servers[index / 6].name.clone(),
                session_id: format!("session:{index}"),
                label: format!("job{index:02}"),
            })
            .collect();
        App::new(Vec::new(), sessions, servers)
    }

    #[test]
    fn the_kill_dialog_scrolls_to_a_selection_under_the_second_host() {
        let mut app = two_host_sessions();
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        for _ in 0..7 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        // Seven rows fit, and the selection is on row 9.
        assert_eq!(dialog_origin(&mut app, SEVEN_ROWS), 3);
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
        let mut app = App::new(targets, sessions, servers);
        open_forwards_view(&mut app);
        assert_eq!(forwards_origin(&mut app, SEVEN_ROWS), 0);
        for _ in 0..12 {
            press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(forwards_origin(&mut app, SEVEN_ROWS), 9);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(forwards_origin(&mut app, SEVEN_ROWS), 9);
        assert!(row_selected(&render_rows(&mut app, 100, 14), ":5011"));

        // A notification leaves the list its rows, so the short list scrolls
        // to the selected port instead of going blank.
        app.set_busy("Refreshing forwards…");
        assert_eq!(forwards_origin(&mut app, Rect::new(0, 0, 100, 8)), 12);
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
        let mut app = App::new(targets, sessions, servers);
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
        let mut app = App::new(targets, sessions, servers);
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
    fn a_notification_leaves_the_list_its_rows() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = App::new(targets, sessions, servers);
        app.attach_first = 1;
        app.set_feedback(Feedback {
            text: "Killing…".to_owned(),
            is_error: false,
        });
        let listing = app.prepare(Rect::new(0, 0, 100, 8)).expect("listing");
        assert_eq!(listing.layout.body.height, 5);
        // The selected row is drawn, so the stored origin is clamped back.
        assert_eq!((listing.first, app.attach_first), (0, 0));
    }

    #[test]
    fn the_origin_stops_at_the_tail_of_the_list() {
        let mut app = long_list(long_targets("work"));
        assert_eq!(origin(&mut app, SEVEN_ROWS), 0);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(origin(&mut app, SEVEN_ROWS), 20 - 7);
        // More rows appear, so the stored origin would run past the end.
        assert_eq!(origin(&mut app, Rect::new(0, 0, 100, 18)), 20 - 13);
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
    fn every_source_of_status_text_has_a_notification() {
        let sources: [fn(&mut App); 6] = [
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
        let has_notification = |app: &mut App| {
            let listing = app.prepare(SEVEN_ROWS).expect("listing");
            listing.status.is_some()
        };
        let (targets, sessions, servers) = sample_fixture();
        let mut app = App::new(targets, sessions, servers);
        assert!(!has_notification(&mut app));
        for (index, set) in sources.iter().enumerate() {
            let (targets, sessions, servers) = sample_fixture();
            let mut app = App::new(targets, sessions, servers);
            set(&mut app);
            assert!(
                has_notification(&mut app),
                "source {index} produced no notification"
            );
        }
    }

    #[test]
    fn layout_matches_the_current_cutoffs() {
        let framed = layout(Rect::new(0, 0, 24, 8)).expect("framed");
        assert!(framed.framed);
        assert!(framed.filter.is_some());
        assert_eq!(framed.body.height, 5);

        let bare = layout(Rect::new(0, 0, 23, 8)).expect("bare");
        assert!(!bare.framed);
        assert!(bare.filter.is_none());
        assert_eq!(bare.body.height, 7);

        assert!(layout(Rect::new(0, 0, 8, 1)).is_none());
    }

    #[test]
    fn layout_assigns_every_row_in_order() {
        let l = layout(Rect::new(0, 0, 30, 10)).expect("framed");
        assert_eq!(l.filter, Some(Rect::new(0, 0, 30, 3)));
        assert_eq!(l.body, Rect::new(0, 3, 30, 7));
        assert_eq!(l.footer, None);

        let bare = layout(Rect::new(0, 0, 23, 8)).expect("bare");
        assert_eq!(bare.filter, None);
        assert_eq!(bare.body, Rect::new(0, 0, 23, 7));
        assert_eq!(bare.footer, Some(Rect::new(0, 7, 23, 1)));
    }

    #[test]
    fn layout_stops_at_the_smallest_size_it_can_draw() {
        assert!(layout(Rect::new(0, 0, 24, 7)).is_some_and(|l| !l.framed));
        assert!(layout(Rect::new(0, 0, 7, 2)).is_none());
        assert!(layout(Rect::new(0, 0, 8, 2)).is_some());
    }
}
