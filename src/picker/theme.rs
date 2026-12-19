use std::env;

use ratatui::style::{Color, Modifier, Style};

use super::model::ProgramState;
use super::style::StyleRole;

/// Semantic styles for the picker. Colors are the eight ANSI palette entries so
/// contrast follows the user's own terminal theme, and `NO_COLOR` leaves only
/// the modifiers in place.
#[derive(Debug, Clone, Copy)]
pub(super) struct Theme {
    color: bool,
}

impl Theme {
    pub(super) fn detect() -> Self {
        Self {
            color: env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
        }
    }

    pub(super) fn role(&self, role: StyleRole, matched: bool, active: bool) -> Style {
        // Matched characters are underlined rather than reversed so the
        // selection background of a whole row stays visible behind them.
        let mut style = if matched {
            self.foreground(Color::Yellow)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            match role {
                StyleRole::Server => self.foreground(Color::Cyan),
                StyleRole::Label => Style::default(),
                StyleRole::Forward => Style::default().add_modifier(Modifier::DIM),
                StyleRole::Separator | StyleRole::Title => {
                    Style::default().add_modifier(Modifier::DIM)
                }
                StyleRole::Status(ProgramState::Idle) => {
                    Style::default().add_modifier(Modifier::DIM)
                }
                StyleRole::Status(ProgramState::Blocked) => self.foreground(Color::Yellow),
                StyleRole::Status(ProgramState::Error) => self.foreground(Color::Red),
                StyleRole::Status(ProgramState::Working) => self.foreground(Color::Cyan),
                StyleRole::Status(ProgramState::Done) => self.foreground(Color::Green),
            }
        };
        if active {
            style = style.add_modifier(Modifier::BOLD);
        }
        style
    }

    pub(super) fn heading(&self) -> Style {
        self.foreground(Color::Cyan).add_modifier(Modifier::BOLD)
    }

    pub(super) fn accent(&self) -> Style {
        self.foreground(Color::Cyan)
    }

    /// Primary fill for the selected tab: black on the accent color.
    pub(super) fn tab_active(&self) -> Style {
        if self.color {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        }
    }

    /// Grey chip with dark text for a tab that is not selected. The light grey
    /// rather than a dark one keeps the chip distinct from the row selection.
    pub(super) fn tab_inactive(&self) -> Style {
        if self.color {
            Style::default().fg(Color::Black).bg(Color::Gray)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        }
    }

    /// Selected row: a grey strip behind the row instead of a `>` marker.
    pub(super) fn selected_row(&self) -> Style {
        if self.color {
            Style::default().bg(Color::DarkGray)
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        }
    }

    pub(super) fn warning(&self) -> Style {
        self.foreground(Color::Yellow)
    }

    pub(super) fn muted(&self) -> Style {
        Style::default().add_modifier(Modifier::DIM)
    }

    pub(super) fn key(&self) -> Style {
        self.foreground(Color::Cyan).add_modifier(Modifier::BOLD)
    }

    pub(super) fn error(&self) -> Style {
        self.foreground(Color::Red).add_modifier(Modifier::BOLD)
    }

    pub(super) fn border(&self, focused: bool) -> Style {
        if focused {
            self.foreground(Color::Cyan).add_modifier(Modifier::DIM)
        } else {
            self.muted()
        }
    }

    /// Tests read colors and the selection background from the buffer, so they
    /// need the palette that a real terminal would get.
    #[cfg(test)]
    pub(super) fn colored() -> Self {
        Self { color: true }
    }

    fn foreground(&self, color: Color) -> Style {
        if self.color {
            Style::default().fg(color)
        } else {
            Style::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_theme_uses_modifiers_without_ansi_colors() {
        let theme = Theme { color: false };
        let styles = [
            theme.heading(),
            theme.accent(),
            theme.tab_active(),
            theme.tab_inactive(),
            theme.selected_row(),
            theme.warning(),
            theme.muted(),
            theme.key(),
            theme.error(),
            theme.border(true),
            theme.border(false),
        ];
        for style in styles {
            assert_eq!(style.fg, None);
            assert_eq!(style.bg, None);
        }
        assert!(theme.tab_active().add_modifier.contains(Modifier::REVERSED));
        assert!(
            theme
                .selected_row()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
    }
}
