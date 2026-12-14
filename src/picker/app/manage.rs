//! Rename and kill as the model sees them.

use super::{App, ManageResult};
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

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyModifiers};

    use super::super::{App, Effect, Feedback, ManageResult, Mode, Msg, sample_fixture, send_key};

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
