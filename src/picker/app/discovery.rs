//! Server discovery as the model sees it: passes numbered by epoch, and the
//! per-server results merged into one list.

use std::mem;

use super::{App, DiscoveryMsg, Effect};
use crate::config::Server;
use crate::discovery::{DiscoveryEvent, ProbeOutcome};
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
            if app.is_attach_mode() {
                apply_discovery(app, event, still_loading) || !silent
            } else {
                app.pending_updates.push(event);
                !silent
            }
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

/// Applies the results that waited for a dialog to close, because the dialog
/// points into the list they change.
pub(super) fn apply_pending(app: &mut App) -> bool {
    if app.pending_updates.is_empty() || !app.is_attach_mode() {
        return false;
    }
    let still_loading = app.discovering;
    let mut changed = false;
    for event in mem::take(&mut app.pending_updates) {
        changed |= apply_discovery(app, event, still_loading);
    }
    changed
}

impl App {
    /// Starts a new pass. What an earlier one still sends is dropped.
    pub(in crate::picker) fn request_discovery(&mut self, silent: bool, effects: &mut Vec<Effect>) {
        self.supersede_discovery();
        self.discovery_silent = silent;
        self.discovering = true;
        effects.push(Effect::Discover { silent });
    }

    /// Drops what the current pass has yet to say, along with the results that
    /// wait for a dialog: they can describe the servers as they were before a
    /// change.
    fn supersede_discovery(&mut self) {
        self.discovery_epoch += 1;
        self.discovering = false;
        self.pending_updates.clear();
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
                let rerun = self.discovering || !self.pending_updates.is_empty();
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
    use crate::picker::app::{AttachOutcome, Feedback, FocusTarget, ManageResult, Msg, send_key};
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
            assert_eq!(update(&mut app, next_pass), [Effect::Discover { silent }]);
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
        // This waits for the dialog to close.
        server_result(
            &mut app,
            epoch,
            connected_blocks(0, "office", &["block:1", "block:2"]),
        );
        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Manage(_), Effect::Discover { silent: true }]
            ),
            "the pass runs again: {effects:?}"
        );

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
    fn a_manage_runs_a_finished_pass_again_when_its_results_still_wait() {
        let mut app = app_fixture();
        app.request_discovery(true, &mut Vec::new());
        let epoch = app.discovery_epoch;
        server_result(&mut app, epoch, connected_event("office"));
        send_key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        server_result(&mut app, epoch, connected_event("office"));
        update(&mut app, Msg::Discovery(DiscoveryMsg::Finished { epoch }));
        assert!(!app.discovering);

        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(
            matches!(
                effects.as_slice(),
                [Effect::Manage(_), Effect::Discover { silent: true }]
            ),
            "{effects:?}"
        );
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
