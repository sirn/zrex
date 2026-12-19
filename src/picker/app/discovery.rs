//! Server discovery as the model sees it: passes numbered by epoch, and the
//! per-server results merged into one list.

use std::mem;

use super::manage::reconcile_dialog_selection;
use super::{App, DiscoveryMsg, Effect, Mode, NO_SERVER};
use crate::config::Server;
use crate::discovery::{DiscoveryEvent, ProbeOutcome};
use crate::picker::listing::manage_choices;
use crate::picker::model::SessionChoice;
use crate::picker::{ServerDiscovery, missing_views_warning};
use crate::text::clean_one_line;

pub(in crate::picker) type ServerDiscoveryEvent = DiscoveryEvent<ServerDiscovery>;

pub(super) fn update_discovery(
    app: &mut App,
    msg: DiscoveryMsg,
    effects: &mut Vec<Effect>,
) -> bool {
    if msg.epoch() != app.discovery_epoch {
        return false;
    }
    let silent = app.discovery_silent;
    match msg {
        DiscoveryMsg::Started { pending, .. } => {
            if !silent {
                app.set_loading(pending, !app.initial_pass);
            }
            !silent
        }
        DiscoveryMsg::Server { event, pending, .. } => {
            if let ProbeOutcome::Connected { server, value } = &event.outcome {
                effects.push(Effect::RestoreForwards {
                    server: server.clone(),
                    live: value.sessions.iter().map(|(id, _)| id.clone()).collect(),
                });
            }
            let still_loading = !pending.is_empty();
            if !silent {
                app.set_loading(pending, !app.initial_pass);
            }
            apply_discovery(app, event, still_loading) || !silent
        }
        DiscoveryMsg::Finished { .. } => {
            app.discovering = false;
            app.refresh_at = None;
            if !silent {
                app.finish_loading();
            }
            let first_pass = mem::take(&mut app.initial_pass);
            if first_pass && app.servers.is_empty() && app.has_no_sources() {
                effects.push(Effect::NoServer);
                return false;
            }
            !silent
        }
    }
}

/// Merges one server's result into the list. Returns false when the event
/// leaves the list as it is.
pub(super) fn apply_discovery(
    app: &mut App,
    event: ServerDiscoveryEvent,
    still_loading: bool,
) -> bool {
    let silent = app.discovery_silent;
    // A silent pass keeps what is listed when a server fails to answer it.
    if silent && matches!(event.outcome, ProbeOutcome::Failed { .. }) {
        return false;
    }
    let mut warning = None;
    app.change_entries(still_loading, |app| warning = app.apply_event(event));
    if !silent {
        app.discovery_warnings.extend(warning);
    }
    true
}

impl App {
    /// Starts a new pass. What an earlier one still sends is dropped.
    pub(in crate::picker) fn request_discovery(&mut self, silent: bool, effects: &mut Vec<Effect>) {
        self.supersede_discovery();
        self.discovery_silent = silent;
        self.discovering = true;
        effects.push(Effect::Discover);
    }

    /// Drops what the current pass has yet to say: it can describe the servers
    /// as they were before a change.
    fn supersede_discovery(&mut self) {
        self.discovery_epoch += 1;
        self.discovering = false;
    }

    /// An action the user asks for ends the first pass as such, and one that
    /// changes what the servers hold also supersedes the running pass. A key
    /// asks for one effect at most, so `effects[first_new]` is all of it.
    pub(super) fn note_action(&mut self, first_new: usize, effects: &mut Vec<Effect>) {
        match effects.get(first_new) {
            Some(Effect::Attach(_)) => {
                self.initial_pass = false;
                self.supersede_discovery();
            }
            Some(Effect::Manage(_)) => {
                self.initial_pass = false;
                // A pass that still owes results runs again, or the servers
                // it has not listed would stay away until the next refresh.
                // The new pass lists the servers as the manage left them only
                // because the runtime runs effects in order and finishes
                // `Manage` before it starts `Discover`.
                let rerun = self.discovering;
                self.supersede_discovery();
                if rerun {
                    self.request_discovery(self.discovery_silent, effects);
                }
            }
            Some(Effect::OpenForwards(_) | Effect::Forward(_)) => self.initial_pass = false,
            _ => {}
        }
    }

