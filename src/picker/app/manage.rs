//! Rename and kill as the model sees them.

use super::{App, ManageChoice, ManageResult, Mode};
use crate::picker::manage::ManageOp;

pub(super) fn begin_manage(app: &mut App, op: &ManageOp) {
    app.set_busy(&op.busy_message());
}

pub(super) fn apply_manage_result(app: &mut App, result: ManageResult) {
    let ManageResult {
        feedback,
        refreshed,
    } = result;
    app.clear_busy();
    app.refresh(feedback, |app| {
        if let Some((server_index, discovery)) = refreshed {
            app.relist_server(server_index, discovery);
        }
    });
}

/// Finds the choice an open rename or kill dialog is on again after the listed
/// servers changed, or moves to the nearest one left. It takes the choices, not
/// the frame's listing, because a terminal too small to draw has none.
pub(super) fn reconcile_dialog_selection(app: &mut App, choices: &[ManageChoice]) {
    let (selected, input) = match &mut app.mode {
        Mode::Rename {
            selected, input, ..
        } => (selected, Some(input)),
        Mode::Kill { selected, .. } => (selected, None),
        _ => return,
    };
    if choices.is_empty() {
        app.mode = Mode::Attach;
        return;
    }
    let found = selected.position(choices);
    selected.row.follow(found, choices.len(), "Row");
    if found.is_some() {
        return;
    }
    selected.target = choices[selected.row.index].target.clone();
    // The typed name was for the scope that is gone, so the dialog steps back
    // to the list instead of giving it to another one.
    if let Some(input) = input {
        *input = None;
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};

    use super::super::{
        App, Effect, Feedback, ManageResult, Mode, Msg, remove_block, sample_fixture, send_key,
        split_fixture,
    };
    use crate::picker::manage::ManageOp;
    use crate::picker::model::{ManageScope, ManageTarget, test_target};
    use ratatui::layout::Rect;

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        assert_eq!(send_key(app, code, modifiers), vec![]);
    }

    fn scope(session_id: &str, scope: ManageScope) -> ManageTarget {
        ManageTarget {
            server_index: 0,
            session_id: session_id.to_owned(),
            scope,
        }
    }

    fn kill(target: ManageTarget) -> Vec<Effect> {
        vec![Effect::Manage(ManageOp::Kill { target })]
    }

    /// The dialog that `key` opens on block 2.1 of a split window, after
    /// another client closed that block.
    fn fallen_back(key: char) -> App {
        let (targets, sessions, servers) = split_fixture();
        let mut app = App::new(targets, sessions, servers);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char(key), KeyModifiers::CONTROL);
        remove_block(&mut app, "block:2");
        app
    }

    #[test]
    fn kill_dialog_falls_back_to_a_surviving_row() {
        let mut app = fallen_back('k');
        let listing = app.prepare(Rect::new(0, 0, 100, 30)).expect("listing");
        let dialog = listing.dialog.expect("dialog");
        assert!(
            !dialog.choices.is_empty(),
            "the dialog keeps its other rows"
        );
        // The row above the closed block.
        let window = scope("session:1", ManageScope::Window("window:2".to_owned()));
        let selected = dialog.selected.expect("a selected row");
        assert_eq!(dialog.choices[selected].target, window);

        // The user aimed at the block, so one press must not kill its window.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE),
            kill(window)
        );
    }

    #[test]
    fn y_waits_for_a_second_press_after_a_fallback_too() {
        let mut app = fallen_back('k');
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert_eq!(
            send_key(&mut app, KeyCode::Char('y'), KeyModifiers::NONE),
            kill(scope(
                "session:1",
                ManageScope::Window("window:2".to_owned())
            ))
        );
    }

    #[test]
    fn a_move_after_a_fallback_lets_enter_kill_in_one_press() {
        let mut app = fallen_back('k');
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(
            send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE),
            kill(scope("session:1", ManageScope::Session))
        );
    }

    /// The servers are listed again every few seconds, which must not count as
    /// the press that the dialog waits for.
    #[test]
    fn a_refresh_after_a_fallback_does_not_confirm_for_the_user() {
        let mut app = fallen_back('k');
        remove_block(&mut app, "block:1");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE),
            kill(scope(
                "session:1",
                ManageScope::Window("window:2".to_owned())
            ))
        );
    }

    #[test]
    fn rename_dialog_asks_for_a_second_enter_after_a_fallback() {
        let mut app = fallen_back('r');
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(app.mode, Mode::Rename { input: None, .. }));
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Mode::Rename {
            input: Some(input), ..
        } = &app.mode
        else {
            panic!("the second Enter opens the name box");
        };
        assert_eq!(input.text(), "dev");
    }

    #[test]
    fn the_cursor_stays_on_its_choice_when_the_rows_above_it_go() {
        let (targets, sessions, servers) = split_fixture();
        let mut app = App::new(targets, sessions, servers);
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        // Window, then block, then the empty session.
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);

        remove_block(&mut app, "block:1");
        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            effects,
            [Effect::Manage(ManageOp::Kill {
                target: scope("session:empty", ManageScope::Session),
            })]
        );
    }

    #[test]
    fn a_name_typed_for_a_closed_block_is_not_given_to_another_scope() {
        let (targets, sessions, servers) = split_fixture();
        let mut app = App::new(targets, sessions, servers);
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);

        // Another block closes first, which leaves the name box alone.
        remove_block(&mut app, "block:1");
        let Mode::Rename {
            input: Some(input), ..
        } = &app.mode
        else {
            panic!("the name box stays open");
        };
        assert_eq!(input.text(), "editorx");

        remove_block(&mut app, "block:2");
        assert!(matches!(app.mode, Mode::Rename { input: None, .. }));
        // The first Enter only acknowledges that the block closed.
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let Mode::Rename {
            input: Some(input), ..
        } = &app.mode
        else {
            panic!("Enter opens the name box for the window");
        };
        assert_eq!(input.text(), "dev");
    }

    #[test]
    fn a_session_under_the_cursor_stays_when_it_gets_a_window() {
        let (mut targets, sessions, servers) = split_fixture();
        let mut app = App::new(targets.clone(), sessions.clone(), servers.clone());
        press(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('s'), KeyModifiers::NONE);

        targets.push(test_target(
            0,
            1,
            "[local] idle / 1 zsh",
            "session:empty",
            "block:9",
        ));
        app.apply_server_update(targets, sessions, servers, None, false);
        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            effects,
            [Effect::Manage(ManageOp::Kill {
                target: scope("session:empty", ManageScope::Session),
            })]
        );
    }

    #[test]
    fn a_manage_says_what_it_is_doing_until_its_result_lands() {
        let (targets, sessions, servers) = sample_fixture();
        let mut app = App::new(targets, sessions, servers);
        send_key(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let effects = send_key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let [Effect::Manage(op)] = &effects[..] else {
            panic!("Enter kills: {effects:?}");
        };
        assert_eq!(app.busy, Some(op.busy_message()));

        let done = ManageResult {
            feedback: Feedback {
                text: "Closed window".to_owned(),
                is_error: false,
            },
            refreshed: None,
        };
        app.update(Msg::ManageDone(done), &mut Vec::new());
        assert_eq!(app.busy, None);
        assert!(matches!(app.mode, Mode::Attach));
        assert_eq!(app.feedback.expect("feedback").text, "Closed window");
    }
}
