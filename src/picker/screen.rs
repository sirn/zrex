use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::style::{Attribute, ResetColor, SetAttribute};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Position, Rect};

use super::app::App;
use super::listing::Listing;
use super::runtime::{Painter, Tty};
use super::theme::Theme;
use super::view;

/// Keeps raw mode continuously enabled across picker <-> attach transitions so
/// pressing `Ctrl-\\` during detach never hits cooked-mode `SIGQUIT`.
pub(super) struct RawModeGuard;

impl RawModeGuard {
    pub(super) fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

impl Tty for RawModeGuard {
    type Painter = Screen;

    fn open_screen(&self) -> io::Result<Screen> {
        Screen::enter(self)
    }

    fn read_event(&mut self) -> io::Result<Option<Event>> {
        if event::poll(Duration::ZERO)? {
            event::read().map(Some)
        } else {
            Ok(None)
        }
    }
}

/// Owns the alternate screen and the ratatui terminal for one visit to the
/// picker. A new `Screen` is created after every attach, which discards the
/// previous cell buffer so the first frame after re-entry repaints everything.
pub(super) struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    theme: Theme,
}

impl Screen {
    fn enter(_raw: &RawModeGuard) -> io::Result<Self> {
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        execute!(io::stdout(), EnterAlternateScreen)?;
        if let Err(err) = terminal.hide_cursor() {
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            return Err(err);
        }
        Ok(Self {
            terminal,
            theme: Theme::detect(),
        })
    }
}

impl Painter for Screen {
    fn area(&self) -> Rect {
        // Without a size the frame is blank, and the next resize event brings one.
        self.terminal
            .size()
            .map_or(Rect::ZERO, |size| Rect::from((Position::ORIGIN, size)))
    }

    fn paint(&mut self, app: &App, listing: Option<&Listing>) -> io::Result<()> {
        let theme = self.theme;
        self.terminal.draw(|frame| {
            // A frame that renders nothing clears what the last one drew.
            if let Some(listing) = listing {
                view::render(frame, app, listing, &theme);
            }
        })?;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
        let mut out = io::stdout();
        let _ = execute!(
            out,
            SetAttribute(Attribute::Reset),
            ResetColor,
            LeaveAlternateScreen
        );
    }
}
