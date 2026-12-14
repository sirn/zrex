use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};

use super::runtime::Tty;
use crate::config::DetachKey;

pub(super) fn is_ctrl_c(code: KeyCode, modifiers: KeyModifiers) -> bool {
    modifiers.contains(KeyModifiers::CONTROL)
        && !modifiers.contains(KeyModifiers::ALT)
        && !modifiers.contains(KeyModifiers::SUPER)
        && !modifiers.contains(KeyModifiers::SHIFT)
        && matches!(code, KeyCode::Char('c' | 'C'))
}

pub(super) fn is_detach_key(code: KeyCode, modifiers: KeyModifiers, detach_key: DetachKey) -> bool {
    if !modifiers.contains(KeyModifiers::CONTROL)
        || modifiers.contains(KeyModifiers::ALT)
        || modifiers.contains(KeyModifiers::SUPER)
    {
        return false;
    }
    let Some(ctrl_byte) = detach_key.ctrl_byte() else {
        return false;
    };
    let shift = modifiers.contains(KeyModifiers::SHIFT);
    // In raw Unix mode crossterm decodes ASCII 0x1c..=0x1f as Ctrl-4..Ctrl-7,
    // while Kitty / modifyOtherKeys sends the punctuation key directly.
    match ctrl_byte {
        0x00 => matches!(code, KeyCode::Char('@' | ' ' | '2')),
        0x01..=0x1a => {
            !shift
                && matches!(
                    code,
                    KeyCode::Char(ch) if ch.to_ascii_lowercase() as u8 == b'a' + ctrl_byte - 1
                )
        }
        0x1c => !shift && matches!(code, KeyCode::Char('\\' | '4')),
        0x1d => !shift && matches!(code, KeyCode::Char(']' | '5')),
        0x1e => matches!(code, KeyCode::Char('^' | '6')),
        0x1f => matches!(code, KeyCode::Char('_' | '7' | '/' | '-')),
        _ => false,
    }
}

pub(super) fn is_quit_key(code: KeyCode, modifiers: KeyModifiers, detach_key: DetachKey) -> bool {
    is_ctrl_c(code, modifiers) || is_detach_key(code, modifiers, detach_key)
}

/// Drains any input already queued in the terminal buffer (while raw mode is
/// active) and returns true if a quit key (`Ctrl-C` or the configured detach
/// key) was queued, enabling instant double-detach without re-entering the
/// alternate screen.
pub(super) fn take_queued_quit_key(
    tty: &mut impl Tty,
    detach_key: DetachKey,
) -> std::io::Result<bool> {
    while let Some(event) = tty.read_event()? {
        if let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
            && is_quit_key(key.code, key.modifiers, detach_key)
        {
            return Ok(true);
        }
    }
    Ok(false)
}