    /// True when the first pass had nothing to try at all.
    pub(in crate::picker) fn has_no_sources(&self) -> bool {
        !self.has_configured_sources && !self.attempted_any
    }

    /// Lists one server again after a change to it. Tunnels are not queried
    /// then, so the listed ones stay.
    pub(super) fn relist_server(&mut self, server_index: usize, mut discovery: ServerDiscovery) {
        discovery.forwards = self
            .forwards
            .iter()
            .filter(|(index, _)| *index == server_index)
            .map(|(_, entry)| entry.clone())
            .collect();
        self.replace_server(server_index, discovery);
    }

    /// Keeps an open dialog or tab on what it pointed at before the listed
    /// servers changed. Indexes shift when a server comes or goes, and two
    /// servers can use the same session id, so a stale index would name
    /// another server's session. `old_servers` are the servers with their slots.
    pub(super) fn follow_mode(
        &mut self,
        old_servers: &[(usize, Server)],
        old_window_session: Option<SessionChoice>,
    ) {
        // The slot alone does not name a server: slot 0 holds whichever local
        // one answers first.
        let moved = |index: usize| {
            let (slot, server) = old_servers.get(index)?;
            let index = self.server_slots.binary_search(slot).ok()?;
            (self.servers[index].address == server.address).then_some(index)
        };
        match &mut self.mode {
            Mode::Attach => {}
            Mode::NewSession { server, .. } => {
                if self.servers.is_empty() {
                    self.mode = Mode::Attach;
                    return;
                }
                server.follow(moved(server.index), self.servers.len(), "server");
            }
            Mode::NewWindow { session, .. } => {
                if self.sessions.is_empty() {
                    self.mode = Mode::Attach;
                    return;
                }
                let same = old_window_session.and_then(|old| {
                    let server_index = moved(old.server_index)?;
                    self.sessions.iter().position(|choice| {
                        choice.server_index == server_index && choice.session_id == old.session_id
                    })
                });
                session.follow(same, self.sessions.len(), "session");
            }
            Mode::Rename {
                anchor, selected, ..
            }
            | Mode::Kill {
                anchor, selected, ..
            } => {
                anchor.server_index = moved(anchor.server_index).unwrap_or(NO_SERVER);
                let target = &mut selected.target;
                target.server_index = moved(target.server_index).unwrap_or(NO_SERVER);
                let choices = manage_choices(self);
                reconcile_dialog_selection(self, &choices);
            }
            Mode::Forwards(view) => {
                view.server_index = moved(view.server_index).unwrap_or(NO_SERVER);
            }
        }
    }

    /// Returns the warning the result raises, if any.
    fn apply_event(&mut self, event: ServerDiscoveryEvent) -> Option<String> {
        if !matches!(event.outcome, ProbeOutcome::Skipped) {
            self.attempted_any = true;
        }
        let warning = event.outcome.warning_message();
        match event.outcome {
            ProbeOutcome::Connected {
                server,
                value: discovery,
            } => self.upsert_server(event.slot, server, discovery),
            ProbeOutcome::Skipped => {
                self.remove_slot(event.slot);
                None
            }
            ProbeOutcome::Failed { .. } => {
                self.remove_slot(event.slot);
                warning
            }
        }
    }

    fn upsert_server(
        &mut self,
        slot: usize,
        server: Server,
        discovery: ServerDiscovery,
    ) -> Option<String> {
        match self.server_slots.binary_search(&slot) {
            Ok(server_index) => {
                self.servers[server_index] = server;
                self.replace_server(server_index, discovery)
            }
            Err(insert_idx) => {
                self.server_slots.insert(insert_idx, slot);
                self.servers.insert(insert_idx, server);
                for session in &mut self.sessions {
                    if session.server_index >= insert_idx {
                        session.server_index += 1;
                    }
                }
                for target in &mut self.targets {
                    if target.server_index >= insert_idx {
                        target.server_index += 1;
                    }
                }
                for (index, _) in &mut self.forwards {
                    if *index >= insert_idx {
                        *index += 1;
                    }
                }
                self.replace_server(insert_idx, discovery)
            }
        }
    }

