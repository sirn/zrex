use std::collections::VecDeque;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::Duration;

use anyhow::Result;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use tokio::sync::mpsc;

use crate::config::DetachKey;

use super::keys::{contains_detach_for, detect_detach_in_input};
use super::replies::{
    ProbeDeadline, Theme, has_da1_reply, parse_theme_reply, reply_tail, split_replies,
    theme_query_batches,
};

pub(super) const THEME_PROBE_IDLE: Duration = Duration::from_millis(200);
pub(super) const THEME_PROBE_MAX: Duration = Duration::from_millis(2000);
const DETACH_DRAIN_IDLE: Duration = Duration::from_millis(150);
const DETACH_DRAIN_MAX: Duration = Duration::from_millis(400);
/// DSR Device Status Report (`CSI 5 n` -> `CSI 0 n`). Sent after `RESET_MODES`
/// on detach so any in-flight host replies (such as delayed OSC 4/10/11/12 or
/// DA1 responses over SSH) are drained in raw mode before restoring the shell.
/// Using DSR 5 instead of DA1 prevents an in-flight probe DA1 from falsely
/// ending the drain early.
const DSR_STATUS_QUERY: &[u8] = b"\x1b[5n";
const DSR_STATUS_REPLY: &[u8] = b"\x1b[0n";

const RESET_COLORS: &[u8] =
    b"\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\\x1b]104\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07";

/// Restore host terminal state on exit in case a program inside the block
/// enabled alternate screen, mouse tracking, Kitty keyboard, color-scheme
/// reporting, in-band resize reporting, or custom palette colors.
///
/// Begins with CAN (`0x18`) to abort any partial escape/OSC/DCS sequence, and
/// resets Kitty keyboard (`<99u` + `=0u`) and `modifyOtherKeys` both before
/// and after leaving the alternate screen because terminals like `foot`,
/// Kitty, and Ghostty maintain separate keyboard stacks per screen buffer.
const RESET_MODES: &[u8] = concat!(
    "\x18",
    "\x1b[?2026l",
    "\x1b[<99u\x1b[=0u",
    "\x1b[>4;0m\x1b[>4m",
    "\x1b[?9l\x1b[?1000l\x1b[?1001l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1016l",
    "\x1b[?1004l",
    "\x1b[?2004l",
    "\x1b[?2031l",
    "\x1b[?2048l",
    "\x1b[?1l\x1b>",
    "\x1b[?6l\x1b[?7h\x1b[4l",
    "\x1b[?1049l\x1b[?1047l\x1b[?47l",
    "\x1b[<99u\x1b[=0u",
    "\x1b[>4;0m\x1b[>4m",
    "\x1b[r",
    "\x1b]104\x1b\\\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\",
    "\x1b]104\x07\x1b]110\x07\x1b]111\x07\x1b]112\x07",
    "\x1b[23;0t",
    "\x1b[?25h",
    "\x1b[0m\r\n",
)
.as_bytes();

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalMode {
    RestoreOnLeave,
    KeepRawOnLeave,
}

pub(super) enum Interruptible<T> {
    Done(T),
    Detach { double: bool },
}

pub(super) enum PreAttachOutcome<T> {
    Done(T),
    Cancelled { quit: bool },
}

