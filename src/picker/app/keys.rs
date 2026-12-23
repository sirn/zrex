//! Key messages: what each key does to the model in each mode, and which
//! effect it asks for.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{
    App, AttachSelection, AttachView, EditOutcome, Effect, ListCursor, ManageChoice, ManageCursor,
    Mode, TextInput,
};
use crate::picker::forwards::ForwardsKeyResult;
use crate::picker::keys::{is_ctrl_c, is_detach_key, is_quit_key};
use crate::picker::listing::manage_choices;
use crate::picker::manage::ManageOp;
use crate::picker::model::ManageScope;

/// The caller redraws the frame when this returns true.
pub(super) fn update_key(app: &mut App, key: KeyEvent, effects: &mut Vec<Effect>) -> bool {
    let KeyEvent {
        code, modifiers, ..
    } = key;
    // Every key dismisses the status messages, so a key that does nothing else
    // still changes the frame when there was one to dismiss.
    let dismissed = app.feedback.take().is_some() || !app.discovery_warnings.is_empty();
    app.discovery_warnings.clear();
    app.pending_focus = None;
    if matches!(app.mode, Mode::Forwards(_)) {
        if is_ctrl_c(code, modifiers) {
            effects.push(Effect::Quit);
            return true;
        }
        if is_detach_key(code, modifiers, app.detach_key) {
            if let Mode::Forwards(view) = &mut app.mode {
                if view.custom_input.is_some() {
                    view.custom_input = None;
                } else {
                    app.mode = Mode::Attach;
                }
            }
            return true;
        }
    } else if is_quit_key(code, modifiers, app.detach_key) {
        effects.push(Effect::Quit);
        return true;
    }
    // The user cannot see a dialog that the frame has no room for, so only Esc
    // acts on it.
    let is_dialog = matches!(
        app.mode,
        Mode::NewSession { .. }
            | Mode::NewWindow { .. }
            | Mode::Rename { .. }
            | Mode::Kill { .. }
            | Mode::Forwards(_)
    );
    if is_dialog && app.dialog_hidden && code != KeyCode::Esc {
        return dismissed;
    }
    // Empty unless a rename or kill dialog is open.
    let choices = manage_choices(app);
    match &mut app.mode {
        Mode::Attach => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                if app.view == AttachView::Agents {
                    app.set_view(AttachView::All);
                } else {
                    effects.push(Effect::Quit);
                }
                true
            }
            (KeyCode::Char('g'), KeyModifiers::CONTROL) => {
                let next = match app.view {
                    AttachView::All => AttachView::Agents,
                    AttachView::Agents => AttachView::All,
                };
                app.set_view(next);
                true
            }
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                app.set_layout(app.layout.toggle());
                true
            }
            (KeyCode::Left, _) => {
                app.set_view(app.view.step(false));
                true
            }
            (KeyCode::Right, _) => {
                app.set_view(app.view.step(true));
                true
            }
            (KeyCode::Enter, _) if app.match_count() > 0 => {
                effects.push(Effect::Attach(AttachSelection::Existing(
                    app.match_targets[app.attach_selected],
                )));
                true
            }
            (KeyCode::Char('n'), KeyModifiers::CONTROL) if !app.servers.is_empty() => {
                let server_index = app.default_server_index();
                app.mode = Mode::NewSession {
                    server: ListCursor::new(server_index),
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Char('t'), KeyModifiers::CONTROL) if !app.sessions.is_empty() => {
                let session_index = app.default_session_index();
                app.mode = Mode::NewWindow {
                    session: ListCursor::new(session_index),
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                let Some((anchor, selected)) = app.manage_anchor() else {
                    return dismissed;
                };
                app.mode = Mode::Rename {
                    anchor,
                    selected,
                    first: 0,
                    input: None,
                };
                true
            }
            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                let Some((anchor, selected)) = app.manage_anchor() else {
                    return dismissed;
                };
                app.mode = Mode::Kill {
                    anchor,
                    selected,
                    first: 0,
                };
                true
            }
            (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                let Some(target) = app.forwards_target() else {
                    return dismissed;
                };
                effects.push(Effect::OpenForwards(target));
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if app.match_count() > 0 => {
                let count = app.match_count();
                step_selection(&mut app.attach_selected, count, false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if app.match_count() > 0 => {
                let count = app.match_count();
                step_selection(&mut app.attach_selected, count, true);
                true
            }
            _ => match app.attach_input.handle_key(code, modifiers) {
                EditOutcome::Changed => {
                    app.rematch();
                    true
                }
                EditOutcome::Moved => true,
                EditOutcome::Unhandled => dismissed,
            },
        },
        Mode::NewSession { server, input, .. } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Enter, _) => {
                if server.confirm() {
                    effects.push(Effect::Attach(AttachSelection::NewSession {
                        server_index: server.index,
                        label: input.trimmed_non_empty(),
                    }));
                }
                true
            }
            (KeyCode::Char('t'), KeyModifiers::CONTROL) if !app.sessions.is_empty() => {
                let server = *server;
                let session_index = app
                    .sessions
                    .iter()
                    .position(|session| session.server_index == server.index)
                    .unwrap_or_else(|| app.default_session_index());
                app.mode = Mode::NewWindow {
                    session: server.carry_to(session_index),
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if app.servers.len() > 1 => {
                step_cursor(server, app.servers.len(), false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if app.servers.len() > 1 => {
                step_cursor(server, app.servers.len(), true);
                true
            }
            _ => input.handle_key(code, modifiers) != EditOutcome::Unhandled || dismissed,
        },
        Mode::NewWindow {
            session,
            first,
            input,
        } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                *first = 0;
                app.set_layout(app.layout.toggle());
                true
            }
            (KeyCode::Enter, _) => {
                if session.confirm() {
                    effects.push(Effect::Attach(AttachSelection::NewWindow {
                        session_index: session.index,
                        label: input.trimmed_non_empty(),
                    }));
                }
                true
            }
            (KeyCode::Char('n'), KeyModifiers::CONTROL) if !app.servers.is_empty() => {
                let server_index = app.sessions[session.index].server_index;
                app.mode = Mode::NewSession {
                    server: session.carry_to(server_index),
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if app.sessions.len() > 1 => {
                step_cursor(session, app.sessions.len(), false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if app.sessions.len() > 1 => {
                step_cursor(session, app.sessions.len(), true);
                true
            }
            _ => input.handle_key(code, modifiers) != EditOutcome::Unhandled || dismissed,
        },
        Mode::Rename {
            selected, input, ..
        } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                if input.is_some() {
                    *input = None;
                } else {
                    app.mode = Mode::Attach;
                }
                true
            }
            (KeyCode::Enter, _) => {
                if selected.row.confirm()
                    && let Some(index) = selected.position(&choices)
                {
                    let choice = &choices[index];
                    match input {
                        Some(input) => effects.push(Effect::Manage(ManageOp::Rename {
                            target: choice.target.clone(),
                            label: input.text().trim().to_owned(),
                        })),
                        None => *input = Some(TextInput::from_text(&choice.initial_label)),
                    }
                }
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if input.is_none() && choices.len() > 1 => {
                step_choice(selected, &choices, false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if input.is_none() && choices.len() > 1 => {
                step_choice(selected, &choices, true);
                true
            }
            _ if input.is_none() && handle_scope_shortcut(code, modifiers, selected, &choices) => {
                true
            }
            _ => {
                let edited = input.as_mut().is_some_and(|input| {
                    input.handle_key(code, modifiers) != EditOutcome::Unhandled
                });
                edited || dismissed
            }
        },
        Mode::Kill { selected, .. } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Char('n' | 'N'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Enter, _) => {
                push_kill(selected, &choices, effects);
                true
            }
            (KeyCode::Char('y' | 'Y'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                push_kill(selected, &choices, effects);
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if choices.len() > 1 => {
                step_choice(selected, &choices, false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if choices.len() > 1 => {
                step_choice(selected, &choices, true);
                true
            }
            _ if handle_scope_shortcut(code, modifiers, selected, &choices) => true,
            _ => dismissed,
        },
        Mode::Forwards(view) => {
            match view.handle_key(code, modifiers) {
                ForwardsKeyResult::Handled => {}
                ForwardsKeyResult::ExitToAttach => app.mode = Mode::Attach,
                ForwardsKeyResult::Action(action) => effects.push(Effect::Forward(action)),
            }
            true
        }
    }
}

/// Jumps the scope tree cursor to Session (`s`), Window (`w`), or Block (`b`).
fn handle_scope_shortcut(
    code: KeyCode,
    modifiers: KeyModifiers,
    selected: &mut ManageCursor,
    choices: &[ManageChoice],
) -> bool {
    if !modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return false;
    }
    match code {
        KeyCode::Char('s' | 'S') => {
            // From a session to the next one, and from inside one to the first.
            let start = match selected.target.scope {
                ManageScope::Session => selected.position(choices).map_or(0, |at| at + 1),
                _ => 0,
            };
            let is_session = |&at: &usize| choices[at].target.scope == ManageScope::Session;
            if let Some(index) = (start..choices.len()).chain(0..start).find(is_session) {
                selected.move_to(choices, index);
            }
            true
        }
        KeyCode::Char('w' | 'W') => {
            if let Some(index) = choices
                .iter()
                .position(|c| matches!(c.target.scope, ManageScope::Window(_)))
            {
                selected.move_to(choices, index);
            }
            true
        }
        KeyCode::Char('b' | 'B') => {
            if let Some(index) = choices
                .iter()
                .position(|c| matches!(c.target.scope, ManageScope::Block(_)))
            {
                selected.move_to(choices, index);
            }
            true
        }
        _ => false,
    }
}

/// Kills what the cursor names, and only while the dialog lists it.
fn push_kill(selected: &mut ManageCursor, choices: &[ManageChoice], effects: &mut Vec<Effect>) {
    if selected.row.confirm() && selected.position(choices).is_some() {
        effects.push(Effect::Manage(ManageOp::Kill {
            target: selected.target.clone(),
        }));
    }
}

fn step_choice(selected: &mut ManageCursor, choices: &[ManageChoice], forward: bool) {
    let mut index = selected.position(choices).unwrap_or(0);
    step_selection(&mut index, choices.len(), forward);
    selected.move_to(choices, index);
}

fn step_cursor(cursor: &mut ListCursor, len: usize, forward: bool) {
    let mut index = cursor.index;
    step_selection(&mut index, len, forward);
    cursor.select(index);
}

fn step_selection(selected: &mut usize, len: usize, forward: bool) {
    if forward {
        *selected = (*selected + 1) % len;
    } else {
        *selected = (*selected + len - 1) % len;
    }
}