    fn remove_slot(&mut self, slot: usize) {
        let Ok(remove_idx) = self.server_slots.binary_search(&slot) else {
            return;
        };
        let _ = self.replace_server(
            remove_idx,
            ServerDiscovery {
                sessions: Vec::new(),
                targets: Vec::new(),
                missing_views: 0,
                forwards: Vec::new(),
            },
        );
        self.server_slots.remove(remove_idx);
        self.servers.remove(remove_idx);
        for session in &mut self.sessions {
            if session.server_index > remove_idx {
                session.server_index -= 1;
            }
        }
        for target in &mut self.targets {
            if target.server_index > remove_idx {
                target.server_index -= 1;
            }
        }
        for (index, _) in &mut self.forwards {
            if *index > remove_idx {
                *index -= 1;
            }
        }
    }

    fn replace_server(
        &mut self,
        server_index: usize,
        discovery: ServerDiscovery,
    ) -> Option<String> {
        let server_name = clean_one_line(&self.servers[server_index].name);
        let warning = missing_views_warning(&server_name, discovery.missing_views);

        let old_sessions = mem::take(&mut self.sessions);
        let old_targets = mem::take(&mut self.targets);
        let replacement_forwards = discovery.forwards;
        let mut new_sessions = Vec::with_capacity(old_sessions.len() + discovery.sessions.len());
        let mut new_targets = Vec::with_capacity(old_targets.len() + discovery.targets.len());

        let mut old_session_map: Vec<Option<usize>> = vec![None; old_sessions.len()];
        let mut replacement_session_offset = None;
        for (old_idx, session) in old_sessions.into_iter().enumerate() {
            if session.server_index == server_index {
                continue;
            }
            if replacement_session_offset.is_none() && session.server_index > server_index {
                replacement_session_offset = Some(new_sessions.len());
                for (session_id, label) in &discovery.sessions {
                    new_sessions.push(SessionChoice {
                        server_index,
                        server_name: server_name.clone(),
                        session_id: session_id.clone(),
                        label: label.clone(),
                    });
                }
            }
            old_session_map[old_idx] = Some(new_sessions.len());
            new_sessions.push(session);
        }
        let replacement_session_offset = replacement_session_offset.unwrap_or_else(|| {
            let offset = new_sessions.len();
            for (session_id, label) in discovery.sessions {
                new_sessions.push(SessionChoice {
                    server_index,
                    server_name: server_name.clone(),
                    session_id,
                    label,
                });
            }
            offset
        });

        let mut inserted_targets = false;
        let mut replacement_targets = discovery.targets;
        for mut target in old_targets {
            if target.server_index == server_index {
                continue;
            }
            if !inserted_targets && target.server_index > server_index {
                for mut replacement in mem::take(&mut replacement_targets) {
                    replacement.server_index = server_index;
                    replacement.session_index += replacement_session_offset;
                    new_targets.push(replacement);
                }
                inserted_targets = true;
            }
            if let Some(mapped) = old_session_map.get(target.session_index).copied().flatten() {
                target.session_index = mapped;
                new_targets.push(target);
            }
        }
        if !inserted_targets {
            for mut replacement in replacement_targets {
                replacement.server_index = server_index;
                replacement.session_index += replacement_session_offset;
                new_targets.push(replacement);
            }
        }

        self.sessions = new_sessions;
        self.targets = new_targets;
        self.forwards.retain(|(index, _)| *index != server_index);
        self.forwards.extend(
            replacement_forwards
                .into_iter()
                .map(|entry| (server_index, entry)),
        );
        self.forwards.sort_by_key(|(index, _)| *index);
        warning
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use crossterm::event::{KeyCode, KeyModifiers};

    use super::*;
    use crate::forward::tunnel::{ForwardEntry, ForwardState};
    use crate::picker::app::{
        AttachOutcome, AttachSelection, Feedback, FocusTarget, ManageResult, Msg, send_key,
        split_fixture, type_text,
    };
    use crate::picker::model::{ProgramState, test_target};
    use crate::session::TunnelFlavor;

    fn app_fixture() -> App {
        App::new(Vec::new(), Vec::new(), Vec::new())
    }

    fn connected_event(name: &str) -> ServerDiscoveryEvent {
        connected_blocks(0, name, &["block:1"])
    }

    /// A server with one session that holds `blocks`.
    fn connected_blocks(slot: usize, name: &str, blocks: &[&str]) -> ServerDiscoveryEvent {
        DiscoveryEvent {
            slot,
            outcome: ProbeOutcome::Connected {
                server: Server {
                    name: name.to_owned(),
                    address: "http://127.0.0.1:1".parse().unwrap(),
                },
                value: ServerDiscovery {
                    sessions: vec![("session:1".to_owned(), "work".to_owned())],
                    targets: blocks
                        .iter()
                        .map(|block| {
                            let label = format!("[{name}] work / {block}");
                            test_target(0, 0, &label, "session:1", block)
                        })
                        .collect(),
                    missing_views: 0,
                    forwards: Vec::new(),
                },
            },
        }
    }

    fn discovery_of(event: ServerDiscoveryEvent) -> ServerDiscovery {
        let ProbeOutcome::Connected { value, .. } = event.outcome else {
            panic!("the event connected");
        };
        value
    }

    fn test_forward(block_id: &str) -> ForwardEntry {
        ForwardEntry {
            server: Some("office".to_owned()),
            session_id: "session:1".to_owned(),
            session_label: "work".to_owned(),
            block_id: block_id.to_owned(),
            state: ForwardState::Active,
            flavor: TunnelFlavor::Dial,
            ssh_agent: false,
            client: None,
            listen: Some("127.0.0.1:8080".to_owned()),
            connect: Some("127.0.0.1:3000".to_owned()),
            connections: 0,
            owned_locally: false,
        }
    }

    fn update(app: &mut App, msg: Msg) -> Vec<Effect> {
        let mut effects = Vec::new();
        app.update(msg, &mut effects);
        effects
    }

    fn server_result(app: &mut App, epoch: u64, event: ServerDiscoveryEvent) -> Vec<Effect> {
        update(
            app,
            Msg::Discovery(DiscoveryMsg::Server {
                epoch,
                event,
                pending: Vec::new(),
            }),
        )
    }

    fn blocks(app: &App) -> Vec<&str> {
        app.targets
            .iter()
            .map(|target| target.block_id.as_str())
            .collect()
    }

    #[test]
    fn stale_discovery_messages_are_dropped_after_attach() {
        let mut app = app_fixture();
        app.discovery_epoch = 7;
        let effects = server_result(&mut app, 6, connected_event("theia"));
        assert!(
            app.servers.is_empty(),
            "a cycle from before attach must not land"
        );
        assert!(effects.is_empty());

        server_result(&mut app, 7, connected_event("theia"));
        assert_eq!(app.servers.len(), 1);
    }

    #[test]
    fn a_refresh_and_an_attach_supersede_the_pass_before() {
        let attached = || {
            Msg::Attached(AttachOutcome::Return {
                focus: None,
                feedback: None,
            })
        };
        for (next_pass, silent) in [(Msg::RefreshDue, true), (attached(), false)] {
            let mut app = app_fixture();
            let old = app.discovery_epoch;
            assert_eq!(update(&mut app, next_pass), [Effect::Discover]);
            assert_eq!(app.discovery_silent, silent);
            assert_ne!(app.discovery_epoch, old);

            server_result(&mut app, old, connected_event("theia"));
            update(
                &mut app,
                Msg::Discovery(DiscoveryMsg::Finished { epoch: old }),
            );
            assert!(app.targets.is_empty(), "silent: {silent}");
            assert!(app.discovering, "the old pass does not end the new one");
        }
    }

    #[test]
    fn a_snapshot_from_before_a_kill_does_not_bring_the_row_back() {
        let mut app = app_fixture();
        app.request_discovery(true, &mut Vec::new());
        let epoch = app.discovery_epoch;
        server_result(
            &mut app,
            epoch,
            connected_blocks(0, "office", &["block:1", "block:2"]),
        );

        send_key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        // The pass is still running, so the kill has to run it again.
        server_result(
            &mut app,
            epoch,
            connected_blocks(0, "office", &["block:1", "block:2"]),
        );
        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(effects.as_slice(), [Effect::Manage(_), Effect::Discover]),
            "the pass runs again: {effects:?}"
        );
        assert!(app.discovery_silent);

        update(
            &mut app,
            Msg::ManageDone(ManageResult {
                feedback: Feedback {
                    text: "Killed block".to_owned(),
                    is_error: false,
                },
                refreshed: Some((0, discovery_of(connected_blocks(0, "office", &["block:1"])))),
            }),
        );
        assert_eq!(blocks(&app), ["block:1"]);
        // Sent before the pass stopped, and applied after the result.
        server_result(
            &mut app,
            epoch,
            connected_blocks(0, "office", &["block:1", "block:2"]),
        );
        assert_eq!(blocks(&app), ["block:1"]);
    }

