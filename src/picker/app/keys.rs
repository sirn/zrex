//! Key messages: what each key does to the model in each mode, and which
//! effect it asks for.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, AttachSelection, AttachView, EditOutcome, Effect, Mode, TextInput};
use crate::picker::forwards::ForwardsKeyResult;
use crate::picker::keys::{is_ctrl_c, is_detach_key, is_quit_key};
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
                    server_index,
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Char('t'), KeyModifiers::CONTROL) if !app.sessions.is_empty() => {
                let session_index = app.default_session_index();
                app.mode = Mode::NewWindow {
                    session_index,
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                let Some((choices, selected)) = app.build_manage_choices(false) else {
                    return dismissed;
                };
                app.mode = Mode::Rename {
                    choices,
                    selected,
                    first: 0,
                    input: None,
                };
                true
            }
            (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                let Some((choices, selected)) = app.build_manage_choices(true) else {
                    return dismissed;
                };
                app.mode = Mode::Kill {
                    choices,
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
        Mode::NewSession {
            server_index,
            input,
            ..
        } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Enter, _) => {
                effects.push(Effect::Attach(AttachSelection::NewSession {
                    server_index: *server_index,
                    label: input.trimmed_non_empty(),
                }));
                true
            }
            (KeyCode::Char('t'), KeyModifiers::CONTROL) if !app.sessions.is_empty() => {
                let chosen_server = *server_index;
                let session_index = app
                    .sessions
                    .iter()
                    .position(|session| session.server_index == chosen_server)
                    .unwrap_or_else(|| app.default_session_index());
                app.mode = Mode::NewWindow {
                    session_index,
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if app.servers.len() > 1 => {
                step_selection(server_index, app.servers.len(), false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if app.servers.len() > 1 => {
                step_selection(server_index, app.servers.len(), true);
                true
            }
            _ => input.handle_key(code, modifiers) != EditOutcome::Unhandled || dismissed,
        },
        Mode::NewWindow {
            session_index,
            first,
            input,
        } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                app.layout = app.layout.toggle();
                *first = 0;
                true
            }
            (KeyCode::Enter, _) => {
                effects.push(Effect::Attach(AttachSelection::NewWindow {
                    session_index: *session_index,
                    label: input.trimmed_non_empty(),
                }));
                true
            }
            (KeyCode::Char('n'), KeyModifiers::CONTROL) if !app.servers.is_empty() => {
                let server_index = app.sessions[*session_index].server_index;
                app.mode = Mode::NewSession {
                    server_index,
                    first: 0,
                    input: TextInput::default(),
                };
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if app.sessions.len() > 1 => {
                step_selection(session_index, app.sessions.len(), false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if app.sessions.len() > 1 => {
                step_selection(session_index, app.sessions.len(), true);
                true
            }
            _ => input.handle_key(code, modifiers) != EditOutcome::Unhandled || dismissed,
        },
        Mode::Rename {
            choices,
            selected,
            input,
            ..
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
                match input {
                    Some(input) => effects.push(Effect::Manage(ManageOp::Rename {
                        target: choices[*selected].target.clone(),
                        label: input.text().trim().to_owned(),
                    })),
                    None => {
                        *input = Some(TextInput::from_text(&choices[*selected].initial_label));
                    }
                }
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if input.is_none() && choices.len() > 1 => {
                step_selection(selected, choices.len(), false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if input.is_none() && choices.len() > 1 => {
                step_selection(selected, choices.len(), true);
                true
            }
            _ => {
                let edited = input.as_mut().is_some_and(|input| {
                    input.handle_key(code, modifiers) != EditOutcome::Unhandled
                });
                edited || dismissed
            }
        },
        Mode::Kill {
            choices, selected, ..
        } => match (code, modifiers) {
            (KeyCode::Esc, _) => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Char('n' | 'N'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                app.mode = Mode::Attach;
                true
            }
            (KeyCode::Enter, _) => {
                effects.push(Effect::Manage(ManageOp::Kill {
                    target: choices[*selected].target.clone(),
                }));
                true
            }
            (KeyCode::Char('y' | 'Y'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                effects.push(Effect::Manage(ManageOp::Kill {
                    target: choices[*selected].target.clone(),
                }));
                true
            }
            (KeyCode::Char('s' | 'S'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                let next = if matches!(choices[*selected].target.scope, ManageScope::Session) {
                    choices[*selected + 1..]
                        .iter()
                        .position(|c| matches!(c.target.scope, ManageScope::Session))
                        .map(|offset| *selected + 1 + offset)
                        .or_else(|| {
                            choices
                                .iter()
                                .position(|c| matches!(c.target.scope, ManageScope::Session))
                        })
                } else {
                    choices
                        .iter()
                        .position(|c| matches!(c.target.scope, ManageScope::Session))
                };
                if let Some(pos) = next {
                    *selected = pos;
                }
                true
            }
            (KeyCode::Char('w' | 'W'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                if let Some(pos) = choices
                    .iter()
                    .position(|c| matches!(c.target.scope, ManageScope::Window(_)))
                {
                    *selected = pos;
                }
                true
            }
            (KeyCode::Char('b' | 'B'), mods) if mods.difference(KeyModifiers::SHIFT).is_empty() => {
                if let Some(pos) = choices
                    .iter()
                    .position(|c| matches!(c.target.scope, ManageScope::Block(_)))
                {
                    *selected = pos;
                }
                true
            }
            (KeyCode::Up | KeyCode::BackTab, _) if choices.len() > 1 => {
                step_selection(selected, choices.len(), false);
                true
            }
            (KeyCode::Down | KeyCode::Tab, _) if choices.len() > 1 => {
                step_selection(selected, choices.len(), true);
                true
            }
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

fn step_selection(selected: &mut usize, len: usize, forward: bool) {
    if forward {
        *selected = (*selected + 1) % len;
    } else {
        *selected = (*selected + len - 1) % len;
    }
}
