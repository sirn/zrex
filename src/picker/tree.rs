use super::model::{ManageScope, SessionChoice, Target};
use super::state::ManageChoice;
use crate::forward::tunnel::ForwardEntry;

pub(super) enum TreeLine {
    Host {
        name: String,
    },
    Session {
        name: String,
        is_last_in_host: bool,
    },
    Target {
        match_pos: usize,
        target_index: usize,
        prefix: &'static str,
    },
    /// A tunnel owned by the host, listed after its sessions. `entry_index`
    /// points into the forwards slice the tree was built from.
    Forward {
        entry_index: usize,
        prefix: &'static str,
    },
}

pub(super) fn build_tree_lines(
    matches: &[(usize, Vec<usize>)],
    targets: &[Target],
    sessions: &[SessionChoice],
    servers: &[String],
    forwards: &[(usize, ForwardEntry)],
) -> Vec<TreeLine> {
    let mut lines = Vec::new();
    let mut i = 0;
    while i < matches.len() {
        let server_index = targets[matches[i].0].server_index;
        let host_start = i;
        while i < matches.len() && targets[matches[i].0].server_index == server_index {
            i += 1;
        }
        let host_end = i;
        let host_name = servers.get(server_index).cloned().unwrap_or_default();
        lines.push(TreeLine::Host { name: host_name });
        // Forwards belong to the host, not to a session, so they hang off the
        // host row and push the last session connector up a level.
        let host_forwards: Vec<usize> = forwards
            .iter()
            .enumerate()
            .filter(|(_, (index, _))| *index == server_index)
            .map(|(entry_index, _)| entry_index)
            .collect();

        let mut j = host_start;
        while j < host_end {
            let session_index = targets[matches[j].0].session_index;
            let session_start = j;
            while j < host_end && targets[matches[j].0].session_index == session_index {
                j += 1;
            }
            let session_end = j;
            let is_last_session = session_end == host_end && host_forwards.is_empty();
            let session_name = sessions
                .get(session_index)
                .map(|session| session.label.clone())
                .unwrap_or_default();
            lines.push(TreeLine::Session {
                name: session_name,
                is_last_in_host: is_last_session,
            });

            for (pos, &(target_index, _)) in matches[session_start..session_end].iter().enumerate()
            {
                let match_pos = session_start + pos;
                let is_last_target = match_pos + 1 == session_end;
                let prefix = match (is_last_session, is_last_target) {
                    (false, false) => "│  ├─ ",
                    (false, true) => "│  └─ ",
                    (true, false) => "   ├─ ",
                    (true, true) => "   └─ ",
                };
                lines.push(TreeLine::Target {
                    match_pos,
                    target_index,
                    prefix,
                });
            }
        }

        let last_forward = host_forwards.len().saturating_sub(1);
        for (position, entry_index) in host_forwards.into_iter().enumerate() {
            lines.push(TreeLine::Forward {
                entry_index,
                prefix: if position == last_forward {
                    "└─ "
                } else {
                    "├─ "
                },
            });
        }
    }
    lines
}

pub(super) enum SessionTreeLine {
    Host {
        name: String,
    },
    Session {
        index: usize,
        name: String,
        is_last: bool,
    },
}

pub(super) fn build_session_tree_lines(sessions: &[SessionChoice]) -> Vec<SessionTreeLine> {
    let mut lines = Vec::new();
    let mut i = 0;
    while i < sessions.len() {
        let server_index = sessions[i].server_index;
        let host_start = i;
        while i < sessions.len() && sessions[i].server_index == server_index {
            i += 1;
        }
        let host_end = i;
        lines.push(SessionTreeLine::Host {
            name: sessions[host_start].server_name.clone(),
        });
        for (index, session) in sessions.iter().enumerate().take(host_end).skip(host_start) {
            lines.push(SessionTreeLine::Session {
                index,
                name: session.label.clone(),
                is_last: index + 1 == host_end,
            });
        }
    }
    lines
}