    fn office(slot: usize, state: ProgramState, title: &str) -> ServerDiscoveryEvent {
        let mut event = connected_blocks(slot, "office", &["block:1"]);
        if let ProbeOutcome::Connected { value, .. } = &mut event.outcome {
            value.targets = vec![value.targets.remove(0).with_status(state, title)];
        }
        event
    }

    fn failed(slot: usize, error: &'static str) -> ServerDiscoveryEvent {
        DiscoveryEvent {
            slot,
            outcome: ProbeOutcome::Failed {
                server: None,
                error: anyhow!(error),
            },
        }
    }

    #[test]
    fn a_later_timeout_keeps_the_reachable_server_and_surfaces_its_warning() {
        let mut app = app_fixture();
        apply_discovery(&mut app, connected_blocks(0, "local", &["block:1"]), true);
        app.reset_after_attach(
            Some(FocusTarget {
                server_name: "local".to_owned(),
                session_id: "session:2".to_owned(),
                block_id: "block:2".to_owned(),
            }),
            None,
        );

        apply_discovery(&mut app, failed(1, "remote: discovery timed out"), true);
        assert_eq!(app.servers.len(), 1);
        assert_eq!(app.targets.len(), 1);
        assert_eq!(app.discovery_warnings, ["remote: discovery timed out"]);

        // A later success replaces slot 0 in place, adds the new session, and
        // reaches the focus in it.
        let mut event = connected_event("local");
        if let ProbeOutcome::Connected { value, .. } = &mut event.outcome {
            value
                .sessions
                .push(("session:2".to_owned(), "fresh".to_owned()));
            value.targets.push(test_target(
                0,
                1,
                "[local] fresh / block:2",
                "session:2",
                "block:2",
            ));
        }
        apply_discovery(&mut app, event, false);
        assert_eq!(blocks(&app), ["block:1", "block:2"]);
        assert_eq!(app.sessions.len(), 2);
        assert_eq!(app.attach_selected, 1);
    }

