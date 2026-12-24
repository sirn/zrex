//! Forwards as the model sees them: the dialog and the busy text go up before
//! the runtime acts, and what the runtime reports lands here.

use super::{App, ForwardOutcome, ForwardsList, ForwardsMsg, ForwardsTarget, Mode};
use crate::picker::forwards::{ForwardsAction, ForwardsView, parse_custom_spec};

/// Opens the dialog while its lists load.
pub(super) fn open_forwards_modal(app: &mut App, target: &ForwardsTarget) {
    // The executor reports a server that is gone.
    let Some(server_name) = app.server_name(target.server_index) else {
        return;
    };
    app.mode = Mode::Forwards(Box::new(ForwardsView::new(
        target.server_index,
        server_name,
        target.session_id.clone(),
        target.session_label.clone(),
        target.block_id.clone(),
    )));
    app.set_busy("Loading forwards…");
}

pub(super) fn begin_forwards_action(app: &mut App, action: &ForwardsAction) {
    let Mode::Forwards(view) = &app.mode else {
        return;
    };
    let busy = match action {
        ForwardsAction::ForwardPort { port, .. } => format!("Forwarding port {}…", port.port),
        ForwardsAction::OpenForward { .. } => return,
        // Nothing starts, so only the parse error shows.
        ForwardsAction::StartCustom { raw_spec } if parse_custom_spec(raw_spec).is_err() => return,
        ForwardsAction::StartCustom { .. } => "Starting forward…".to_owned(),
        ForwardsAction::ToggleSshAgent if view.local_agent_block().is_some() => {
            "Stopping ssh-agent forward…".to_owned()
        }
        ForwardsAction::ToggleSshAgent => "Starting ssh-agent forward…".to_owned(),
        ForwardsAction::CloseForward { .. } => "Closing forward…".to_owned(),
        ForwardsAction::Refresh => "Refreshing forwards…".to_owned(),
    };
    app.set_busy(&busy);
}

pub(super) fn apply_forward_outcome(app: &mut App, outcome: ForwardOutcome) {
    let ForwardOutcome {
        feedback,
        loaded,
        closed,
        active,
    } = outcome;
    app.clear_busy();
    app.set_active_forwards_count(active);
    for block_id in &closed {
        app.forget_forward(block_id);
    }
    if let Mode::Forwards(view) = &mut app.mode {
        // The load can fail and leave this list in place.
        view.remove_closed(&closed);
        if let Some(ForwardsList {
            mut entries,
            ports,
            error,
        }) = loaded
        {
            // A forward can end while the list loads, and no later tick
            // reports it.
            entries.retain(|entry| !closed.contains(&entry.block_id));
            view.apply_loaded(entries, ports, error);
        }
    }
    if let Some(feedback) = feedback {
        app.set_feedback(feedback);
    }
}

