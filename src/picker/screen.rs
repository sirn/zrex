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

/// Waits for stdin readability with an infinite `poll(2)` timeout without ever
/// consuming bytes, and joins its thread synchronously on `Drop` so no waiter
/// thread outlives `Screen` into attach handoff.
#[cfg(unix)]
struct StdinWaiter {
    arm_tx: Option<std::sync::mpsc::SyncSender<()>>,
    wake_wr: Option<std::io::PipeWriter>,
    ready_rx: tokio::sync::mpsc::Receiver<bool>,
    armed: bool,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl StdinWaiter {
    fn new(fd: std::os::fd::RawFd) -> io::Result<Self> {
        use std::os::fd::AsRawFd;

        let (wake_rd, wake_wr) = std::io::pipe()?;
        let (arm_tx, arm_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (ready_tx, ready_rx) = tokio::sync::mpsc::channel::<bool>(1);
        let thread = std::thread::Builder::new()
            .name("zrex-stdin-wait".to_owned())
            .spawn(move || {
                let wake_fd = wake_rd.as_raw_fd();
                while arm_rx.recv().is_ok() {
                    loop {
                        let mut fds = [
                            libc::pollfd {
                                fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                            libc::pollfd {
                                fd: wake_fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                        ];
                        let rc =
                            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                        if rc < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            let _ = ready_tx.blocking_send(false);
                            return;
                        }
                        if fds[1].revents != 0 {
                            return;
                        }
                        if (fds[0].revents & libc::POLLIN) != 0 {
                            if ready_tx.blocking_send(true).is_err() {
                                return;
                            }
                            break;
                        }
                        if (fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                        {
                            let _ = ready_tx.blocking_send(false);
                            return;
                        }
                    }
                }
            })?;
        Ok(Self {
            arm_tx: Some(arm_tx),
            wake_wr: Some(wake_wr),
            ready_rx,
            armed: false,
            thread: Some(thread),
        })
    }

    async fn wait_readable(&mut self) -> io::Result<()> {
        if !self.armed {
            let Some(tx) = &self.arm_tx else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "stdin waiter stopped",
                ));
            };
            match tx.try_send(()) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(())) => {}
                Err(std::sync::mpsc::TrySendError::Disconnected(())) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "stdin waiter stopped",
                    ));
                }
            }
            self.armed = true;
        }
        let ready = self.ready_rx.recv().await;
        self.armed = false;
        match ready {
            Some(true) => Ok(()),
            Some(false) | None => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stdin closed")),
        }
    }
}

#[cfg(unix)]
impl Drop for StdinWaiter {
    fn drop(&mut self) {
        drop(self.arm_tx.take());
        drop(self.wake_wr.take());
        self.ready_rx.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Owns the alternate screen and the ratatui terminal for one visit to the
/// picker. A new `Screen` is created after every attach, which discards the
/// previous cell buffer so the first frame after re-entry repaints everything.
pub(super) struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    theme: Theme,
    #[cfg(unix)]
    waiter: StdinWaiter,
    #[cfg(unix)]
    winch: Option<tokio::signal::unix::Signal>,
}

impl Screen {
    fn enter(_raw: &RawModeGuard) -> io::Result<Self> {
        let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        #[cfg(unix)]
        let waiter = {
            use std::os::fd::AsRawFd;
            StdinWaiter::new(io::stdin().as_raw_fd())?
        };
        #[cfg(unix)]
        let winch =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok();
        execute!(io::stdout(), EnterAlternateScreen)?;
        if let Err(err) = terminal.hide_cursor() {
            let _ = execute!(io::stdout(), LeaveAlternateScreen);
            return Err(err);
        }
        Ok(Self {
            terminal,
            theme: Theme::detect(),
            #[cfg(unix)]
            waiter,
            #[cfg(unix)]
            winch,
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

    #[cfg(unix)]
    async fn next_event(&mut self) -> io::Result<Event> {
        loop {
            if event::poll(Duration::ZERO)? {
                return event::read();
            }
            tokio::select! {
                res = self.waiter.wait_readable() => {
                    res?;
                }
                sig = async {
                    match &mut self.winch {
                        Some(sig) => sig.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if sig.is_some() {
                        return terminal::size().map(|(w, h)| Event::Resize(w, h));
                    }
                    self.winch = None;
                }
            }
        }
    }

    #[cfg(not(unix))]
    async fn next_event(&mut self) -> io::Result<Event> {
        loop {
            if event::poll(Duration::ZERO)? {
                return event::read();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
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

#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    use super::StdinWaiter;

    #[tokio::test]
    async fn stdin_waiter_blocks_when_idle_wakes_on_input_and_preserves_bytes_on_drop() {
        let (mut rd, mut wr) = std::io::pipe().unwrap();
        let mut waiter = StdinWaiter::new(rd.as_raw_fd()).unwrap();

        // Idle wait must not resolve spuriously, and cancellation must not break reuse.
        assert!(
            tokio::time::timeout(Duration::from_millis(30), waiter.wait_readable())
                .await
                .is_err()
        );

        wr.write_all(b"x").unwrap();
        tokio::time::timeout(Duration::from_secs(1), waiter.wait_readable())
            .await
            .expect("waiter should wake promptly when byte arrives")
            .unwrap();

        drop(waiter);

        let mut buf = [0u8; 1];
        rd.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"x");
    }
}