    #[test]
    fn a_silent_pass_updates_status_and_ignores_transient_failures() {
        let mut app = app_fixture();
        apply_discovery(&mut app, office(1, ProgramState::Working, "working"), false);
        app.request_discovery(true, &mut Vec::new());
        let status = |app: &App| app.targets[0].status.as_ref().map(|s| s.state);
        assert_eq!(status(&app), Some(ProgramState::Working));

        assert!(!apply_discovery(
            &mut app,
            failed(1, "office: discovery timed out"),
            false
        ));
        assert_eq!(app.targets.len(), 1);
        assert!(app.discovery_warnings.is_empty());

        assert!(apply_discovery(
            &mut app,
            office(1, ProgramState::Done, "done"),
            false
        ));
        assert_eq!(app.targets.len(), 1);
        assert_eq!(status(&app), Some(ProgramState::Done));
    }

    #[test]
    fn servers_keep_slot_order_however_they_answer() {
        let mut app = app_fixture();
        // Slot 2 arrives first, then slot 0, then slot 1.
        for (slot, name) in [(2, "beta"), (0, "local"), (1, "alpha")] {
            let block = format!("b:{name}");
            app.apply_event(connected_blocks(slot, name, &[&block]));
        }
        let sessions = |app: &App| {
            app.sessions
                .iter()
                .map(|s| (s.server_index, s.server_name.clone()))
                .collect::<Vec<_>>()
        };
        let targets = |app: &App| {
            app.targets
                .iter()
                .map(|t| (t.server_index, t.session_index, t.block_id.clone()))
                .collect::<Vec<_>>()
        };
        let session = |index: usize, name: &str| (index, name.to_owned());
        let target = |index: usize, name: &str| (index, index, format!("b:{name}"));

        assert_eq!(app.server_names(), ["local", "alpha", "beta"]);
        assert_eq!(
            sessions(&app),
            [session(0, "local"), session(1, "alpha"), session(2, "beta")]
        );
        assert_eq!(
            targets(&app),
            [target(0, "local"), target(1, "alpha"), target(2, "beta")]
        );

        // alpha times out later: its entries go and beta moves up.
        let warning = app.apply_event(failed(1, "alpha: discovery timed out"));
        assert_eq!(warning.as_deref(), Some("alpha: discovery timed out"));
        assert_eq!(app.server_names(), ["local", "beta"]);
        assert_eq!(sessions(&app), [session(0, "local"), session(1, "beta")]);
        assert_eq!(targets(&app), [target(0, "local"), target(1, "beta")]);
    }