pub(super) struct InputReader {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    buffered: VecDeque<Vec<u8>>,
    wake: Option<std::io::PipeWriter>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl InputReader {
    pub(super) fn spawn() -> Result<Self> {
        Self::spawn_reader(std::io::stdin())
    }

    fn spawn_reader(input: impl Read + AsRawFd + Send + 'static) -> Result<Self> {
        let (wake_rd, wake_wr) = std::io::pipe()?;
        let (tx, rx) = mpsc::unbounded_channel();
        let thread = std::thread::spawn(move || {
            read_until_wake(input, wake_rd, tx);
        });
        Ok(Self {
            rx,
            buffered: VecDeque::new(),
            wake: Some(wake_wr),
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    pub(super) fn from_channel(rx: mpsc::UnboundedReceiver<Vec<u8>>) -> Self {
        Self {
            rx,
            buffered: VecDeque::new(),
            wake: None,
            thread: None,
        }
    }

    pub(super) async fn recv(&mut self) -> Option<Vec<u8>> {
        if let Some(bytes) = self.buffered.pop_front() {
            return Some(bytes);
        }
        self.rx.recv().await
    }

    pub(super) fn try_recv(&mut self) -> Option<Vec<u8>> {
        if let Some(bytes) = self.buffered.pop_front() {
            return Some(bytes);
        }
        self.rx.try_recv().ok()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.buffered.is_empty() && self.rx.is_empty()
    }

    pub(super) fn drain_detach(&mut self, detach_key: DetachKey) -> bool {
        let mut saw_detach = false;
        while let Some(bytes) = self.try_recv() {
            if detect_detach_in_input(&bytes, detach_key).is_some() {
                saw_detach = true;
            }
        }
        saw_detach
    }

    /// Awaits `future` while continuously monitoring stdin for `detach_key`.
    /// When `discard_other` is false (live session), non-detach input chunks
    /// are buffered in order and delivered on subsequent `recv()` calls; when
    /// true (offline recovery), non-detach input is dropped and EOF detaches.
    pub(super) async fn await_or_detach<T>(
        &mut self,
        detach_key: DetachKey,
        discard_other: bool,
        future: impl Future<Output = T>,
    ) -> Interruptible<T> {
        if discard_other {
            while let Some(bytes) = self.try_recv() {
                if let Some(double) = detect_detach_in_input(&bytes, detach_key) {
                    return Interruptible::Detach {
                        double: double || self.drain_detach(detach_key),
                    };
                }
            }
        }
        let mut fut = std::pin::pin!(future);
        loop {
            tokio::select! {
                biased;
                bytes = self.rx.recv() => {
                    match bytes {
                        Some(bytes) => {
                            if let Some(double) = detect_detach_in_input(&bytes, detach_key) {
                                return Interruptible::Detach {
                                    double: double || self.drain_detach(detach_key),
                                };
                            }
                            if !discard_other {
                                self.buffered.push_back(bytes);
                            }
                        }
                        None => {
                            if discard_other {
                                return Interruptible::Detach { double: false };
                            }
                            return Interruptible::Done(fut.await);
                        }
                    }
                }
                result = fut.as_mut() => return Interruptible::Done(result),
            }
        }
    }

    /// Awaits a pre-attach network step while monitoring stdin for `detach_key`
    /// or `Ctrl-C`, cancelling immediately if the user interrupts.
    pub(super) async fn await_or_cancel<T>(
        &mut self,
        detach_key: DetachKey,
        future: impl Future<Output = T>,
    ) -> PreAttachOutcome<T> {
        let mut fut = std::pin::pin!(future);
        loop {
            tokio::select! {
                biased;
                bytes = self.rx.recv() => {
                    match bytes {
                        Some(bytes) => {
                            if let Some(double) = detect_detach_in_input(&bytes, detach_key) {
                                return PreAttachOutcome::Cancelled {
                                    quit: double || self.drain_detach(detach_key),
                                };
                            }
                            if contains_detach_for(&bytes, DetachKey::Ctrl(0x03)) {
                                return PreAttachOutcome::Cancelled { quit: true };
                            }
                        }
                        None => return PreAttachOutcome::Cancelled { quit: true },
                    }
                }
                result = fut.as_mut() => return PreAttachOutcome::Done(result),
            }
        }
    }

    pub(super) fn stop(&mut self) {
        if let Some(mut wake) = self.wake.take() {
            let _ = wake.write_all(&[1]);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    /// Stops the background reader thread so it cannot steal subsequent keys
    /// from the picker, and reports whether any already-queued chunks carried a
    /// second detach key.
    pub(super) fn stop_and_drain_detach(&mut self, detach_key: DetachKey) -> bool {
        self.stop();
        self.drain_detach(detach_key)
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_until_wake(
    mut input: impl Read + AsRawFd,
    wake_rd: std::io::PipeReader,
    tx: mpsc::UnboundedSender<Vec<u8>>,
) {
    let input_fd = input.as_raw_fd();
    let wake_fd = wake_rd.as_raw_fd();
    let mut buf = [0u8; 4096];
    loop {
        let mut fds = [
            libc::pollfd {
                fd: input_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2 as libc::nfds_t, -1) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[1].revents != 0 {
            return;
        }
        if fds[0].revents != 0 {
            match input.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
    }
}

pub(super) struct ProbeOutcome {
    pub(super) theme: Theme,
    pub(super) tail: Vec<u8>,
    pub(super) da1_seen: bool,
    pub(super) replied: bool,
}

fn drain_ready_input(fd: i32, input: &mut impl Read, chunk: &mut [u8]) {
    loop {
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1 as libc::nfds_t, 0) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 || (pfd.revents & libc::POLLIN) == 0 {
            break;
        }
        match input.read(chunk) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn poll_until(
    fd: i32,
    input: &mut impl Read,
    buf: &mut Vec<u8>,
    chunk: &mut [u8],
    deadline: &mut ProbeDeadline,
    mut done: impl FnMut(&[u8]) -> bool,
) {
    while !done(buf) {
        let Some(remaining) = deadline.remaining() else {
            break;
        };
        let timeout_ms = (remaining.as_millis() as i32).max(1);
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1 as libc::nfds_t, timeout_ms) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            break;
        }
        match input.read(chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                deadline.bump();
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn probe_theme_with(
    out: &mut impl Write,
    input: &mut (impl Read + AsRawFd),
    idle_timeout: Duration,
    max_timeout: Duration,
) -> ProbeOutcome {
    let fd = input.as_raw_fd();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];

    // Clear any stale reply bytes already queued in stdin so an earlier DA1
    // cannot short-circuit batch 0.
    drain_ready_input(fd, input, &mut chunk);

    let mut deadline = ProbeDeadline::new(idle_timeout, max_timeout);
    let mut all_da1_seen = true;

    for batch in theme_query_batches(true) {
        let batch_start = buf.len();
        if out.write_all(batch.as_bytes()).is_err() || out.flush().is_err() {
            all_da1_seen = false;
            break;
        }

        poll_until(fd, input, &mut buf, &mut chunk, &mut deadline, |buf| {
            has_da1_reply(&buf[batch_start..])
        });

        if !has_da1_reply(&buf[batch_start..]) {
            all_da1_seen = false;
            break;
        }
    }

    let tail = reply_tail(&buf).map_or_else(Vec::new, |start| buf[start..].to_vec());
    let replied = !buf.is_empty();
    ProbeOutcome {
        theme: parse_theme_reply(&buf),
        tail,
        da1_seen: all_da1_seen,
        replied,
    }
}

fn has_dsr_reply(bytes: &[u8]) -> bool {
    bytes
        .windows(DSR_STATUS_REPLY.len())
        .any(|window| window == DSR_STATUS_REPLY)
}

/// Writes `RESET_MODES` and, when `wait_for_dsr` is true, sends a DSR status
/// query (`CSI 5 n`) and drains stdin while raw mode is still active until the
/// terminal replies `CSI 0 n` (or the deadline expires). This ensures any
/// in-flight OSC/DA1 replies over SSH arrive and are discarded before cooked
/// mode or the picker resumes. Returns true if the drained bytes contained the
/// configured detach key (fast double-detach).
fn drain_after_reset_with(
    out: &mut impl Write,
    input: &mut (impl Read + AsRawFd),
    detach_key: DetachKey,
    wait_for_dsr: bool,
    idle_timeout: Duration,
    max_timeout: Duration,
) -> Result<bool> {
    out.write_all(RESET_MODES)?;
    if !wait_for_dsr {
        out.flush()?;
        return Ok(false);
    }
    out.write_all(DSR_STATUS_QUERY)?;
    out.flush()?;

    let fd = input.as_raw_fd();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut deadline = ProbeDeadline::new(idle_timeout, max_timeout);

    poll_until(
        fd,
        input,
        &mut buf,
        &mut chunk,
        &mut deadline,
        has_dsr_reply,
    );

    let saw_detach = if detach_key == DetachKey::Ctrl(0x07) {
        let (_, typed) = split_replies(&buf);
        contains_detach_for(&typed, detach_key)
    } else {
        contains_detach_for(&buf, detach_key)
    };
    Ok(saw_detach)
}

pub(super) struct Screen {
    stdout: std::io::Stdout,
    entered: bool,
    host_replied: bool,
    terminal_mode: TerminalMode,
}

impl Screen {
    pub(super) fn enter(terminal_mode: TerminalMode) -> Result<Self> {
        enable_raw_mode()?;
        let mut screen = Self {
            stdout: std::io::stdout(),
            entered: true,
            host_replied: false,
            terminal_mode,
        };
        // Clear any leftover OSC 4/10/11/12 overrides before probing the host
        // terminal's theme, and save the host title so RESET_MODES can restore it.
        screen.stdout.write_all(RESET_COLORS)?;
        screen.stdout.write_all(b"\x1b[22;0t")?;
        screen.stdout.flush()?;
        Ok(screen)
    }

    /// Returns the theme and any unfinished reply state if the probe timed out.
    pub(super) fn probe_theme(&mut self) -> ProbeOutcome {
        let mut stdin = std::io::stdin();
        let outcome = probe_theme_with(
            &mut self.stdout,
            &mut stdin,
            THEME_PROBE_IDLE,
            THEME_PROBE_MAX,
        );
        self.host_replied |= outcome.replied;
        outcome
    }

    pub(super) fn out(&mut self) -> &mut std::io::Stdout {
        &mut self.stdout
    }

    pub(super) fn leave_and_drain(
        &mut self,
        detach_key: DetachKey,
        host_replied: bool,
    ) -> Result<bool> {
        if !self.entered {
            return Ok(false);
        }
        self.entered = false;
        let wait_for_dsr = self.host_replied || host_replied;
        let mut stdin = std::io::stdin();
        let io_result = drain_after_reset_with(
            &mut self.stdout,
            &mut stdin,
            detach_key,
            wait_for_dsr,
            DETACH_DRAIN_IDLE,
            DETACH_DRAIN_MAX,
        );
        let raw_result = if self.terminal_mode == TerminalMode::RestoreOnLeave {
            disable_raw_mode().map_err(anyhow::Error::from)
        } else {
            Ok(())
        };
        let saw_detach = io_result?;
        raw_result?;
        Ok(saw_detach)
    }

    fn leave_immediate(&mut self) -> Result<()> {
        if !self.entered {
            return Ok(());
        }
        self.entered = false;
        let io_result = self
            .stdout
            .write_all(RESET_MODES)
            .and_then(|()| self.stdout.flush())
            .map_err(anyhow::Error::from);
        let raw_result = if self.terminal_mode == TerminalMode::RestoreOnLeave {
            disable_raw_mode().map_err(anyhow::Error::from)
        } else {
            Ok(())
        };
        io_result?;
        raw_result?;
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.leave_immediate();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::time::Duration;

    use crate::config::DetachKey;

    use super::super::replies::{PALETTE_BATCH, PALETTE_LEN, Replies, theme_query_batches};
    use super::{
        DSR_STATUS_QUERY, DSR_STATUS_REPLY, InputReader, Interruptible, PreAttachOutcome,
        RESET_MODES, drain_after_reset_with, probe_theme_with,
    };

    #[tokio::test]
    async fn input_reader_stops_without_consuming_subsequent_bytes_and_drains_queued_detach() {
        let (input_rd, mut input_wr) = std::io::pipe().unwrap();
        // Keep a duplicate read handle on the same pipe so we can verify bytes
        // written after stop() are not stolen by the background thread.
        let mut reader_after = input_rd.try_clone().unwrap();
        let mut reader = InputReader::spawn_reader(input_rd).unwrap();

        input_wr.write_all(b"hello").unwrap();
        let first = tokio::time::timeout(Duration::from_secs(1), reader.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, b"hello");

        // Queue a detach byte and wait until the reader thread has placed it in the channel.
        input_wr.write_all(b"\x1c").unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while reader.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(reader.stop_and_drain_detach(DetachKey::default()));

        // Bytes written after stop() stay in the pipe for the next reader (e.g. picker).
        input_wr.write_all(b"\x1cnext").unwrap();
        let mut remaining = [0u8; 16];
        let n = reader_after.read(&mut remaining).unwrap();
        assert_eq!(&remaining[..n], b"\x1cnext");
    }

    #[test]
    fn probe_theme_with_paces_batches_by_da1_ignores_stale_da1_and_keeps_incomplete_tail() {
        // 1) Simulate Konsole answering each 64-color batch only after it is
        // written (using BEL for OSC 4, ST for OSC 10/11/12, plus an immediate
        // CSI ?997 scheme report and DA1). Pre-seed a stale DA1 in stdin to
        // ensure it is drained and cannot short-circuit batch 0.
        let (mut query_rd, mut query_wr) = std::io::pipe().unwrap();
        let (mut reply_rd, mut reply_wr) = std::io::pipe().unwrap();
        reply_wr.write_all(b"\x1b[?1;2c").unwrap();

        let expected_batches = theme_query_batches(true);
        let terminal = std::thread::spawn(move || {
            let mut read_buf = [0u8; 4096];
            for (batch_idx, expected) in expected_batches.iter().enumerate() {
                let mut got = Vec::new();
                while got.len() < expected.len() {
                    let n = query_rd.read(&mut read_buf).unwrap();
                    assert!(n > 0);
                    got.extend_from_slice(&read_buf[..n]);
                }
                assert_eq!(got, expected.as_bytes(), "batch {batch_idx} mismatch");

                let mut resp = Vec::new();
                if batch_idx == 0 {
                    resp.extend_from_slice(
                        b"\x1b]10;rgb:cdcd/d6d6/f4f4\x1b\\\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\\x1b[?997;1n",
                    );
                }
                let start = batch_idx * PALETTE_BATCH;
                let end = (start + PALETTE_BATCH).min(PALETTE_LEN);
                for index in start..end {
                    resp.extend_from_slice(
                        format!("\x1b]4;{index};rgb:0000/0000/5f5f\x07").as_bytes(),
                    );
                }
                resp.extend_from_slice(b"\x1b[?1;2c");
                assert!(
                    resp.len() < 2048,
                    "each batch reply must stay well under 4 KiB"
                );
                reply_wr.write_all(&resp).unwrap();
            }
        });

        let probed = probe_theme_with(
            &mut query_wr,
            &mut reply_rd,
            Duration::from_millis(500),
            Duration::from_millis(2000),
        );
        drop(query_wr);
        terminal.join().unwrap();
        assert!(probed.da1_seen);
        assert!(probed.tail.is_empty());
        assert_eq!(probed.theme.background.as_deref(), Some("#1e1e2e"));
        assert_eq!(probed.theme.palette.len(), PALETTE_LEN);

        // 2) If a batch times out mid-OSC-4 right before `5f\x07`, probing
        // stops after that batch and returns `da1_seen == false` + the tail.
        // The reply follows the query instead of a fixed sleep, so a loaded
        // runner neither lands it before the stale-input drain nor after the
        // batch gives up.
        struct SignalOnWrite<'a> {
            out: &'a mut Vec<u8>,
            written: std::sync::mpsc::Sender<()>,
        }

        impl std::io::Write for SignalOnWrite<'_> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let written = self.out.write(buf)?;
                let _ = self.written.send(());
                Ok(written)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.out.flush()
            }
        }

        let (mut in_rd, mut in_wr) = std::io::pipe().unwrap();
        let (written, written_rd) = std::sync::mpsc::channel();
        let (release, release_rd) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            written_rd.recv().unwrap();
            in_wr
                .write_all(b"\x1b]10;rgb:1111/2222/3333\x1b\\\x1b]4;149;rgb:afaf/d7d7/5f")
                .unwrap();
            // Hold the pipe open until the probe gives up, so the batch ends by
            // its idle timeout and not by end-of-file.
            release_rd.recv().unwrap();
        });
        let mut out = Vec::new();
        let probed = probe_theme_with(
            &mut SignalOnWrite {
                out: &mut out,
                written,
            },
            &mut in_rd,
            Duration::from_millis(250),
            Duration::from_millis(750),
        );
        let _ = release.send(());
        writer.join().unwrap();
        assert!(!probed.da1_seen);
        assert_eq!(probed.tail, b"\x1b]4;149;rgb:afaf/d7d7/5f");
        // Only batch 0 was written before timing out.
        assert_eq!(out, theme_query_batches(true)[0].as_bytes());

        let mut replies = Replies::default();
        replies.hold_probe(probed.tail, !probed.da1_seen);
        let (found, typed) = replies.push(b"5f\x07\x1b[?1;2c");
        assert!(typed.is_empty());
        assert_eq!(found, b"\x1b]4;149;rgb:afaf/d7d7/5f5f\x07\x1b[?1;2c");
    }

    #[test]
    fn probe_theme_with_stops_after_unresponsive_batch_zero_and_keeps_completed_batches() {
        // 1) Silent terminal: only batch 0 is sent, returns within idle timeout.
        let (mut in_rd, _in_wr) = std::io::pipe().unwrap();
        let mut out = Vec::new();
        let start = std::time::Instant::now();
        let probed = probe_theme_with(
            &mut out,
            &mut in_rd,
            Duration::from_millis(25),
            Duration::from_millis(200),
        );
        assert!(start.elapsed() < Duration::from_millis(120));
        assert!(!probed.da1_seen);
        assert!(probed.tail.is_empty());
        assert!(probed.theme.is_empty());
        assert_eq!(out, theme_query_batches(true)[0].as_bytes());

        // 2) Terminal answers batches 0 and 1, then cuts off mid-batch 2 before `5f\x07`.
        // Batch 3 must not be sent, batches 0..2's 128 colors are preserved, and
        // batch 2's partial tail is returned for Replies reassembly.
        let (mut query_rd, mut query_wr) = std::io::pipe().unwrap();
        let (mut reply_rd, mut reply_wr) = std::io::pipe().unwrap();
        let batches = theme_query_batches(true);
        let terminal = std::thread::spawn(move || {
            let mut read_buf = [0u8; 4096];
            for (batch_idx, expected) in batches.iter().take(3).enumerate() {
                let mut got = Vec::new();
                while got.len() < expected.len() {
                    let n = query_rd.read(&mut read_buf).unwrap();
                    assert!(n > 0);
                    got.extend_from_slice(&read_buf[..n]);
                }
                assert_eq!(got, expected.as_bytes());

                let mut resp = Vec::new();
                if batch_idx == 0 {
                    resp.extend_from_slice(b"\x1b]11;rgb:1e1e/1e1e/2e2e\x1b\\");
                }
                if batch_idx < 2 {
                    let start = batch_idx * PALETTE_BATCH;
                    let end = start + PALETTE_BATCH;
                    for index in start..end {
                        resp.extend_from_slice(
                            format!("\x1b]4;{index};rgb:0000/0000/5f5f\x07").as_bytes(),
                        );
                    }
                    resp.extend_from_slice(b"\x1b[?1;2c");
                    reply_wr.write_all(&resp).unwrap();
                } else {
                    reply_wr.write_all(b"\x1b]4;149;rgb:afaf/d7d7/5f").unwrap();
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
            // Verify batch 3 was never sent.
            let mut extra = [0u8; 64];
            let n = query_rd.read(&mut extra).unwrap();
            assert_eq!(
                n, 0,
                "batch 3 should not be written after batch 2 timed out"
            );
        });

        let probed = probe_theme_with(
            &mut query_wr,
            &mut reply_rd,
            Duration::from_millis(25),
            Duration::from_millis(250),
        );
        drop(query_wr);
        terminal.join().unwrap();
        assert!(!probed.da1_seen);
        assert_eq!(probed.theme.background.as_deref(), Some("#1e1e2e"));
        assert_eq!(probed.theme.palette.len(), PALETTE_BATCH * 2);
        assert_eq!(probed.tail, b"\x1b]4;149;rgb:afaf/d7d7/5f");
    }

    #[test]
    fn probe_theme_with_recovers_cleanly_on_reattach_after_abandoned_probe_tail() {
        // Simulate detach -> reattach on the same stdin pipe: leftover `5f\x07`
        // and stale DA1 from an interrupted earlier attach sit in stdin when
        // the new attach probe begins.
        let (mut query_rd, mut query_wr) = std::io::pipe().unwrap();
        let (mut reply_rd, mut reply_wr) = std::io::pipe().unwrap();
        reply_wr.write_all(b"5f\x07\x1b[?1;2c").unwrap();

        let batches = theme_query_batches(true);
        let terminal = std::thread::spawn(move || {
            let mut read_buf = [0u8; 4096];
            for (batch_idx, expected) in batches.iter().enumerate() {
                let mut got = Vec::new();
                while got.len() < expected.len() {
                    let n = query_rd.read(&mut read_buf).unwrap();
                    assert!(n > 0);
                    got.extend_from_slice(&read_buf[..n]);
                }
                assert_eq!(got, expected.as_bytes());
                let mut resp = Vec::new();
                let start = batch_idx * PALETTE_BATCH;
                let end = (start + PALETTE_BATCH).min(PALETTE_LEN);
                for index in start..end {
                    resp.extend_from_slice(
                        format!("\x1b]4;{index};rgb:1111/2222/5f5f\x07").as_bytes(),
                    );
                }
                resp.extend_from_slice(b"\x1b[?1;2c");
                reply_wr.write_all(&resp).unwrap();
            }
        });

        let probed = probe_theme_with(
            &mut query_wr,
            &mut reply_rd,
            Duration::from_millis(100),
            Duration::from_millis(500),
        );
        drop(query_wr);
        terminal.join().unwrap();
        assert!(probed.da1_seen);
        assert!(probed.tail.is_empty());
        assert_eq!(probed.theme.palette.len(), PALETTE_LEN);
    }

    #[test]
    fn reset_modes_clears_kitty_keyboard_on_both_screens_and_foot_modes() {
        let reset = std::str::from_utf8(RESET_MODES).unwrap();
        assert!(reset.starts_with('\x18'));
        assert!(reset.contains("\x1b[?2048l"));
        assert!(reset.contains("\x1b[?1016l"));
        assert!(reset.contains("\x1b[?1049l\x1b[?1047l\x1b[?47l"));

        let leave_alt = reset.find("\x1b[?1049l").unwrap();
        let first_kitty = reset.find("\x1b[<99u\x1b[=0u").unwrap();
        let last_kitty = reset.rfind("\x1b[<99u\x1b[=0u").unwrap();
        assert!(first_kitty < leave_alt);
        assert!(last_kitty > leave_alt);
    }

    #[test]
    fn drain_after_reset_consumes_inflight_osc_and_stale_da1_until_dsr_reply() {
        let (mut query_rd, mut query_wr) = std::io::pipe().unwrap();
        let (mut reply_rd, mut reply_wr) = std::io::pipe().unwrap();

        let terminal = std::thread::spawn(move || {
            let mut expected = Vec::new();
            expected.extend_from_slice(RESET_MODES);
            expected.extend_from_slice(DSR_STATUS_QUERY);
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while got.len() < expected.len() {
                let n = query_rd.read(&mut buf).unwrap();
                assert!(n > 0);
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(got, expected);

            // Simulate delayed SSH OSC 4 + stale DA1 from an earlier probe arriving
            // before the DSR 5 sentinel reply, plus a queued second Ctrl-\.
            reply_wr
                .write_all(b"\x1b]4;12;rgb:1111/2222/3333\x1b\\\x1b[?62;22c")
                .unwrap();
            std::thread::sleep(Duration::from_millis(10));
            reply_wr.write_all(b"\x1c").unwrap();
            reply_wr.write_all(DSR_STATUS_REPLY).unwrap();
        });

        let saw_detach = drain_after_reset_with(
            &mut query_wr,
            &mut reply_rd,
            DetachKey::default(),
            true,
            Duration::from_millis(200),
            Duration::from_millis(500),
        )
        .unwrap();
        terminal.join().unwrap();
        assert!(saw_detach);

        // When wait_for_dsr is false (e.g. terminal never answered queries), only RESET_MODES
        // is written and drain returns immediately without sending CSI 5 n.
        let mut out = Vec::new();
        let (mut dummy_rd, _dummy_wr) = std::io::pipe().unwrap();
        let saw_detach = drain_after_reset_with(
            &mut out,
            &mut dummy_rd,
            DetachKey::default(),
            false,
            Duration::from_millis(200),
            Duration::from_millis(500),
        )
        .unwrap();
        assert!(!saw_detach);
        assert_eq!(out, RESET_MODES);
    }

    #[tokio::test]
    async fn input_reader_buffers_typing_during_live_rpc_and_interrupts_on_detach_or_cancel() {
        // 1. Live RPC: non-detach keystrokes are buffered in order while awaiting.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut input = InputReader::from_channel(rx);
        tx.send(b"ab".to_vec()).unwrap();
        tx.send(b"cd".to_vec()).unwrap();
        let res = input
            .await_or_detach(DetachKey::default(), false, async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                42
            })
            .await;
        assert!(matches!(res, Interruptible::Done(42)));
        assert_eq!(input.recv().await, Some(b"ab".to_vec()));
        assert_eq!(input.recv().await, Some(b"cd".to_vec()));

        // 2. Live RPC hung on a dead link: detach key interrupts immediately.
        tx.send(b"x\x1c\x1c".to_vec()).unwrap();
        let res = input
            .await_or_detach(DetachKey::default(), false, std::future::pending::<()>())
            .await;
        assert!(matches!(res, Interruptible::Detach { double: true }));

        // 3. Pre-attach connect hung: Ctrl-\ cancels back to picker, Ctrl-C quits.
        tx.send(b"\x1c".to_vec()).unwrap();
        let res = input
            .await_or_cancel(DetachKey::default(), std::future::pending::<()>())
            .await;
        assert!(matches!(res, PreAttachOutcome::Cancelled { quit: false }));

        tx.send(b"\x03".to_vec()).unwrap();
        let res = input
            .await_or_cancel(DetachKey::default(), std::future::pending::<()>())
            .await;
        assert!(matches!(res, PreAttachOutcome::Cancelled { quit: true }));
    }
}
