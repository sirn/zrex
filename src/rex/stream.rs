//! Each Rex in-band message is an APC escape sequence:
//! `ESC _ rex1;NONCE;JSON ESC \`. A program inside the terminal can print a
//! look-alike, so only a matching channel nonce counts.

use anyhow::{Result, bail};

pub fn snapshot_len(bytes: &[u8]) -> Result<Option<usize>> {
    const MAGIC: &[u8; 8] = b"GHOSTSNP";
    if bytes.len() < 10 {
        return Ok(None);
    }
    if &bytes[..8] != MAGIC {
        bail!("the stream does not start with a terminal snapshot");
    }
    let mut offset: usize = 10;
    loop {
        let header_end = offset
            .checked_add(10)
            .ok_or_else(|| anyhow::anyhow!("terminal snapshot header overflow"))?;
        if bytes.len() < header_end {
            return Ok(None);
        }
        let tag = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
        let len = u32::from_le_bytes([
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
            bytes[offset + 5],
        ]) as usize;
        let end = header_end
            .checked_add(len)
            .ok_or_else(|| anyhow::anyhow!("terminal snapshot record length overflow"))?;
        if bytes.len() < end {
            return Ok(None);
        }
        offset = end;
        // Tag 6 is FINISH, the end of the snapshot.
        if tag == 6 {
            return Ok(Some(offset));
        }
    }
}

/// Upper bound for buffering a potential in-band Rex APC before streaming it
/// through as a foreign string sequence.
const MAX_REX_APC_BYTES: usize = 64 * 1024;
const TMUX_DCS_PREFIX: &[u8] = b"tmux;";

#[derive(Clone, Copy, PartialEq, Eq)]
enum CsiIntroducer {
    EscBracket,
    EscC1,
    C1,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringKind {
    /// Non-APC string (`DCS` `ESC P`, `SOS` `ESC X`, `PM` `ESC ^`): cancelled
    /// with `CAN`.
    Other,
    /// Foreign APC (`ESC _`): Ghostty dispatches `apc_end` on `ESC` but cancels
    /// on `CAN`, so terminate with `ST` (`ESC \`) to preserve APC execution.
    Apc,
}

enum State {
    Ground,
    SawEsc,
    InApc {
        /// Channel nonce bound when this APC started so a mid-APC `RESUME`
        /// nonce rotation does not turn an in-flight Rex APC into foreign data.
        nonce: String,
        data: Vec<u8>,
        saw_esc: bool,
    },
    InOsc {
        data: Vec<u8>,
        /// Index of the `;` separator once a valid `0*0;` or `0*2;` title code
        /// has been matched.
        semi_pos: Option<usize>,
        saw_esc: bool,
    },
    /// Inside a DCS (`ESC P ... ST`). `tmux_prefix` counts matched bytes of
    /// `TMUX_DCS_PREFIX` (`5` = active tmux passthrough where `CAN`, `SUB`,
    /// and any `ESC` not followed by `\` remain payload bytes, matching tmux's
    /// `dcs_escape`; `u8::MAX` = non-tmux DCS). Before `'t'`
    /// (`tmux_prefix == 0`), C0 controls and `DEL` are ignored just as in
    /// tmux's `dcs_entry`; once `'t'` starts the payload, `"mux;"` must match
    /// literally.
    InDcs {
        tmux_prefix: u8,
        saw_esc: bool,
    },
    /// Inside a non-Rex string sequence (`SOS` `ESC X`, `PM` `ESC ^`, or a
    /// foreign `APC` once it diverges from `rex1;<nonce>;`) passed through
    /// verbatim until `ST`, `CAN`/`SUB`, `0x9b` (8-bit CSI), or a non-ST `ESC`
    /// abort.
    InString {
        saw_esc: bool,
    },
    /// Consumes the remainder of a string sequence (`DCS`, `SOS`, `PM`, or
    /// `APC`) whose introducer was in discarded pre-prime output so its
    /// trailing payload is not printed as bare screen text after `prime()`.
    DiscardString {
        is_dcs: bool,
        tmux_prefix: u8,
        saw_esc: bool,
    },
    /// Consumes the remainder of an `OSC` whose introducer was in discarded
    /// pre-prime output.
    DiscardOsc {
        saw_esc: bool,
    },
    /// Consumes the remainder of a `CSI` whose introducer was in discarded
    /// pre-prime output.
    DiscardCsi,
    /// Consumes the remainder of a bare `ESC` that sat at the end of discarded
    /// pre-prime output.
    DiscardEsc,
    /// Consumes the remainder of an `ESC <intermediate>` sequence whose
    /// introducer was in discarded pre-prime output.
    DiscardEscIntermediate,
    /// Consumes orphaned UTF-8 continuation bytes (`0x80..=0xbf`) belonging to
    /// an incomplete multi-byte character at the end of discarded pre-prime
    /// output.
    DiscardUtf8(u8),
    /// Holds the prefix of a potential primary DSR query
    /// (`CSI 0* (5|6) [;] n`, 7-bit `ESC [` or 8-bit `ESC 0x9b` / `0x9b`):
    /// - `zeros` saturates at `u8::MAX` so arbitrary leading-zero runs (which
    ///   Ghostty's `stream.zig` CSI fast path still answers via `acc_idx |= 1`)
    ///   are stripped while non-DSR replay stays bounded under 260 bytes.
    /// - `trailing_semi` accepts `CSI 5;n` / `CSI 6;n` (which Ghostty's
    ///   `Parser.zig` dispatches as 1-element `[5]`/`[6]`, whereas `6;0n` and
    ///   `6;;n` push 2 parameters `[6, 0]` and are rejected by `params.len != 1`;
    ///   `6:0n` and intermediate forms like `6 n` are also rejected by Ghostty).
    InCsi {
        introducer: CsiIntroducer,
        zeros: u8,
        target: Option<u8>,
        trailing_semi: bool,
    },
}

/// Tracks whether bytes already written to `self.out` left the host terminal
/// mid-sequence (or mid-UTF-8 character via `utf8_pending`), so stripping a
/// subsequent sequence terminates or cancels the earlier state cleanly.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HostState {
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    Osc { saw_esc: bool },
    String { saw_esc: bool, kind: StringKind },
}

pub fn format_osc_title(code: u8, title: &str, terminator: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + title.len() + terminator.len());
    out.extend_from_slice(b"\x1b]");
    out.push(code);
    out.extend_from_slice(b";zrex");
    if !title.is_empty() {
        out.extend_from_slice(b": ");
        out.extend_from_slice(title.as_bytes());
    }
    out.extend_from_slice(terminator);
    out
}

pub struct Filter {
    nonce: String,
    state: State,
    host_state: HostState,
    utf8_pending: u8,
    out: Vec<u8>,
}

impl Filter {
    pub fn new(nonce: u64) -> Self {
        Self {
            nonce: nonce.to_string(),
            state: State::Ground,
            host_state: HostState::Ground,
            utf8_pending: 0,
            out: Vec::new(),
        }
    }

    /// Updates the Rex APC channel nonce after a seamless `/api/data` `RESUME`
    /// without discarding buffered escape-sequence parser state.
    pub fn set_nonce(&mut self, nonce: u64) {
        self.nonce = nonce.to_string();
    }