    #[test]
    fn results_that_land_behind_a_dialog_need_no_second_pass() {
        let mut app = app_fixture();
        app.request_discovery(true, &mut Vec::new());
        let epoch = app.discovery_epoch;
        server_result(&mut app, epoch, connected_event("office"));
        send_key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        server_result(
            &mut app,
            epoch,
            connected_blocks(0, "office", &["block:1", "block:2"]),
        );
        assert_eq!(blocks(&app), ["block:1", "block:2"]);
        update(&mut app, Msg::Discovery(DiscoveryMsg::Finished { epoch }));
        assert!(!app.discovering);

        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(effects.as_slice(), [Effect::Manage(_)]),
            "{effects:?}"
        );
    }

    /// `office` in slot 1, with a dialog or tab that `key` opened on it. Every
    /// server in these tests lists the same session and block ids.
    fn opened_on_office(key: char) -> App {
        let mut app = app_fixture();
        apply_discovery(&mut app, connected_event_in(1, "office"), false);
        send_key(&mut app, KeyCode::Char(key), KeyModifiers::CONTROL);
        app
    }

    fn connected_event_in(slot: usize, name: &str) -> ServerDiscoveryEvent {
        connected_blocks(slot, name, &["block:1"])
    }

    /// The index of the server that the open dialog or tab acts on.
    fn mode_server(app: &App) -> usize {
        match &app.mode {
            Mode::NewSession { server, .. } => server.index,
            Mode::NewWindow { session, .. } => app.sessions[session.index].server_index,
            Mode::Rename { selected, .. } | Mode::Kill { selected, .. } => {
                selected.target.server_index
            }
            Mode::Forwards(view) => view.server_index,
            Mode::Attach => panic!("a dialog or tab is open"),
        }
    }

    #[test]
    fn dialogs_and_tabs_stay_on_their_server_when_indexes_shift() {
        for key in ['n', 't', 'r', 'k', 'f'] {
            let mut app = opened_on_office(key);
            assert_eq!(mode_server(&app), 0, "Ctrl-{key}");
            apply_discovery(&mut app, connected_event_in(0, "local"), false);
            assert_eq!(mode_server(&app), 1, "Ctrl-{key}: a server above appeared");
            apply_discovery(&mut app, skipped(0), false);
            assert_eq!(mode_server(&app), 0, "Ctrl-{key}: it went away");
        }
    }

    #[test]
    fn a_dialog_whose_server_is_gone_acts_on_no_other_server() {
        for key in ['r', 'k'] {
            let mut app = opened_on_office(key);
            apply_discovery(&mut app, connected_event_in(0, "local"), false);
            apply_discovery(&mut app, skipped(1), false);
            assert!(
                matches!(app.mode, Mode::Attach),
                "Ctrl-{key} has nothing left to offer"
            );
        }
        let mut app = opened_on_office('f');
        apply_discovery(&mut app, connected_event_in(0, "local"), false);
        apply_discovery(&mut app, skipped(1), false);
        assert!(app.servers.get(mode_server(&app)).is_none());

        for key in ['n', 't'] {
            let mut app = opened_on_office(key);
            apply_discovery(&mut app, skipped(1), false);
            assert!(
                matches!(app.mode, Mode::Attach),
                "Ctrl-{key} has nothing to pick"
            );
        }
    }

    /// What Enter asks for in the dialog that `key` opens, with the name `dev`.
    fn create(key: char, index: usize) -> Vec<Effect> {
        let label = Some("dev".to_owned());
        vec![Effect::Attach(match key {
            'n' => AttachSelection::NewSession {
                server_index: index,
                label,
            },
            _ => AttachSelection::NewWindow {
                session_index: index,
                label,
            },
        })]
    }

    fn enter(app: &mut App) -> Vec<Effect> {
        send_key(app, KeyCode::Enter, KeyModifiers::NONE)
    }

    /// The dialog that `key` opened on `office`, with a typed name, after
    /// `office` went away and left `local` and `beta`.
    fn fallen_back(key: char) -> App {
        let mut app = opened_on_office(key);
        type_text(&mut app, "dev");
        apply_discovery(&mut app, connected_event_in(0, "local"), false);
        apply_discovery(&mut app, connected_event_in(2, "beta"), false);
        apply_discovery(&mut app, skipped(1), false);
        app
    }

    #[test]
    fn a_create_dialog_asks_for_a_second_enter_after_a_fallback() {
        for key in ['n', 't'] {
            let mut app = fallen_back(key);
            assert_eq!(enter(&mut app), vec![], "Ctrl-{key}");
            assert_eq!(enter(&mut app), create(key, 0), "Ctrl-{key}");
        }
    }

    #[test]
    fn a_move_after_a_fallback_lets_enter_create_in_one_press() {
        for key in ['n', 't'] {
            for step in [KeyCode::Up, KeyCode::Down, KeyCode::Tab, KeyCode::BackTab] {
                let mut app = fallen_back(key);
                send_key(&mut app, step, KeyModifiers::NONE);
                assert_eq!(enter(&mut app), create(key, 1), "Ctrl-{key} {step:?}");
            }
        }
    }

    /// Neither says that the user saw where the cursor went.
    #[test]
    fn a_refresh_or_typing_after_a_fallback_does_not_confirm_a_create() {
        for key in ['n', 't'] {
            let mut app = fallen_back(key);
            send_key(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
            type_text(&mut app, "v");
            apply_discovery(&mut app, connected_event_in(0, "local"), false);
            assert_eq!(enter(&mut app), vec![], "Ctrl-{key}");
            assert_eq!(enter(&mut app), create(key, 0), "Ctrl-{key}");
        }
    }

    /// Opens the other create dialog from the open one, and types a name in it.
    fn switch(app: &mut App, to: char) {
        send_key(app, KeyCode::Char(to), KeyModifiers::CONTROL);
        type_text(app, "dev");
    }

    #[test]
    fn a_create_dialog_opened_from_another_still_asks_for_a_second_enter() {
        for (from, to) in [('n', 't'), ('t', 'n')] {
            let mut app = fallen_back(from);
            switch(&mut app, to);
            assert_eq!(enter(&mut app), vec![], "Ctrl-{from} Ctrl-{to}");
            assert_eq!(enter(&mut app), create(to, 0), "Ctrl-{from} Ctrl-{to}");

            let mut app = fallen_back(from);
            switch(&mut app, to);
            switch(&mut app, from);
            assert_eq!(enter(&mut app), vec![], "Ctrl-{from} and back");
            assert_eq!(enter(&mut app), create(from, 0), "Ctrl-{from} and back");
        }
    }

    #[test]
    fn a_create_dialog_opened_from_an_armed_one_needs_one_enter() {
        for (from, to) in [('n', 't'), ('t', 'n')] {
            let mut app = opened_on_office(from);
            switch(&mut app, to);
            assert_eq!(enter(&mut app), create(to, 0), "Ctrl-{to}: no fallback");

            let mut app = fallen_back(from);
            send_key(&mut app, KeyCode::Down, KeyModifiers::NONE);
            switch(&mut app, to);
            assert_eq!(enter(&mut app), create(to, 1), "Ctrl-{to}: after a move");

            let mut app = fallen_back(from);
            assert_eq!(enter(&mut app), vec![]);
            switch(&mut app, to);
            assert_eq!(enter(&mut app), create(to, 0), "Ctrl-{to}: after Enter");
        }
    }

    #[test]
    fn a_create_dialog_whose_server_stays_needs_one_enter() {
        for key in ['n', 't'] {
            let mut app = opened_on_office(key);
            type_text(&mut app, "dev");
            apply_discovery(&mut app, connected_event_in(0, "local"), false);
            apply_discovery(&mut app, connected_event_in(1, "office"), false);
            assert_eq!(enter(&mut app), create(key, 1), "Ctrl-{key}");

            let mut app = opened_on_office(key);
            type_text(&mut app, "dev");
            apply_discovery(&mut app, connected_event_in(0, "local"), false);
            apply_discovery(&mut app, skipped(0), false);
            assert_eq!(enter(&mut app), create(key, 0), "Ctrl-{key}");
        }
    }

    #[test]
    fn the_new_window_dialog_follows_its_session_within_a_server() {
        // The dialog is on the second session, and one of the two closes.
        let after_closing = |closed: &str| {
            let (_, sessions, servers) = split_fixture();
            let mut app = App::new(Vec::new(), sessions.clone(), servers.clone());
            send_key(&mut app, KeyCode::Char('t'), KeyModifiers::CONTROL);
            send_key(&mut app, KeyCode::Down, KeyModifiers::NONE);
            type_text(&mut app, "dev");
            let mut left = sessions;
            left.retain(|session| session.session_id != closed);
            app.apply_server_update(Vec::new(), left, servers, None, false);
            app
        };

        let mut app = after_closing("session:1");
        assert_eq!(enter(&mut app), create('t', 0), "its own session is left");

        let mut app = after_closing("session:empty");
        assert_eq!(enter(&mut app), vec![], "only the other session is left");
        assert_eq!(enter(&mut app), create('t', 0));
    }

    /// Slot 0 holds whichever local server answers first.
    #[test]
    fn another_address_in_the_same_slot_is_another_server() {
        let local_at = |address: &str| {
            let mut event = connected_event_in(0, "local");
            if let ProbeOutcome::Connected { server, .. } = &mut event.outcome {
                server.address = address.parse().expect("test address");
            }
            event
        };
        let replaced = |key: char| {
            let mut app = app_fixture();
            apply_discovery(&mut app, local_at("http://127.0.0.1:1"), false);
            send_key(&mut app, KeyCode::Char(key), KeyModifiers::CONTROL);
            if matches!(key, 'n' | 't') {
                type_text(&mut app, "dev");
            }
            apply_discovery(&mut app, local_at("http://127.0.0.1:2"), false);
            app
        };

        for key in ['n', 't'] {
            let mut app = replaced(key);
            assert_eq!(enter(&mut app), vec![], "Ctrl-{key}");
            assert_eq!(enter(&mut app), create(key, 0), "Ctrl-{key}");
        }
        for key in ['r', 'k'] {
            assert!(
                matches!(replaced(key).mode, Mode::Attach),
                "Ctrl-{key} has nothing left to offer"
            );
        }
        let app = replaced('f');
        assert!(app.servers.get(mode_server(&app)).is_none());
    }

    fn skipped(slot: usize) -> ServerDiscoveryEvent {
        DiscoveryEvent {
            slot,
            outcome: ProbeOutcome::Skipped,
        }
    }

    #[test]
    fn only_a_pass_that_shows_progress_reports_missing_windows() {
        let partial = || {
            let mut event = connected_event("office");
            if let ProbeOutcome::Connected { value, .. } = &mut event.outcome {
                value.missing_views = 1;
            }
            event
        };
        let mut app = app_fixture();
        app.request_discovery(true, &mut Vec::new());
        apply_discovery(&mut app, partial(), false);
        assert!(app.discovery_warnings.is_empty());

        app.request_discovery(false, &mut Vec::new());
        apply_discovery(&mut app, partial(), false);
        assert_eq!(
            app.discovery_warnings,
            ["office: could not list windows for 1 session(s)"]
        );
    }

    #[test]
    fn a_manage_with_no_pass_running_starts_none() {
        let mut app = app_fixture();
        apply_discovery(&mut app, connected_event("office"), false);
        send_key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(effects.as_slice(), [Effect::Manage(_)]),
            "{effects:?}"
        );
    }

    #[test]
    fn a_manage_result_keeps_the_tunnels_it_did_not_list() {
        let mut app = app_fixture();
        let mut event = connected_event("office");
        if let ProbeOutcome::Connected { value, .. } = &mut event.outcome {
            value.forwards = vec![test_forward("block:forward")];
        }
        apply_discovery(&mut app, event, false);

        app.relist_server(0, discovery_of(connected_event("office")));
        assert_eq!(app.forwards, [(0, test_forward("block:forward"))]);
    }
}