pub(super) fn apply_forwards_msg(app: &mut App, msg: ForwardsMsg) {
    match msg {
        ForwardsMsg::Pruned { active, closed } => {
            app.set_active_forwards_count(active);
            for block_id in &closed {
                app.forget_forward(block_id);
            }
            if let Mode::Forwards(view) = &mut app.mode {
                view.remove_closed(&closed);
            }
        }
        ForwardsMsg::Restored { feedback } => app.set_feedback(feedback),
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};

    use super::super::{
        App, Effect, Feedback, ForwardOutcome, ForwardsList, ForwardsMsg, Mode, Msg,
    };
    use super::super::{sample_fixture, send_key, type_text};
    use crate::forward::tunnel::{ForwardEntry, ForwardState};
    use crate::picker::forwards::ForwardsView;
    use crate::session::{ListeningPort, TunnelFlavor};

    fn forward(block_id: &str) -> ForwardEntry {
        ForwardEntry {
            server: Some("local".to_owned()),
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
            owned_locally: true,
        }
    }

    fn listening(port: u16) -> ListeningPort {
        ListeningPort {
            port,
            address: "127.0.0.1".to_owned(),
            protocol: "tcp".to_owned(),
            pid: None,
            process_label: None,
        }
    }

    /// One forward, listed under its host and in the open forwards dialog.
    fn app_fixture_with_forwards() -> App {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = App::new(targets, sessions, servers);
        app.set_forwards(vec![(0, forward("block:1"))]);
        app.set_active_forwards_count(1);
        let mut view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            None,
        );
        view.apply_loaded(vec![forward("block:1")], Vec::new(), None);
        app.mode = Mode::Forwards(Box::new(view));
        app
    }

    fn view(app: &App) -> &ForwardsView {
        let Mode::Forwards(view) = &app.mode else {
            panic!("the forwards modal is open");
        };
        view
    }

    fn listed(app: &App) -> Vec<&str> {
        view(app)
            .forwards
            .iter()
            .map(|entry| entry.block_id.as_str())
            .collect()
    }

    fn feedback(text: &str, is_error: bool) -> Option<Feedback> {
        Some(Feedback {
            text: text.to_owned(),
            is_error,
        })
    }

    #[test]
    fn a_closed_forward_leaves_the_list_from_the_message() {
        let mut app = app_fixture_with_forwards();
        app.update(
            Msg::ForwardDone(ForwardOutcome {
                feedback: feedback("Closed", false),
                loaded: None,
                closed: vec!["block:1".into()],
                active: 0,
            }),
            &mut Vec::new(),
        );
        assert!(app.forwards.is_empty());
        assert!(listed(&app).is_empty());
        assert_eq!(app.active_forwards_count, 0);
        assert_eq!(app.feedback.expect("feedback").text, "Closed");
    }

    #[test]
    fn timed_out_forward_action_clears_busy_and_shows_error() {
        let mut app = app_fixture_with_forwards();
        app.set_busy("Starting forward…");
        app.update(
            Msg::ForwardDone(ForwardOutcome {
                feedback: feedback("Forward timed out", true),
                loaded: None,
                closed: Vec::new(),
                active: 1,
            }),
            &mut Vec::new(),
        );
        assert!(app.busy.is_none());
        assert!(app.feedback.as_ref().expect("feedback").is_error);
        assert_eq!(app.forwards.len(), 1);
        assert_eq!(listed(&app), ["block:1"]);
    }

    #[test]
    fn a_reloaded_list_replaces_the_one_in_the_dialog() {
        let mut app = app_fixture_with_forwards();
        app.update(
            Msg::ForwardDone(ForwardOutcome {
                feedback: None,
                loaded: Some(ForwardsList {
                    entries: vec![forward("block:1"), forward("block:2")],
                    ports: Vec::new(),
                    error: None,
                }),
                closed: Vec::new(),
                active: 2,
            }),
            &mut Vec::new(),
        );
        assert_eq!(listed(&app), ["block:1", "block:2"]);
        assert_eq!(app.active_forwards_count, 2);
    }

    /// The executor prunes after it fetches, so the list can still name it.
    #[test]
    fn a_forward_that_ended_during_the_fetch_stays_out_of_the_dialog() {
        let mut app = app_fixture_with_forwards();
        app.update(
            Msg::ForwardDone(ForwardOutcome {
                feedback: None,
                loaded: Some(ForwardsList {
                    entries: vec![forward("block:1"), forward("block:2")],
                    ports: Vec::new(),
                    error: None,
                }),
                closed: vec!["block:1".into()],
                active: 1,
            }),
            &mut Vec::new(),
        );
        assert_eq!(listed(&app), ["block:2"]);
    }

    /// A reload after an action, as it came back from the executor.
    fn reloaded(entries: &[&str], ports: &[u16], error: Option<&str>, closed: &[&str]) -> Msg {
        Msg::ForwardDone(ForwardOutcome {
            feedback: None,
            loaded: Some(ForwardsList {
                entries: entries.iter().map(|id| forward(id)).collect(),
                ports: ports.iter().map(|port| listening(*port)).collect(),
                error: error.map(str::to_owned),
            }),
            closed: closed.iter().map(|id| (*id).to_owned()).collect(),
            active: 1,
        })
    }

    fn listed_ports(app: &App) -> Vec<u16> {
        view(app).ports.iter().map(|port| port.port).collect()
    }

    #[test]
    fn a_failed_load_keeps_the_previous_list_and_shows_the_error() {
        let mut app = app_fixture_with_forwards();
        app.update(reloaded(&["block:1"], &[5173], None, &[]), &mut Vec::new());
        app.set_busy("Refreshing forwards…");
        app.update(
            reloaded(&[], &[], Some("timed out loading forwards"), &[]),
            &mut Vec::new(),
        );
        assert_eq!(listed(&app), ["block:1"]);
        assert_eq!(listed_ports(&app), [5173]);
        assert_eq!(
            view(&app).error.as_deref(),
            Some("timed out loading forwards")
        );
        assert!(!view(&app).loading);
        assert!(app.busy.is_none());
    }

    #[test]
    fn a_partly_failed_load_takes_the_list_that_arrived() {
        let mut app = app_fixture_with_forwards();
        app.update(reloaded(&["block:1"], &[5173], None, &[]), &mut Vec::new());
        app.update(
            reloaded(&["block:2"], &[], Some("could not read ports"), &[]),
            &mut Vec::new(),
        );
        assert_eq!(listed(&app), ["block:2"]);
        assert_eq!(listed_ports(&app), [5173]);
        app.update(
            reloaded(&[], &[3000], Some("could not list forwards"), &[]),
            &mut Vec::new(),
        );
        assert_eq!(listed(&app), ["block:2"]);
        assert_eq!(listed_ports(&app), [3000]);
    }

    #[test]
    fn a_closed_forward_leaves_a_list_the_reload_could_not_replace() {
        let mut app = app_fixture_with_forwards();
        app.update(
            reloaded(&["block:1", "block:2"], &[], None, &[]),
            &mut Vec::new(),
        );
        app.update(
            reloaded(&[], &[], Some("timed out loading forwards"), &["block:1"]),
            &mut Vec::new(),
        );
        assert_eq!(listed(&app), ["block:2"]);
    }

    #[test]
    fn tick_prunes_a_finished_forward_without_a_keypress() {
        let mut app = app_fixture_with_forwards();
        let changed = app.update(
            Msg::Forwards(ForwardsMsg::Pruned {
                active: 0,
                closed: vec!["block:1".into()],
            }),
            &mut Vec::new(),
        );
        assert!(changed);
        assert!(app.forwards.is_empty());
        assert!(listed(&app).is_empty());
        assert_eq!(app.active_forwards_count, 0);
    }

    #[test]
    fn a_pruned_row_above_the_cursor_leaves_the_cursor_on_its_row() {
        let mut app = app_fixture_with_forwards();
        let Mode::Forwards(tab) = &mut app.mode else {
            panic!("the forwards modal is open");
        };
        let entries = ["block:1", "block:2", "block:3"].map(forward).to_vec();
        tab.apply_loaded(entries, Vec::new(), None);
        tab.selected = 1;
        app.update(
            Msg::Forwards(ForwardsMsg::Pruned {
                active: 2,
                closed: vec!["block:1".into()],
            }),
            &mut Vec::new(),
        );
        let tab = view(&app);
        assert_eq!(tab.selected_forward().unwrap().block_id, "block:2");
    }

    #[test]
    fn opening_the_dialog_shows_it_before_anything_loads() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = App::new(targets, sessions, servers);
        let effects = send_key(&mut app, KeyCode::Char('f'), KeyModifiers::CONTROL);
        assert!(matches!(effects[..], [Effect::OpenForwards(_)]));
        assert!(view(&app).loading);
        assert_eq!(app.busy.as_deref(), Some("Loading forwards…"));
    }

    #[test]
    fn an_action_says_what_it_is_doing() {
        // The fixture already forwards port 3000, and lists 5173 below it.
        for (row, agent, key, busy) in [
            (0, false, KeyCode::Char('r'), Some("Refreshing forwards…")),
            (0, false, KeyCode::Char('d'), Some("Closing forward…")),
            (
                0,
                false,
                KeyCode::Char('a'),
                Some("Starting ssh-agent forward…"),
            ),
            (
                0,
                true,
                KeyCode::Char('a'),
                Some("Stopping ssh-agent forward…"),
            ),
            (2, false, KeyCode::Enter, Some("Forwarding port 5173…")),
            // Opening a browser is instant.
            (1, false, KeyCode::Char('o'), None),
        ] {
            let mut app = app_fixture_with_forwards();
            let Mode::Forwards(tab) = &mut app.mode else {
                panic!("the forwards modal is open");
            };
            tab.forwards[0].ssh_agent = agent;
            tab.ports = [3000, 5173].map(listening).to_vec();
            tab.selected = row;
            let effects = send_key(&mut app, key, KeyModifiers::NONE);
            assert!(matches!(effects[..], [Effect::Forward(_)]), "{key:?}");
            assert_eq!(app.busy.as_deref(), busy, "{key:?}");
        }
    }

    #[test]
    fn a_spec_that_does_not_parse_never_looks_started() {
        for (spec, busy) in [
            ("nonsense", None),
            ("8080:localhost:3000", Some("Starting forward…")),
        ] {
            let mut app = app_fixture_with_forwards();
            send_key(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
            type_text(&mut app, spec);
            let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(matches!(effects[..], [Effect::Forward(_)]), "{spec}");
            assert_eq!(app.busy.as_deref(), busy, "{spec}");
        }
    }
}