    /// True when bytes emitted to `stdout` leave the host terminal cleanly in
    /// `Ground` with no pending multi-byte UTF-8 character, so out-of-band OSC
    /// title writes (such as reconnecting status) will not split an active
    /// escape sequence or UTF-8 sequence across a `RESUME`.
    pub fn host_is_ground(&self) -> bool {
        self.host_state == HostState::Ground && self.utf8_pending == 0
    }

    /// Resets tracked host-terminal state after discarding pre-prime output
    /// that was never written to the host terminal. Any sequence or multi-byte
    /// UTF-8 character whose opening bytes were in that discarded output
    /// transitions to a discard state so its trailing bytes are swallowed until
    /// it terminates or aborts.
    pub fn reset_host_state(&mut self) {
        let prev_host = self.host_state;
        let prev_utf8 = self.utf8_pending;
        self.host_state = HostState::Ground;
        self.utf8_pending = 0;
        let prev_state = std::mem::replace(&mut self.state, State::Ground);
        self.state = match (prev_state, prev_host) {
            (
                State::InDcs {
                    tmux_prefix,
                    saw_esc,
                },
                _,
            ) => State::DiscardString {
                is_dcs: true,
                tmux_prefix,
                saw_esc,
            },
            (State::InString { saw_esc }, _) | (State::InApc { saw_esc, .. }, _) => {
                State::DiscardString {
                    is_dcs: false,
                    tmux_prefix: u8::MAX,
                    saw_esc,
                }
            }
            (State::InOsc { saw_esc, .. }, _) => State::DiscardOsc { saw_esc },
            (State::InCsi { .. }, _) => State::DiscardCsi,
            (
                state @ (State::DiscardString { .. }
                | State::DiscardOsc { .. }
                | State::DiscardCsi
                | State::DiscardEsc
                | State::DiscardEscIntermediate
                | State::DiscardUtf8(_)),
                _,
            ) => state,
            (State::SawEsc, HostState::Osc { .. }) => State::DiscardOsc { saw_esc: true },
            (State::SawEsc, HostState::String { .. }) => State::DiscardString {
                is_dcs: false,
                tmux_prefix: u8::MAX,
                saw_esc: true,
            },
            (State::SawEsc, _) => State::DiscardEsc,
            (State::Ground, HostState::Osc { saw_esc }) => State::DiscardOsc { saw_esc },
            (State::Ground, HostState::String { saw_esc, .. }) => State::DiscardString {
                is_dcs: false,
                tmux_prefix: u8::MAX,
                saw_esc,
            },
            (State::Ground, HostState::Csi) => State::DiscardCsi,
            (State::Ground, HostState::EscapeIntermediate) => State::DiscardEscIntermediate,
            (State::Ground, HostState::Escape) => State::DiscardEsc,
            (State::Ground, HostState::Ground) if prev_utf8 > 0 => State::DiscardUtf8(prev_utf8),
            (State::Ground, HostState::Ground) => State::Ground,
        };
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        self.push_into(bytes, &mut out);
        out
    }

    pub fn push_into(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        std::mem::swap(&mut self.out, out);
        self.process_bytes(bytes);
        std::mem::swap(&mut self.out, out);
    }