pub(super) enum ManageTreeLine {
    Host { name: String },
    Choice { index: usize, prefix: &'static str },
}

pub(super) fn build_manage_tree_lines(choices: &[ManageChoice]) -> Vec<ManageTreeLine> {
    let mut lines = Vec::new();
    let mut i = 0;
    while i < choices.len() {
        let server_index = choices[i].target.server_index;
        let host_start = i;
        while i < choices.len() && choices[i].target.server_index == server_index {
            i += 1;
        }
        let host_end = i;
        lines.push(ManageTreeLine::Host {
            name: choices[host_start].server_name.clone(),
        });

        let mut session_starts = Vec::new();
        for (idx, choice) in choices.iter().enumerate().take(host_end).skip(host_start) {
            if matches!(choice.target.scope, ManageScope::Session) || idx == host_start {
                session_starts.push(idx);
            }
        }
        for (group_idx, &group_start) in session_starts.iter().enumerate() {
            let group_end = session_starts
                .get(group_idx + 1)
                .copied()
                .unwrap_or(host_end);
            let is_last_session = group_idx + 1 == session_starts.len();
            for (choice_idx, choice) in choices.iter().enumerate().take(group_end).skip(group_start)
            {
                let prefix = match (&choice.target.scope, is_last_session) {
                    (ManageScope::Session, false) => "├─ ",
                    (ManageScope::Session, true) => "└─ ",
                    (ManageScope::Window(_), false) => "│  └─ ",
                    (ManageScope::Window(_), true) => "   └─ ",
                    (ManageScope::Block(_), false) => "│     └─ ",
                    (ManageScope::Block(_), true) => "    └─ ",
                };
                lines.push(ManageTreeLine::Choice {
                    index: choice_idx,
                    prefix,
                });
            }
        }
    }
    lines
}

pub(super) fn scroll_tree_rows<T>(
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

pub(super) fn scroll_tree_first(
    first: usize,
    lines: &[TreeLine],
    selected_match: usize,
    visible: usize,
) -> usize {
    scroll_tree_rows(
        first,
        lines,
        visible,
        |line| matches!(line, TreeLine::Target { .. }),
        |line| matches!(line, TreeLine::Target { match_pos, .. } if *match_pos == selected_match),
    )
}

pub(super) fn scroll_first(first: usize, selected: usize, visible: usize) -> usize {
    first
        .min(selected)
        .max((selected + 1).saturating_sub(visible))
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};
    use unicode_width::UnicodeWidthStr;

    use crate::config::PickerLayout;
    use crate::forward::tunnel::{ForwardEntry, ForwardState};
    use crate::picker::model::{ProgramState, SessionChoice, Target, test_target};
    use crate::picker::state::{PickerState, split_fixture, type_text};
    use crate::picker::view::{render_rows, render_text, row_selected, row_texts};
    use crate::session::TunnelFlavor;

    fn tree_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<String>) {
        let servers = vec!["local".to_owned(), "office".to_owned()];
        let sessions = vec![
            SessionChoice {
                server_index: 0,
                server_name: "local".to_owned(),
                session_id: "session:1".to_owned(),
                label: "work".to_owned(),
            },
            SessionChoice {
                server_index: 0,
                server_name: "local".to_owned(),
                session_id: "session:2".to_owned(),
                label: "infra".to_owned(),
            },
            SessionChoice {
                server_index: 1,
                server_name: "office".to_owned(),
                session_id: "session:3".to_owned(),
                label: "api".to_owned(),
            },
        ];
        let targets = vec![
            test_target(0, 0, "[local] work / 1 zsh", "session:1", "block:1")
                .with_title("~/dev/zrex")
                .with_status(ProgramState::Working, "working claude"),
            test_target(0, 0, "[local] work / 2 nvim", "session:1", "block:2")
                .with_status(ProgramState::Blocked, "blocked claude (permission)"),
            test_target(0, 1, "[local] infra / 1 ssh", "session:2", "block:3"),
            test_target(1, 2, "[office] api / 1 cargo", "session:3", "block:4")
                .with_status(ProgramState::Done, "done codex"),
        ];
        (targets, sessions, servers)
    }

    fn forward_entry(listen: &str, connect: &str, flavor: TunnelFlavor) -> ForwardEntry {
        ForwardEntry {
            server: Some("local".to_owned()),
            session_id: "session:1".to_owned(),
            session_label: "work".to_owned(),
            block_id: format!("block:{listen}"),
            state: ForwardState::Active,
            flavor,
            ssh_agent: false,
            client: None,
            listen: Some(listen.to_owned()),
            connect: Some(connect.to_owned()),
            connections: 0,
            owned_locally: false,
        }
    }

