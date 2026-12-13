use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::style::{Attribute, ResetColor, SetAttribute};
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use super::PickerDiscoveryStream;
use super::state::{Feedback, PickerState, StepEvent};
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

/// Owns the alternate screen and the ratatui terminal for one visit to the
/// picker. A new `Screen` is created after every attach, which discards the
/// previous cell buffer so the first frame after re-entry repaints everything.
pub(super) struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    theme: Theme,
}

impl Screen {
    pub(super) fn enter(_raw: &RawModeGuard) -> io::Result<Self> {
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

    fn draw(&mut self, state: &mut PickerState) -> io::Result<()> {
        let theme = self.theme;
        self.terminal
            .draw(|frame| view::render(frame, state, &theme, None))?;
        Ok(())
    }

    pub(super) async fn step(
        &mut self,
        state: &mut PickerState,
        has_pending_updates: bool,
        refresh_at: Option<std::time::Instant>,
    ) -> io::Result<StepEvent> {
        self.draw(state)?;

        let mut tick = tokio::time::interval(Duration::from_millis(16));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let refresh_sleep = refresh_at.map(|deadline| {
            Box::pin(tokio::time::sleep_until(tokio::time::Instant::from_std(
                deadline,
            )))
        });
        tokio::pin!(refresh_sleep);

        loop {
            if let Some(deadline) = refresh_at
                && std::time::Instant::now() >= deadline
            {
                return Ok(StepEvent::AutoRefresh);
            }
            tokio::select! {
                biased;
                _ = async {
                    if let Some(sleep) = refresh_sleep.as_mut().as_pin_mut() {
                        sleep.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    return Ok(StepEvent::AutoRefresh);
                }
                _ = tick.tick() => {
                    let mut dirty = false;
                    while event::poll(Duration::ZERO)? {
                        let (event_dirty, step) = handle_event(state, event::read()?);
                        if let Some(step) = step {
                            return Ok(step);
                        }
                        if has_pending_updates && state.is_attach_mode() {
                            return Ok(StepEvent::FlushPending);
                        }
                        dirty |= event_dirty;
                    }
                    if dirty {
                        self.draw(state)?;
                    }
                }
            }
        }
    }

    pub(super) async fn step_until(
        &mut self,
        state: &mut PickerState,
        stream: &mut PickerDiscoveryStream<'_>,
        has_pending_updates: bool,
    ) -> io::Result<StepEvent> {
        self.draw(state)?;

        let mut tick = tokio::time::interval(Duration::from_millis(16));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                event = stream.next() => {
                    return Ok(match event {
                        Some(update) => StepEvent::Discovery(update),
                        None => StepEvent::DiscoveryFinished,
                    });
                }
                _ = tick.tick() => {
                    let mut dirty = false;
                    while event::poll(Duration::ZERO)? {
                        let (event_dirty, step) = handle_event(state, event::read()?);
                        if let Some(step) = step {
                            return Ok(step);
                        }
                        if has_pending_updates && state.is_attach_mode() {
                            return Ok(StepEvent::FlushPending);
                        }
                        dirty |= event_dirty;
                    }
                    if dirty {
                        self.draw(state)?;
                    }
                }
            }
        }
    }

    pub(super) fn render_busy(&mut self, state: &mut PickerState, message: &str) -> io::Result<()> {
        let feedback = Feedback {
            text: message.to_owned(),
            is_error: false,
        };
        let theme = self.theme;
        self.terminal
            .draw(|frame| view::render(frame, state, &theme, Some(&feedback)))?;
        Ok(())
    }

    pub(super) fn drain_input(&mut self) -> io::Result<()> {
        while event::poll(Duration::ZERO)? {
            let _ = event::read()?;
        }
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

fn handle_event(state: &mut PickerState, ev: Event) -> (bool, Option<StepEvent>) {
    match ev {
        Event::Resize(_, _) => (true, None),
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let step = state
                .handle_key(key.code, key.modifiers)
                .map(StepEvent::from);
            (true, step)
        }
        _ => (false, None),
    }
}