    fn process_bytes(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            if matches!(self.state, State::Ground)
                && self.host_state == HostState::Ground
                && self.utf8_pending == 0
            {
                let run = bytes
                    .iter()
                    .position(|&b| b >= 0x80 || b == 0x1b)
                    .unwrap_or(bytes.len());
                if run > 0 {
                    self.out.extend_from_slice(&bytes[..run]);
                    bytes = &bytes[run..];
                    continue;
                }
            }
            self.byte(bytes[0]);
            bytes = &bytes[1..];
        }
    }

    fn emit_byte(&mut self, byte: u8) {
        self.out.push(byte);
        self.advance_host(byte);
    }

    fn emit_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.emit_byte(byte);
        }
    }

    /// Ensures the host terminal returns to `Ground` with no pending multi-byte
    /// UTF-8 sequence before swallowing a sequence whose opening `ESC` would
    /// otherwise have ended or aborted earlier emitted state:
    /// - For `HostState::Osc` and foreign `APC` (`StringKind::Apc`), emits `ST`
    ///   (`ESC \`) so Ghostty preserves `osc_end`/`apc_end`-on-`ESC` dispatch.
    /// - For other incomplete escape/CSI/string states or partial UTF-8 bytes,
    ///   emits `CAN` (`0x18`), assuming a VT500-compatible host that cancels
    ///   active sequences and ignores `CAN` in ground while breaking UTF-8.
    fn cancel_host_if_needed(&mut self) {
        match self.host_state {
            HostState::Osc { saw_esc: false }
            | HostState::String {
                saw_esc: false,
                kind: StringKind::Apc,
            } => {
                self.out.extend_from_slice(b"\x1b\\");
                self.host_state = HostState::Ground;
                self.utf8_pending = 0;
            }
            HostState::Osc { saw_esc: true }
            | HostState::String {
                saw_esc: true,
                kind: StringKind::Apc,
            } => {
                self.out.push(b'\\');
                self.host_state = HostState::Ground;
                self.utf8_pending = 0;
            }
            HostState::Ground if self.utf8_pending == 0 => {}
            _ => {
                self.out.push(0x18);
                self.host_state = HostState::Ground;
                self.utf8_pending = 0;
            }
        }
    }

    /// Preserves `ST`-dispatched host state (`OSC`, foreign `APC`) before
    /// forwarding `CAN`/`SUB` after a buffered `ESC` had already exited that
    /// sequence.
    fn emit_cancel_after_buffered_esc(&mut self, byte: u8) {
        if matches!(
            self.host_state,
            HostState::Osc { .. }
                | HostState::String {
                    kind: StringKind::Apc,
                    ..
                }
        ) {
            self.cancel_host_if_needed();
        }
        self.emit_byte(byte);
    }

    fn advance_host(&mut self, byte: u8) {
        if byte == 0x18 || byte == 0x1a {
            self.host_state = HostState::Ground;
            self.utf8_pending = 0;
            return;
        }
        match self.host_state {
            HostState::Ground => {
                if byte == 0x1b {
                    self.host_state = HostState::Escape;
                    self.utf8_pending = 0;
                } else {
                    self.utf8_pending = next_utf8_pending(self.utf8_pending, byte);
                }
            }
            HostState::Escape => match byte {
                0x1b => {}
                b'[' | 0x9b => self.host_state = HostState::Csi,
                b']' | 0x9d => self.host_state = HostState::Osc { saw_esc: false },
                b'_' | 0x9f => {
                    self.host_state = HostState::String {
                        saw_esc: false,
                        kind: StringKind::Apc,
                    };
                }
                b'P' | b'X' | b'^' | 0x90 | 0x98 | 0x9e => {
                    self.host_state = HostState::String {
                        saw_esc: false,
                        kind: StringKind::Other,
                    };
                }
                0x20..=0x2f => self.host_state = HostState::EscapeIntermediate,
                0x30..=0x7e | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c => {
                    self.host_state = HostState::Ground;
                }
                // C0 execute controls, DEL, and 0xa0..=0xff stay in Escape
                // (matching Ghostty's `parse_table.zig`).
                _ => {}
            },
            HostState::EscapeIntermediate => match byte {
                0x1b => self.host_state = HostState::Escape,
                0x9b => self.host_state = HostState::Csi,
                0x9d => self.host_state = HostState::Osc { saw_esc: false },
                0x9f => {
                    self.host_state = HostState::String {
                        saw_esc: false,
                        kind: StringKind::Apc,
                    };
                }
                0x90 | 0x98 | 0x9e => {
                    self.host_state = HostState::String {
                        saw_esc: false,
                        kind: StringKind::Other,
                    };
                }
                0x30..=0x7e | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c => {
                    self.host_state = HostState::Ground;
                }
                _ => {}
            },
            HostState::Csi => match byte {
                0x1b => self.host_state = HostState::Escape,
                0x9b => self.host_state = HostState::Csi,
                0x9d => self.host_state = HostState::Osc { saw_esc: false },
                0x9f => {
                    self.host_state = HostState::String {
                        saw_esc: false,
                        kind: StringKind::Apc,
                    };
                }
                0x90 | 0x98 | 0x9e => {
                    self.host_state = HostState::String {
                        saw_esc: false,
                        kind: StringKind::Other,
                    };
                }
                0x40..=0x7e | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c => {
                    self.host_state = HostState::Ground;
                }
                _ => {}
            },
            HostState::Osc { saw_esc } => {
                if saw_esc {
                    if byte == b'\\' {
                        self.host_state = HostState::Ground;
                    } else {
                        self.host_state = HostState::Escape;
                        self.advance_host(byte);
                    }
                } else if byte == 0x07 {
                    self.host_state = HostState::Ground;
                } else if byte == 0x1b {
                    self.host_state = HostState::Osc { saw_esc: true };
                }
            }
            HostState::String { saw_esc, kind } => {
                if saw_esc {
                    if byte == b'\\' {
                        self.host_state = HostState::Ground;
                    } else {
                        self.host_state = HostState::Escape;
                        self.advance_host(byte);
                    }
                } else if byte == 0x1b {
                    self.host_state = HostState::String {
                        saw_esc: true,
                        kind,
                    };
                }
            }
        }
    }

    fn flush_csi_prefix(
        &mut self,
        introducer: CsiIntroducer,
        zeros: u8,
        target: Option<u8>,
        trailing_semi: bool,
    ) {
        match introducer {
            CsiIntroducer::EscBracket => self.emit_slice(b"\x1b["),
            CsiIntroducer::EscC1 => self.emit_slice(b"\x1b\x9b"),
            CsiIntroducer::C1 => {
                if matches!(
                    self.host_state,
                    HostState::Csi | HostState::Escape | HostState::EscapeIntermediate
                ) {
                    self.emit_byte(0x9b);
                } else {
                    // In UTF-8 Ground (or after exiting a string), bare 0x9b is
                    // not a valid CSI introducer on UTF-8 hosts, so replay as
                    // 7-bit `ESC [`.
                    self.emit_slice(b"\x1b[");
                }
            }
        }
        for _ in 0..zeros {
            self.emit_byte(b'0');
        }
        if let Some(digit) = target {
            self.emit_byte(digit);
        }
        if trailing_semi {
            self.emit_byte(b';');
        }
    }

    /// Starts a live 7-bit sequence when a C1 control byte (`0x90`, `0x98`,
    /// `0x9b`, `0x9d`, `0x9e`, `0x9f`) aborts a pre-prime discard state while
    /// `host_state` is `Ground`.
    fn dispatch_c1_from_discard(&mut self, byte: u8) -> bool {
        match byte {
            0x9b => {
                self.state = State::InCsi {
                    introducer: CsiIntroducer::EscBracket,
                    zeros: 0,
                    target: None,
                    trailing_semi: false,
                };
                true
            }
            0x90 => {
                self.emit_slice(b"\x1bP");
                self.state = State::InDcs {
                    tmux_prefix: 0,
                    saw_esc: false,
                };
                true
            }
            0x98 => {
                self.emit_slice(b"\x1bX");
                self.state = State::InString { saw_esc: false };
                true
            }
            0x9e => {
                self.emit_slice(b"\x1b^");
                self.state = State::InString { saw_esc: false };
                true
            }
            0x9f => {
                let nonce = self.nonce.clone();
                self.state = State::InApc {
                    nonce,
                    data: Vec::new(),
                    saw_esc: false,
                };
                true
            }
            0x9d => {
                self.state = State::InOsc {
                    data: Vec::new(),
                    semi_pos: None,
                    saw_esc: false,
                };
                true
            }
            _ => false,
        }
    }

    fn byte(&mut self, byte: u8) {
        match &mut self.state {
            State::Ground => {
                if byte == 0x1b {
                    self.state = State::SawEsc;
                } else if byte == 0x9b
                    && matches!(
                        self.host_state,
                        HostState::Csi | HostState::Escape | HostState::EscapeIntermediate
                    )
                {
                    // Inside non-ground CSI/Escape states, 0x9b is an 8-bit CSI
                    // introducer in Ghostty (`parse_table.zig`), not UTF-8.
                    self.state = State::InCsi {
                        introducer: CsiIntroducer::C1,
                        zeros: 0,
                        target: None,
                        trailing_semi: false,
                    };
                } else {
                    self.emit_byte(byte);
                }
            }
            State::SawEsc => {
                if byte == b'_' {
                    let nonce = self.nonce.clone();
                    self.state = State::InApc {
                        nonce,
                        data: Vec::new(),
                        saw_esc: false,
                    };
                } else if byte == b']' {
                    self.state = State::InOsc {
                        data: Vec::new(),
                        semi_pos: None,
                        saw_esc: false,
                    };
                } else if byte == b'[' || byte == 0x9b {
                    self.state = State::InCsi {
                        introducer: if byte == 0x9b {
                            CsiIntroducer::EscC1
                        } else {
                            CsiIntroducer::EscBracket
                        },
                        zeros: 0,
                        target: None,
                        trailing_semi: false,
                    };
                } else if byte == b'P' || byte == 0x90 {
                    self.emit_byte(0x1b);
                    self.emit_byte(byte);
                    self.state = State::InDcs {
                        tmux_prefix: 0,
                        saw_esc: false,
                    };
                } else if matches!(byte, b'X' | b'^' | 0x98 | 0x9e | 0x9f) {
                    self.emit_byte(0x1b);
                    self.emit_byte(byte);
                    self.state = State::InString { saw_esc: false };
                } else if byte == 0x1b {
                    // In VT500, a second ESC aborts the first with no side
                    // effect; stay in SawEsc without emitting a dangling 0x1b.
                    self.cancel_host_if_needed();
                } else if is_c0_exec(byte) {
                    // C0 controls execute immediately without leaving Escape.
                    self.cancel_host_if_needed();
                    self.emit_byte(byte);
                } else if byte == 0x7f || byte >= 0xa0 {
                    // DEL and 0xa0..=0xff are ignored in Escape in Ghostty's
                    // `parse_table.zig` without leaving Escape.
                } else if byte == 0x18 || byte == 0x1a {
                    self.emit_cancel_after_buffered_esc(byte);
                    self.state = State::Ground;
                } else {
                    self.emit_byte(0x1b);
                    self.emit_byte(byte);
                    self.state = State::Ground;
                }
            }
            State::InApc {
                nonce,
                data,
                saw_esc,
            } => {
                if *saw_esc {
                    let bound_nonce = std::mem::take(nonce);
                    let body = std::mem::take(data);
                    if byte == b'\\' {
                        self.state = State::Ground;
                        self.message(&bound_nonce, &body);
                    } else {
                        // A non-ST ESC exits APC in VT500/Ghostty; flush the
                        // partial APC (leaving `HostState::String { kind: Apc }`)
                        // and re-dispatch from SawEsc.
                        self.emit_slice(b"\x1b_");
                        self.emit_slice(&body);
                        self.state = State::SawEsc;
                        self.byte(byte);
                    }
                } else if byte == 0x1b {
                    *saw_esc = true;
                } else if byte == 0x9b {
                    // Ghostty's `sos_pm_apc_string` exits on 0x9b into CSI.
                    let body = std::mem::take(data);
                    self.emit_slice(b"\x1b_");
                    self.emit_slice(&body);
                    self.state = State::InCsi {
                        introducer: CsiIntroducer::C1,
                        zeros: 0,
                        target: None,
                        trailing_semi: false,
                    };
                } else if byte == 0x18 || byte == 0x1a {
                    let body = std::mem::take(data);
                    self.emit_slice(b"\x1b_");
                    self.emit_slice(&body);
                    self.emit_byte(byte);
                    self.state = State::Ground;
                } else {
                    data.push(byte);
                    if data.len() >= MAX_REX_APC_BYTES || !matches_rex_apc_prefix(nonce, data) {
                        let body = std::mem::take(data);
                        self.emit_slice(b"\x1b_");
                        self.emit_slice(&body);
                        self.state = State::InString { saw_esc: false };
                    }
                }
            }
            State::InOsc {
                data,
                semi_pos,
                saw_esc,
            } => {
                if *saw_esc {
                    let body = std::mem::take(data);
                    let semi = semi_pos.expect("saw_esc is only set after matching title code");
                    if byte == b'\\' {
                        self.state = State::Ground;
                        self.osc_title(&body, semi, b"\x1b\\");
                    } else {
                        // In VT500/Ghostty, exiting OSC on ESC dispatches
                        // `osc_end` before inspecting the next byte. Emit the
                        // prefixed title terminated by ST so the title update
                        // is preserved cleanly even if the next sequence is
                        // stripped, then re-dispatch from SawEsc.
                        self.osc_title(&body, semi, b"\x1b\\");
                        self.state = State::SawEsc;
                        self.byte(byte);
                    }
                } else if semi_pos.is_none() {
                    if byte == b';' && !data.is_empty() {
                        *semi_pos = Some(data.len());
                        data.push(b';');
                    } else if matches!(byte, b'0' | b'2')
                        && data.last() != Some(&b'2')
                        && data.len() < 4096
                    {
                        // Accept zero-padded OSC 0/2 title codes (`00;`, `02;`,
                        // etc.) that terminals normalize to OSC 0 or OSC 2.
                        data.push(byte);
                    } else if byte == 0x1b {
                        self.cancel_host_if_needed();
                        self.state = State::SawEsc;
                    } else if byte == 0x18 || byte == 0x1a {
                        self.emit_cancel_after_buffered_esc(byte);
                        self.state = State::Ground;
                    } else {
                        let body = std::mem::take(data);
                        self.emit_slice(b"\x1b]");
                        self.emit_slice(&body);
                        self.emit_byte(byte);
                        self.state = State::Ground;
                    }
                } else if byte == 0x07 {
                    let body = std::mem::take(data);
                    let semi = semi_pos.unwrap();
                    self.state = State::Ground;
                    self.osc_title(&body, semi, b"\x07");
                } else if byte == 0x18 || byte == 0x1a {
                    // CAN/SUB aborts an OSC without dispatching a title; drop
                    // the buffered title so no host can apply an unprefixed
                    // fragment, preserving any prior host state exited by ESC.
                    data.clear();
                    self.emit_cancel_after_buffered_esc(byte);
                    self.state = State::Ground;
                } else if byte == 0x1b {
                    *saw_esc = true;
                } else {
                    data.push(byte);
                    if data.len() >= 4096 {
                        // The nonempty title has outgrown the lookahead used to
                        // preserve short cancelled sequences. Prefix it now, then
                        // pass the rest through (including a split UTF-8 scalar).
                        let body = std::mem::take(data);
                        let semi = semi_pos.unwrap();
                        self.emit_slice(b"\x1b]");
                        self.emit_slice(&body[..=semi]);
                        self.emit_slice(b"zrex: ");
                        self.emit_slice(&body[semi + 1..]);
                        self.state = State::Ground;
                    }
                }
            }
            State::InDcs {
                tmux_prefix,
                saw_esc,
            } => {
                let in_tmux = *tmux_prefix as usize == TMUX_DCS_PREFIX.len();
                if *saw_esc {
                    if byte == b'\\' {
                        self.emit_slice(b"\x1b\\");
                        self.state = State::Ground;
                    } else if in_tmux {
                        // In tmux's `dcs_escape`, every byte other than `\`
                        // returns to passthrough payload rather than exiting
                        // the DCS wrapper.
                        self.out.push(0x1b);
                        self.out.push(byte);
                        *saw_esc = false;
                    } else {
                        self.state = State::SawEsc;
                        self.byte(byte);
                    }
                } else if byte == 0x1b {
                    *saw_esc = true;
                } else if in_tmux {
                    // tmux treats CAN/SUB inside passthrough as inner payload,
                    // not as the end of the DCS wrapper.
                    self.out.push(byte);
                } else if byte == 0x18 || byte == 0x1a {
                    self.emit_byte(byte);
                    self.state = State::Ground;
                } else {
                    *tmux_prefix = advance_tmux_prefix(*tmux_prefix, byte);
                    self.emit_byte(byte);
                }
            }
            State::InString { saw_esc } => {
                if *saw_esc {
                    if byte == b'\\' {
                        self.emit_slice(b"\x1b\\");
                        self.state = State::Ground;
                    } else {
                        self.state = State::SawEsc;
                        self.byte(byte);
                    }
                } else if byte == 0x1b {
                    *saw_esc = true;
                } else if byte == 0x9b {
                    // Ghostty's `sos_pm_apc_string` exits on 0x9b into CSI.
                    self.state = State::InCsi {
                        introducer: CsiIntroducer::C1,
                        zeros: 0,
                        target: None,
                        trailing_semi: false,
                    };
                } else if byte == 0x18 || byte == 0x1a {
                    self.emit_byte(byte);
                    self.state = State::Ground;
                } else {
                    self.emit_byte(byte);
                }
            }
            State::DiscardString {
                is_dcs,
                tmux_prefix,
                saw_esc,
            } => {
                let dcs = *is_dcs;
                let in_tmux = dcs && *tmux_prefix as usize == TMUX_DCS_PREFIX.len();
                if *saw_esc {
                    if byte == b'\\' {
                        self.state = State::Ground;
                    } else if in_tmux {
                        *saw_esc = false;
                    } else {
                        self.state = State::SawEsc;
                        self.byte(byte);
                    }
                } else if byte == 0x1b {
                    *saw_esc = true;
                } else if !in_tmux {
                    if dcs {
                        if byte == 0x18 || byte == 0x1a {
                            self.state = State::Ground;
                        } else {
                            *tmux_prefix = advance_tmux_prefix(*tmux_prefix, byte);
                        }
                    } else if byte == 0x18 || byte == 0x1a || byte == 0x9c {
                        self.state = State::Ground;
                    } else {
                        let _ = self.dispatch_c1_from_discard(byte);
                    }
                }
            }
            State::DiscardOsc { saw_esc } => {
                if *saw_esc {
                    if byte == b'\\' {
                        self.state = State::Ground;
                    } else {
                        self.state = State::SawEsc;
                        self.byte(byte);
                    }
                } else if byte == 0x07 || byte == 0x18 || byte == 0x1a {
                    self.state = State::Ground;
                } else if byte == 0x1b {
                    *saw_esc = true;
                }
            }
            State::DiscardCsi => {
                if byte == 0x1b {
                    self.state = State::SawEsc;
                } else if !self.dispatch_c1_from_discard(byte)
                    && matches!(
                        byte,
                        0x18 | 0x1a | 0x40..=0x7e | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c
                    )
                {
                    self.state = State::Ground;
                }
            }
            State::DiscardEsc => {
                if byte == 0x1b {
                    self.state = State::SawEsc;
                } else if !self.dispatch_c1_from_discard(byte) {
                    match byte {
                        b'[' => self.state = State::DiscardCsi,
                        b']' => self.state = State::DiscardOsc { saw_esc: false },
                        b'P' => {
                            self.state = State::DiscardString {
                                is_dcs: true,
                                tmux_prefix: 0,
                                saw_esc: false,
                            };
                        }
                        b'X' | b'^' | b'_' => {
                            self.state = State::DiscardString {
                                is_dcs: false,
                                tmux_prefix: u8::MAX,
                                saw_esc: false,
                            };
                        }
                        0x20..=0x2f => self.state = State::DiscardEscIntermediate,
                        0x18
                        | 0x1a
                        | 0x30..=0x7e
                        | 0x80..=0x8f
                        | 0x91..=0x97
                        | 0x99
                        | 0x9a
                        | 0x9c => {
                            self.state = State::Ground;
                        }
                        _ => {}
                    }
                }
            }
            State::DiscardEscIntermediate => {
                if byte == 0x1b {
                    self.state = State::SawEsc;
                } else if !self.dispatch_c1_from_discard(byte)
                    && matches!(
                        byte,
                        0x18 | 0x1a | 0x30..=0x7e | 0x80..=0x8f | 0x91..=0x97 | 0x99 | 0x9a | 0x9c
                    )
                {
                    self.state = State::Ground;
                }
            }
            State::DiscardUtf8(remaining) => {
                if (0x80..=0xbf).contains(&byte) {
                    *remaining -= 1;
                    if *remaining == 0 {
                        self.state = State::Ground;
                    }
                } else {
                    self.state = State::Ground;
                    self.byte(byte);
                }
            }
            State::InCsi {
                introducer,
                zeros,
                target,
                trailing_semi,
            } => {
                let intro = *introducer;
                let zeros_val = *zeros;
                let target_val = *target;
                let semi_val = *trailing_semi;
                if target_val.is_some() && byte == b'n' {
                    // Server-side `libghostty-vt` answers primary DSR status
                    // (`5n`/`5;n`) and cursor-position (`6n`/`6;n`) queries, so
                    // drop them before they reach the host terminal and elicit
                    // duplicate replies on stdin.
                    self.cancel_host_if_needed();
                    self.state = State::Ground;
                } else if target_val.is_none() && byte == b'0' {
                    *zeros = zeros_val.saturating_add(1);
                } else if target_val.is_none() && matches!(byte, b'5' | b'6') {
                    *target = Some(byte);
                } else if target_val.is_some() && !semi_val && byte == b';' {
                    *trailing_semi = true;
                } else if is_c0_exec(byte) {
                    // In VT500, C0 controls execute immediately without leaving
                    // CSI state.
                    self.cancel_host_if_needed();
                    self.emit_byte(byte);
                } else if byte == 0x7f || byte >= 0xa0 {
                    // DEL and 0xa0..=0xff are ignored in CSI state (matching
                    // Ghostty's `parse_table.zig`).
                } else if byte == 0x1b {
                    // ESC aborts the buffered CSI prefix with no side effect;
                    // drop it instead of flushing an unterminated introducer.
                    self.cancel_host_if_needed();
                    self.state = State::SawEsc;
                } else if byte == 0x9b {
                    // 8-bit CSI starts a fresh CSI sequence in Ghostty.
                    self.cancel_host_if_needed();
                    self.state = State::InCsi {
                        introducer: CsiIntroducer::C1,
                        zeros: 0,
                        target: None,
                        trailing_semi: false,
                    };
                } else {
                    self.flush_csi_prefix(intro, zeros_val, target_val, semi_val);
                    self.emit_byte(byte);
                    self.state = State::Ground;
                }
            }
        }
    }

    fn message(&mut self, nonce: &str, body: &[u8]) {
        if let Some(rest) = body.strip_prefix(b"rex1;")
            && let Some(rest) = rest.strip_prefix(nonce.as_bytes())
            && rest.starts_with(b";")
        {
            self.cancel_host_if_needed();
            return;
        }
        // Another application's APC: pass it on untouched.
        self.emit_slice(b"\x1b_");
        self.emit_slice(body);
        self.emit_slice(b"\x1b\\");
    }

    fn osc_title(&mut self, body: &[u8], semi: usize, terminator: &[u8]) {
        let code = body[semi - 1];
        let title = String::from_utf8_lossy(&body[semi + 1..]);
        let formatted = format_osc_title(code, &title, terminator);
        self.emit_slice(&formatted);
    }
}