    #[test]
    fn forwards_are_listed_under_their_host_in_both_layouts() {
        let (targets, sessions, servers) = tree_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        state.set_forwards(vec![
            (
                0,
                forward_entry(":8080", "localhost:8080", TunnelFlavor::Dial),
            ),
            (
                0,
                forward_entry("localhost:5660", ":5660", TunnelFlavor::Listen),
            ),
            (
                1,
                forward_entry(":3000", "localhost:3000", TunnelFlavor::Dial),
            ),
        ]);

        // Compact rows repeat the host prefix, the way flat window rows do.
        let compact = render_text(&mut state, 100, 30).join("\n");
        assert!(compact.contains("[local] -L :8080 -> localhost:8080"));
        assert!(compact.contains("[local] -R localhost:5660 -> :5660"));
        assert!(compact.contains("[office] -L :3000 -> localhost:3000"));

        // The tree hangs them off the host after its sessions, so the last
        // session connector is no longer the closing one.
        state.set_layout(PickerLayout::Tree);
        let rows = render_rows(&mut state, 100, 30);
        let tree = row_texts(&rows).join("\n");
        assert!(tree.contains("[local]"));
        assert!(tree.contains("├─ infra"));
        assert!(tree.contains("├─ -L :8080 -> localhost:8080"));
        assert!(tree.contains("└─ -R localhost:5660 -> :5660"));
        assert!(tree.contains("[office]"));
        assert!(tree.contains("└─ -L :3000 -> localhost:3000"));
        // Forwards are decoration: the selection stays on a window.
        assert!(row_selected(&rows, "1 zsh"));
        assert!(!row_selected(&rows, "-L :8080"));

        // The agents tab is about agents, and a query is about windows, so both
        // drop the forward rows.
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        let agents = render_text(&mut state, 100, 30).join("\n");
        assert!(!agents.contains("-L :8080"));
        assert!(!agents.contains("-R localhost:5660"));
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "cargo");
        let filtered = render_text(&mut state, 100, 30).join("\n");
        assert!(!filtered.contains("-L :3000"));
    }

    #[test]
    fn forgetting_a_forward_drops_its_row_in_both_layouts() {
        let (targets, sessions, servers) = tree_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        state.set_forwards(vec![
            (
                0,
                forward_entry(":8080", "localhost:8080", TunnelFlavor::Dial),
            ),
            (
                0,
                forward_entry("localhost:5660", ":5660", TunnelFlavor::Listen),
            ),
        ]);

        state.forget_forward("block::8080");
        let compact = render_text(&mut state, 100, 30).join("\n");
        assert!(!compact.contains("-L :8080 -> localhost:8080"));
        assert!(compact.contains("[local] -R localhost:5660 -> :5660"));

        // The listener is now the host's last forward, so it takes the closing
        // connector.
        state.set_layout(PickerLayout::Tree);
        let tree = row_texts(&render_rows(&mut state, 100, 30)).join("\n");
        assert!(!tree.contains("-L :8080 -> localhost:8080"));
        assert!(tree.contains("└─ -R localhost:5660 -> :5660"));
    }

    #[test]
    fn forward_rows_are_dimmed_so_they_do_not_read_as_windows() {
        use ratatui::style::Modifier;

        use crate::picker::view::render_buffer;

        let (targets, sessions, servers) = tree_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        state.set_forwards(vec![(
            0,
            forward_entry(":8080", "localhost:8080", TunnelFlavor::Dial),
        )]);
        let buffer = render_buffer(&mut state, 100, 30);
        let signed = |needle: &str| {
            let (width, height) = (buffer.area.width, buffer.area.height);
            for y in 0..height {
                let row: String = (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_owned())
                    .collect();
                if let Some(index) = row.find(needle) {
                    let x = u16::try_from(row[..index].chars().count()).unwrap_or(0);
                    return buffer[(x, y)].modifier;
                }
            }
            panic!("missing {needle:?} in the frame");
        };

        // The tunnel recedes; the window label it sits under keeps full contrast.
        assert!(signed("-L :8080").contains(Modifier::DIM));
        assert!(!signed("1 zsh").contains(Modifier::DIM));
    }

    #[test]
    fn tree_layout_toggles_with_ctrl_v_and_renders_right_aligned_status_in_all_and_agents() {
        let (targets, sessions, servers) = tree_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        // Default layout is compact (flat rows).
        assert_eq!(state.layout, PickerLayout::Compact);
        let rows = render_text(&mut state, 100, 16);
        let compact = rows.join("\n");
        assert!(compact.contains("[local] work / 1 zsh"));
        assert!(!compact.contains("├─ work"));

        // Ctrl-V switches to tree layout.
        assert_eq!(
            state.handle_key(KeyCode::Char('v'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.layout, PickerLayout::Tree);

        let rows = render_rows(&mut state, 100, 16);
        let plain = row_texts(&rows).join("\n");

        // Tree structure: host headers, session branches, and target leaves.
        assert!(plain.contains("[local]"));
        assert!(plain.contains("├─ work"));
        assert!(plain.contains("│  ├─ 1 zsh — ~/dev/zrex"));
        assert!(row_selected(&rows, "│  ├─ 1 zsh"));
        assert!(plain.contains("│  └─ 2 nvim"));
        assert!(plain.contains("└─ infra"));
        assert!(plain.contains("   └─ 1 ssh"));
        assert!(plain.contains("[office]"));
        assert!(plain.contains("└─ api"));
        assert!(plain.contains("   └─ 1 cargo"));
        // Does not repeat "[host] session /" on leaf rows.
        assert!(!plain.contains("[local] work /"));

        // Verify statuses are right-aligned flush against the list block's right border.
        for status in [
            "working claude",
            "blocked claude (permission)",
            "done codex",
        ] {
            let line = rows
                .iter()
                .map(|row| &row.text)
                .find(|line| line.contains(status))
                .unwrap_or_else(|| panic!("missing status {status} in output: {plain}"));
            assert!(
                line.ends_with(&format!("{status}│")),
                "expected status flush against the right border: {line:?}"
            );
            assert_eq!(
                line.width(),
                100,
                "expected the row to span the frame: {line:?}"
            );
        }

        // Typing a fuzzy query switches to flat rows with full "[host] session /" context.
        type_text(&mut state, "cargo");
        let filtered = render_text(&mut state, 100, 16).join("\n");
        assert!(filtered.contains("[office] api / 1 cargo"));
        assert!(!filtered.contains("└─ api"));

        // Clearing the query returns to tree view.
        assert_eq!(
            state.handle_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
            None
        );
        let unfiltered = render_text(&mut state, 100, 16).join("\n");
        assert!(unfiltered.contains("├─ work"));

        // Agents view (Ctrl-G) uses the same tree layout with right-aligned status,
        // excluding non-agent targets and ordering highest-priority first.
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        let rows = render_rows(&mut state, 100, 16);
        let agents = row_texts(&rows).join("\n");
        assert!(agents.contains("[local]"));
        assert!(agents.contains("└─ work"));
        assert!(agents.contains("   ├─ 2 nvim"));
        assert!(agents.contains("   └─ 1 zsh — ~/dev/zrex"));
        assert!(row_selected(&rows, "└─ 1 zsh"));
        assert!(!agents.contains("infra"));
        assert!(!agents.contains("1 ssh"));
        assert!(agents.contains("[office]"));
        assert!(agents.contains("└─ api"));
        assert!(agents.contains("   └─ 1 cargo"));
    }

    #[test]
    fn tree_view_scrolls_headers_into_view_and_handles_narrow_terminals() {
        let (targets, sessions, servers) = tree_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());
        state.set_layout(PickerLayout::Tree);

        // Header, filter box, and footer leave 5 list rows in a 12-row frame.
        // Total tree lines = 9.
        let screen = render_text(&mut state, 80, 12).join("\n");
        assert!(screen.contains("[local]"));
        assert!(screen.contains("1 zsh"));
        assert!(!screen.contains("[office]"));

        // Move down to the last target ([office] api / 1 cargo).
        for _ in 0..3 {
            assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        }
        let rows = render_rows(&mut state, 80, 12);
        let screen = row_texts(&rows).join("\n");
        assert!(screen.contains("[office]"));
        assert!(screen.contains("└─ api"));
        assert!(screen.contains("   └─ 1 cargo"));
        assert!(row_selected(&rows, "└─ 1 cargo"));
        let scrolled_tree_first = state.attach_tree_first;
        assert!(scrolled_tree_first > 0);

        // Background auto-refresh preserves tree scroll position without jumping back to 0.
        state.apply_server_update(targets, sessions, servers, None, false);
        assert_eq!(state.attach_tree_first, scrolled_tree_first);

        // Move back up to target 0: [local] and work headers scroll back into view.
        for _ in 0..3 {
            assert_eq!(state.handle_key(KeyCode::Up, KeyModifiers::NONE), None);
        }
        let rows = render_rows(&mut state, 80, 12);
        let screen = row_texts(&rows).join("\n");
        assert!(screen.contains("[local]"));
        assert!(screen.contains("├─ work"));
        assert!(screen.contains("│  ├─ 1 zsh"));
        assert!(row_selected(&rows, "│  ├─ 1 zsh"));

        // Narrow and tiny terminals render cleanly without panicking.
        for (cols, rows) in [(40, 8), (16, 7), (10, 3), (3, 2), (1, 1)] {
            render_text(&mut state, cols, rows);
        }
    }

    #[test]
    fn new_window_rename_and_kill_modes_render_grouped_tree_with_right_aligned_details() {
        // 1. NewWindow (Ctrl-T) defaults to compact, and toggles to host-grouped tree via Ctrl-V.
        let (targets, sessions, servers) = tree_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        assert_eq!(
            state.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None
        );
        let rows = render_rows(&mut state, 140, 16);
        let compact = row_texts(&rows).join("\n");
        // The dialog groups sessions under their host whatever the list layout
        // behind it is doing; only the background list follows the layout toggle.
        assert!(compact.contains("  [local]"));
        assert!(row_selected(&rows, "├─ work"));
        assert!(compact.contains("[local] work / 1 zsh"));

        assert_eq!(
            state.handle_key(KeyCode::Char('v'), KeyModifiers::CONTROL),
            None
        );
        let rows = render_rows(&mut state, 140, 16);
        let plain = row_texts(&rows).join("\n");
        assert!(plain.contains("  [local]"));
        assert!(plain.contains("  ├─ work"));
        assert!(row_selected(&rows, "├─ work"));
        assert!(plain.contains("  └─ infra"));
        assert!(plain.contains("  [office]"));
        assert!(plain.contains("  └─ api"));
        // Tree rows drop the flat "[host] session /" prefix.
        assert!(!plain.contains("[local] work /"));

        // 2. Kill (Ctrl-K) nests Session -> Window -> Block under [host] with right-aligned details.
        let (targets, sessions, servers) = split_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        state.set_layout(PickerLayout::Tree);
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );
        let rows = render_rows(&mut state, 100, 16);
        let plain = row_texts(&rows).join("\n");
        assert!(plain.contains("  [local]"));
        assert!(plain.contains("  ├─ Session  work"));
        assert!(plain.contains("  │  └─ Window   2 dev"));
        assert!(plain.contains("  │     └─ Block    2.1 editor"));
        assert!(row_selected(&rows, "└─ Block    2.1 editor"));
        assert!(plain.contains("  └─ Session  idle"));

        // Details on Kill rows are right-aligned flush against the dialog's right border.
        for detail in ["(2 windows, 3 blocks)", "(2 blocks)", "(no windows)"] {
            let line = rows
                .iter()
                .map(|row| &row.text)
                .find(|line| line.contains(detail))
                .unwrap_or_else(|| panic!("missing detail {detail} in output: {plain}"));
            // The 72-column dialog is centred in the 100-column frame, so its right
            // border sits at column 85 and the detail must end right before it.
            let flush = format!("{detail}│");
            let index = line.find(&flush).unwrap_or_else(|| {
                panic!("missing detail flush against the dialog border: {line:?}")
            });
            assert_eq!(
                line[..index].width() + detail.width(),
                85,
                "expected the detail to end at the dialog right border: {line:?}"
            );
        }

        // 3. Rename (Ctrl-R) uses the same nested tree layout.
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        let rows = render_rows(&mut state, 100, 16);
        let rename = row_texts(&rows).join("\n");
        assert!(rename.contains("  [local]"));
        assert!(rename.contains("  ├─ Session  work"));
        assert!(rename.contains("  │  └─ Window   2 dev"));
        assert!(rename.contains("  │     └─ Block    2.1 editor"));
        assert!(row_selected(&rows, "└─ Block    2.1 editor"));
        assert!(rename.contains("  └─ Session  idle"));
    }
}