fn advance_tmux_prefix(matched: u8, byte: u8) -> u8 {
    let idx = matched as usize;
    if idx == 0 {
        if is_c0_exec(byte) || byte >= 0x7f {
            return 0;
        }
        return if byte == TMUX_DCS_PREFIX[0] {
            1
        } else {
            u8::MAX
        };
    }
    if idx < TMUX_DCS_PREFIX.len() {
        return if byte == TMUX_DCS_PREFIX[idx] {
            matched + 1
        } else {
            u8::MAX
        };
    }
    matched
}

fn is_c0_exec(byte: u8) -> bool {
    matches!(byte, 0x00..=0x17 | 0x19 | 0x1c..=0x1f)
}

fn next_utf8_pending(pending: u8, byte: u8) -> u8 {
    match byte {
        0x00..=0x7f => 0,
        0x80..=0xbf => pending.saturating_sub(1),
        0xc2..=0xdf => 1,
        0xe0..=0xef => 2,
        0xf0..=0xf4 => 3,
        _ => 0,
    }
}

fn matches_rex_apc_prefix(nonce: &str, data: &[u8]) -> bool {
    const PREFIX: &[u8] = b"rex1;";
    if data.len() <= PREFIX.len() {
        return PREFIX.starts_with(data);
    }
    let Some(rest) = data.strip_prefix(PREFIX) else {
        return false;
    };
    let nonce = nonce.as_bytes();
    if rest.len() <= nonce.len() {
        return nonce.starts_with(rest);
    }
    rest.strip_prefix(nonce)
        .is_some_and(|after| after.starts_with(b";"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_matching_rex_apc_and_preserves_terminal_bytes() {
        let mut filter = Filter::new(42);
        let input = b"hello \x1b_rex1;42;{\"type\":\"resize\",\"cols\":80,\"rows\":24}\x1b\\world";
        let out = filter.push(input);
        assert_eq!(out, b"hello world");
    }

    #[test]
    fn handles_split_chunks_spoofed_nonce_and_foreign_apc() {
        let mut filter = Filter::new(99);
        let chunks: &[&[u8]] = &[
            b"a\x1b[31mred\x1b_rex1;",
            b"99;{\"type\":\"child_exited\"}\x1b\\",
            b"\x1b_rex1;0;{\"type\":\"spoof\"}\x1b\\",
            b"\x1b_other;pay\x1bload\x1b\\z",
        ];
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&filter.push(chunk));
        }
        assert_eq!(
            out,
            b"a\x1b[31mred\x1b_rex1;0;{\"type\":\"spoof\"}\x1b\\\x1b_other;pay\x1bload\x1b\\z"
        );
    }

    #[test]
    fn measures_terminal_snapshot_length() {
        assert_eq!(snapshot_len(b"GHOST").unwrap(), None);
        assert!(snapshot_len(b"NOTASNAP00").is_err());

        let mut buf = Vec::from(&b"GHOSTSNP\x01\x00"[..]);
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(b"abcd");
        assert_eq!(snapshot_len(&buf).unwrap(), None);

        buf.extend_from_slice(&6u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        let expected = buf.len();
        buf.extend_from_slice(b"live stream");
        assert_eq!(snapshot_len(&buf).unwrap(), Some(expected));
    }

    #[test]
    fn prefixes_osc_window_titles_and_preserves_other_osc_sequences() {
        let mut filter = Filter::new(7);
        let chunks: &[&[u8]] = &[
            b"a\x1b]0;vim",
            b" src/main.rs\x07b",
            b"\x1b]2;\x1b\\c",
            b"\x1b]00;pad0\x07\x1b]02;pad2\x1b\\",
            b"\x1b]52;c;YWJj\x07d",
            b"\x1b]22;other\x07e",
        ];
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend_from_slice(&filter.push(chunk));
        }
        assert_eq!(
            out,
            b"a\x1b]0;zrex: vim src/main.rs\x07b\x1b]2;zrex\x1b\\c\x1b]0;zrex: pad0\x07\x1b]2;zrex: pad2\x1b\\\x1b]52;c;YWJj\x07d\x1b]22;other\x07e"
        );
    }

    #[test]
    fn streams_long_titles_without_losing_prefix_or_splitting_utf8() {
        for (code, terminator) in [("0", "\x07"), ("2", "\x1b\\")] {
            let title = format!("{}界tail", "a".repeat(4093));
            let mut filter = Filter::new(1);
            let input = format!("\x1b]{code};{title}{terminator}after");
            let out: Vec<_> = input
                .as_bytes()
                .chunks(31)
                .flat_map(|chunk| filter.push(chunk))
                .collect();
            assert_eq!(
                out,
                format!("\x1b]{code};zrex: {title}{terminator}after").as_bytes()
            );
        }
    }

    #[test]
    fn aborts_unterminated_osc_on_escape_and_cancel_without_swallowing_rex_apc() {
        let mut filter = Filter::new(7);
        let input = concat!(
            "\x1b]0;unterminated\x1b_rex1;7;{\"type\":\"resize\"}\x1b\\plain",
            "\x1b]0;stale\x1b]2;fresh\x07",
            "\x1b]0;csi\x1b[31mred",
            "\x1b]0;escbel\x1b\x07",
            "\x1b]0;canceled\x18after",
            "\x1b]\x1b_rex1;7;{\"type\":\"ping\"}\x1b\\ok",
            "\x1b]0\x1b]2;after-short\x07",
        )
        .as_bytes();
        assert_eq!(
            filter.push(input),
            concat!(
                "\x1b]0;zrex: unterminated\x1b\\plain",
                "\x1b]0;zrex: stale\x1b\\\x1b]2;zrex: fresh\x07",
                "\x1b]0;zrex: csi\x1b\\\x1b[31mred",
                "\x1b]0;zrex: escbel\x1b\\\x07",
                "\x18after",
                "ok",
                "\x1b]2;zrex: after-short\x07",
            )
            .as_bytes()
        );
    }

    #[test]
    fn strips_primary_dsr_queries_including_trailing_semi_zero_padding_and_c0_or_del() {
        let long_zero_dsr = format!("\x1b[{}6n", "0".repeat(300));
        let long_zero_semi = format!("\x1b[{}5;n", "0".repeat(255));
        let mut input = Vec::new();
        input.extend_from_slice(
            concat!(
                "before",
                "\x1b[6n",
                "\x1b[5n",
                "\x1b[6;n",
                "\x1b[5;n",
                "\x1b[06n",
                "\x1b[06;n",
                "\x1b[6\x07n",
                "\x1b[6;\x07n",
                "\x1b[6\x7fn",
                "\x1b\x07[6n",
            )
            .as_bytes(),
        );
        input.extend_from_slice(b"\x1b\x9b6n\x1b\x9b5;n\x1b[6\xa0n\x1b[\xc3\xa96n\x1b[6;\xa0n");
        input.extend_from_slice(long_zero_dsr.as_bytes());
        input.extend_from_slice(long_zero_semi.as_bytes());
        input.extend_from_slice(b"after");
        for chunk_size in [1, 2, 3, 5, input.len()] {
            let mut filter = Filter::new(7);
            let out: Vec<_> = input
                .chunks(chunk_size)
                .flat_map(|chunk| filter.push(chunk))
                .collect();
            assert_eq!(out, b"before\x07\x07\x07after", "chunk size {chunk_size}");
        }
    }

    #[test]
    fn preserves_non_primary_dsr_csi_and_tmux_dcs_passthrough() {
        let mut input = Vec::new();
        input.extend_from_slice(
            concat!(
                "\x1b[31mred\x1b[0m",
                "\x1b[5mblink\x1b[6 q",
                "\x1b[6;3H",
                "\x1b[6;0n\x1b[6;;n\x1b[6:0n\x1b[6 n",
                "\x1b[?6n\x1b[?5n",
                "\x1b[?6h\x1b[?6l\x1b[?25h",
                "\x1b[0n\x1b[n\x1b[?n\x1b[50n",
                "\x1b[00000000m",
                "\x1bPtmux;\x1b\x1b[6n\x1b\\",
                "\x1bP\x00tmux;\x1b\x1b[6n\x1b\\",
                "\x1bP\x07tmux;\x1b\x1b[6n\x1b\\",
                "\x1bPtmux;\x1b\x1b]0;inner\x07\x1b\\",
                "\x1bPtmux;\x1b\x1b]52;c;YWJj\x1b\x1b\\\x1b\\\x1b[6n",
                "\x1bPtmux;\x18\x1b\x1b[31m\x1b\\",
                "\x1bPtmux;\x1a\x1b\x1b[6n\x1b\\",
                "\x1bPtmux;\x1b\x1b\x1b\x1b[6n\x1b\\",
                "\x1bXignored sos\x1b\\",
                "\x1b^ignored pm\x1b\\",
                "\x1b[6\x07m",
            )
            .as_bytes(),
        );
        input.extend_from_slice(b"\x1bP\xa0tmux;\x1b\x1b[6n\x1b\\");
        input.extend_from_slice(b"\x1b\x9b31mblue\x1b[3\x9b31mred\xc3\x9b6n");
        input.extend_from_slice(b"done");

        let mut expected = Vec::new();
        expected.extend_from_slice(
            concat!(
                "\x1b[31mred\x1b[0m",
                "\x1b[5mblink\x1b[6 q",
                "\x1b[6;3H",
                "\x1b[6;0n\x1b[6;;n\x1b[6:0n\x1b[6 n",
                "\x1b[?6n\x1b[?5n",
                "\x1b[?6h\x1b[?6l\x1b[?25h",
                "\x1b[0n\x1b[n\x1b[?n\x1b[50n",
                "\x1b[00000000m",
                "\x1bPtmux;\x1b\x1b[6n\x1b\\",
                "\x1bP\x00tmux;\x1b\x1b[6n\x1b\\",
                "\x1bP\x07tmux;\x1b\x1b[6n\x1b\\",
                "\x1bPtmux;\x1b\x1b]0;inner\x07\x1b\\",
                "\x1bPtmux;\x1b\x1b]52;c;YWJj\x1b\x1b\\\x1b\\",
                "\x1bPtmux;\x18\x1b\x1b[31m\x1b\\",
                "\x1bPtmux;\x1a\x1b\x1b[6n\x1b\\",
                "\x1bPtmux;\x1b\x1b\x1b\x1b[6n\x1b\\",
                "\x1bXignored sos\x1b\\",
                "\x1b^ignored pm\x1b\\",
                "\x07\x1b[6m",
            )
            .as_bytes(),
        );
        expected.extend_from_slice(b"\x1bP\xa0tmux;\x1b\x1b[6n\x1b\\");
        expected.extend_from_slice(b"\x1b\x9b31mblue\x1b[3\x9b31mred\xc3\x9b6n");
        expected.extend_from_slice(b"done");

        for chunk_size in [1, 2, 4, input.len()] {
            let mut filter = Filter::new(7);
            let out: Vec<_> = input
                .chunks(chunk_size)
                .flat_map(|chunk| filter.push(chunk))
                .collect();
            assert_eq!(out, expected, "chunk size {chunk_size}");
        }

        // Long zero runs replay with bounded memory (saturated to u8::MAX).
        let mut filter = Filter::new(7);
        let huge_sgr = format!("\x1b[{}m", "0".repeat(1000));
        let replayed = filter.push(huge_sgr.as_bytes());
        assert_eq!(replayed, format!("\x1b[{}m", "0".repeat(255)).as_bytes());
    }

    #[test]
    fn cancels_aborted_prefixes_and_preserves_osc_exit_and_utf8_boundaries() {
        let cases: &[(&[u8], &[u8])] = &[
            // Buffered CSI/ESC/short-OSC prefixes dropped cleanly on aborting ESC.
            (b"\x1b[6\x1b[6ndone", b"done"),
            (b"\x1b[6\x1b[6nn", b"n"),
            (b"\x1b[6\x1b_rex1;7;{\"type\":\"ping\"}\x1b\\done", b"done"),
            (b"\x1b]\x1b[6ndone", b"done"),
            (b"\x1b]0\x1b[6ndone", b"done"),
            (b"\x1b\x1b[6nc", b"c"),
            (b"\x1b\x1b[6n[6n", b"[6n"),
            // OSC exited by ESC preserves `osc_end` via ST before stripping, CAN/SUB, or continuing.
            (b"\x1b]2;title\x1b[31m", b"\x1b]2;zrex: title\x1b\\\x1b[31m"),
            (
                b"\x1b]0;aborted\x1b[6ndone",
                b"\x1b]0;zrex: aborted\x1b\\done",
            ),
            (b"\x1b]52;c;YWJj\x1b[6ndone", b"\x1b]52;c;YWJj\x1b\\done"),
            (b"\x1b]52;c;YWJj\x1b[6\x07n", b"\x1b]52;c;YWJj\x1b\\\x07"),
            (
                b"\x1b]52;c;YWJj\x1b\x18done",
                b"\x1b]52;c;YWJj\x1b\\\x18done",
            ),
            (
                b"\x1b]52;c;YWJj\x1b]0;title\x18done",
                b"\x1b]52;c;YWJj\x1b\\\x18done",
            ),
            // Active tmux passthrough stays in payload across any `ESC` + non-`\`
            // (matching tmux's `dcs_escape`), until the outer `ST` (`ESC \`).
            (
                b"\x1bPtmux;foo\x1b[6nbar\x1b\\",
                b"\x1bPtmux;foo\x1b[6nbar\x1b\\",
            ),
            (
                b"\x1bPtmux;foo\x1b\x18bar\x1b\\",
                b"\x1bPtmux;foo\x1b\x18bar\x1b\\",
            ),
            // NUL after `t` breaks tmux's literal `tmux;` payload match, so it is a plain DCS.
            (b"\x1bPt\x00mux;\x1b\x1b[6nbar", b"\x1bPt\x00mux;\x18bar"),
            // Foreign APC exited by ESC or 0x9b preserves Ghostty's `apc_end` dispatch via ST.
            (
                b"\x1b_Ga=T,f=24;AAAA\x1b[6ndone",
                b"\x1b_Ga=T,f=24;AAAA\x1b\\done",
            ),
            (b"\x1b_x\x1b[6n\x1b\\", b"\x1b_x\x1b\\\x1b\\"),
            (b"\x1b_x\x9b6ndone", b"\x1b_x\x1b\\done"),
            (b"\x1b_rex\x9b6ndone", b"\x1b_rex\x1b\\done"),
            (b"\x1b_x\x9b31mred", b"\x1b_x\x1b[31mred"),
            (b"\x1b_x\x18\x1b[6ndone", b"\x1b_x\x18done"),
            // 8-bit CSI `0x9b` inside non-ground CSI / EscapeIntermediate strips DSR cleanly,
            // and replays as 7-bit `ESC [` whenever host_state returned to Ground.
            (b"\x1b[3\x9b6ndone", b"\x1b[3\x18done"),
            (b"\x1b(\x9b6ndone", b"\x1b(\x18done"),
            (b"\x1b[6\x9b6ndone", b"done"),
            (b"\x1b[6\x9b31mred", b"\x1b[31mred"),
            (b"\x1b[6\x9b3\x9b6ndone", b"\x1b[3\x18done"),
            (b"\x1b[3\x9b\x0731mred", b"\x1b[3\x18\x07\x1b[31mred"),
            // Already-emitted non-OSC/non-APC/non-tmux prefixes explicitly cancelled with CAN (0x18).
            (b"\x1b[3\x1b[6n1mX", b"\x1b[3\x181mX"),
            (
                b"\x1b[3\x1b_rex1;7;{\"type\":\"ping\"}\x1b\\1mX",
                b"\x1b[3\x181mX",
            ),
            (b"\x1b(\x1b[6nB", b"\x1b(\x18B"),
            (
                b"\x1bPfoo\x1b_rex1;7;{\"type\":\"ping\"}\x1b\\bar",
                b"\x1bPfoo\x18bar",
            ),
            (b"\x1bPfoo\x1b[6nbar", b"\x1bPfoo\x18bar"),
            (b"\x1bPfoo\x1b\x1b[6nbar", b"\x1bPfoo\x18bar"),
            (b"\x1bXfoo\x1b[6nbar", b"\x1bXfoo\x18bar"),
            (b"\x1b^foo\x1b[6nbar", b"\x1b^foo\x18bar"),
            // Ghostty ignores 0xa0..=0xff in Escape without leaving Escape, so no dangling ESC.
            (b"\x1b\xc3\xa9\x1b[6nc", b"c"),
            // Partial UTF-8 sequences in Ground are interrupted with CAN instead of fusing.
            (b"\xc3\x1b[6n\xa9", b"\xc3\x18\xa9"),
            (b"\xe2\x82\x1b[6n\xac", b"\xe2\x82\x18\xac"),
            // Complete UTF-8, charset, and non-title OSC do not emit spurious CAN.
            (b"\xc3\xa9\x1b[6n!", b"\xc3\xa9!"),
            (b"\x1b(B\x1b[6ndone", b"\x1b(Bdone"),
            (
                b"\x1b]52;c;YWJj\x1b\\\x1b[6ndone",
                b"\x1b]52;c;YWJj\x1b\\done",
            ),
        ];
        for &(input, expected) in cases {
            for chunk_size in [1, 2, 5, input.len()] {
                let mut filter = Filter::new(7);
                let out: Vec<_> = input
                    .chunks(chunk_size)
                    .flat_map(|chunk| filter.push(chunk))
                    .collect();
                assert_eq!(out, expected, "input={input:?} chunk={chunk_size}");
            }
        }
    }

    #[test]
    fn set_nonce_and_reset_host_state_preserve_expected_boundaries() {
        let mut filter = Filter::new(7);
        assert!(filter.push(b"\x1b[6").is_empty());
        filter.set_nonce(99);
        assert_eq!(
            filter.push(b";3H\x1b_rex1;99;{\"type\":\"resize\"}\x1b\\ok"),
            b"\x1b[6;3Hok"
        );

        // Rotating the nonce mid-APC keeps the already-started APC bound to its
        // original nonce while applying the new nonce to subsequent APCs.
        let mut filter = Filter::new(42);
        assert!(filter.push(b"\x1b_rex1;42;").is_empty());
        filter.set_nonce(99);
        assert_eq!(
            filter.push(b"{\"type\":\"old\"}\x1b\\\x1b_rex1;99;{\"type\":\"new\"}\x1b\\ok"),
            b"ok"
        );

        // Discarding pre-prime output swallows trailing bytes across all split
        // sequence types (foreign APC, partial/active tmux DCS, OSC, CSI,
        // Escape, EscapeIntermediate, partial UTF-8, 8-bit C1 string, and
        // ST-split OSC/string), and replays C1 aborts using 7-bit introducers.
        let discard_cases: &[(&[u8], &[u8], &[u8])] = &[
            (b"\x1b_foreign;", b"payload\x1b\\after", b"after"),
            (b"\x1b_x", b"\x9cHello", b"Hello"),
            (b"\x1b_x", b"\x9b31mHello", b"\x1b[31mHello"),
            (b"\x1bPtmux;\x1b", b"\x1b[6n\x1b\\after", b"after"),
            (b"\x1bPtmux;foo\x1b", b"[6nbar\x1b\\after", b"after"),
            (b"\x1bPtm", b"ux;\x1b\x1b[31mred\x1b\\after", b"after"),
            (b"\x1bPtm", b"ux;\x18inner\x1b\\after", b"after"),
            (b"\x1b]52;c;discarded", b"tail\x07\x1b[6nok", b"ok"),
            (b"\x1b]52;c;YWJj\x1b", b"\\Hello", b"Hello"),
            (b"\x1b]0;discarded", b";more\x07ok", b"ok"),
            (b"\x1b[38;5;19", b"6mHello", b"Hello"),
            (b"\x1b[3", b"\x9b31mred", b"\x1b[31mred"),
            (
                b"\x1b[3",
                b"\x90payload\x1b\\Hello",
                b"\x1bPpayload\x1b\\Hello",
            ),
            (
                b"\x1b[3",
                b"\x9d0;title\x07Hello",
                b"\x1b]0;zrex: title\x07Hello",
            ),
            (b"\x1b[6", b";3HHello", b"Hello"),
            (b"\x1b(", b"BHello", b"Hello"),
            (b"\x1b(", b"\x9b31mred", b"\x1b[31mred"),
            (b"\x1b", b"[2Jok", b"ok"),
            (b"\xe2\x82", b"\xacok", b"ok"),
            (b"\x1b\x90payload", b"tail\x1b\\after", b"after"),
        ];
        for &(pre_prime, post_prime, expected) in discard_cases {
            let mut filter = Filter::new(7);
            let _ = filter.push(pre_prime);
            filter.reset_host_state();
            assert_eq!(
                filter.push(post_prime),
                expected,
                "pre={pre_prime:?} post={post_prime:?}"
            );
        }

        // `host_is_ground` detects pending UTF-8 and unfinished escape state.
        let mut filter = Filter::new(7);
        assert!(filter.host_is_ground());
        let _ = filter.push(b"\xc3");
        assert!(!filter.host_is_ground());
        let _ = filter.push(b"\xa9");
        assert!(filter.host_is_ground());
        let _ = filter.push(b"\x1b[3");
        assert!(!filter.host_is_ground());
        let _ = filter.push(b"1m");
        assert!(filter.host_is_ground());
    }

    #[test]
    fn snapshot_len_handles_u32_max_record_without_overflow() {
        let mut buf = Vec::from(&b"GHOSTSNP\x01\x00"[..]);
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&u32::MAX.to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        // Must return Ok(None) cleanly (or overflow error on 32-bit), never panic.
        if let Ok(val) = snapshot_len(&buf) {
            assert_eq!(val, None);
        }
    }

    #[test]
    fn push_into_matches_single_byte_processing() {
        let sample = b"plain ASCII text \x1b[31mred\x1b[0m \xc3\xa9\x18\x1a\x1b]0;title\x07\x1b_rex1;42;{\"ok\":true}\x1b\\\x1b_other;abc\x1b\\tail\x1b[6nmore";
        let mut bulk = Filter::new(42);
        let mut bulk_out = b"prefix:".to_vec();
        bulk.push_into(sample, &mut bulk_out);

        let mut single = Filter::new(42);
        let mut single_out = b"prefix:".to_vec();
        for &b in sample {
            single_out.extend_from_slice(&single.push(&[b]));
        }

        assert_eq!(bulk_out, single_out);
        assert_eq!(bulk.host_is_ground(), single.host_is_ground());
    }
}
