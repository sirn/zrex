# Architecture and Implementation Notes

`zrex` connects a local terminal to a single block on a [Rex](https://www.superlogical.com/rex/docs) server using a [`zmx`](https://zmx.sh/architecture)-style pass-through architecture. The Rex server maintains sessions, windows, layouts, blocks, and server-side `libghostty-vt` terminal state; `zrex` primes the local terminal from the server's VT formatter on attach and then passes raw terminal bytes between `stdin`/`stdout` and the remote block.

## Code Layout

| File | Role |
| --- | --- |
| `src/main.rs` | Entrypoint, top-level command dispatch, and `kill` command |
| `src/cli.rs` | CLI argument parsing (`ls`, `p`/`pick`, `a`/`attach`, `forward`/`fwd`, `kill`, `completion`, `__complete`) and `USAGE` text |
| `src/list.rs` | Single- and multi-server session/window/split listing (`zrex ls`) with terminal titles |
| `src/completion.rs` | Shell completion installer (`bash`, `zsh`, `fish`) and dynamic `__complete` candidate generator |
| `src/config.rs` | Saved-server config (`config.toml`), detach key, picker layout, `allow_remote_open` (`ZREX_ALLOW_REMOTE_OPEN`), and server alias resolution shared across CLI commands, `zrex ls`, and the picker |
| `src/fs_util.rs` | Private (`0o700`) directory creation and atomic temp-file-and-rename file writes with explicit file modes |
| `src/discovery.rs` | Shared streaming parallel local + saved server discovery (`DiscoveryStream`, `fan_out`), address deduplication, and deadline handling used by `zrex ls` and the picker |
| `src/text.rs` | One-line control-character sanitization, display-width truncation, percent-decoding, and home-path shortening helpers shared across CLI, config, session, app, and picker |
| `src/picker/mod.rs` | `zrex pick` (`zrex p`) entrypoint, server loading, `DiscoveryPool` connection reuse/backoff, pipelined per-server discovery queries, attach execution, and saved-forward state (`PickerForwards`) |
| `src/picker/runtime.rs` | Picker loop: turns event-driven terminal input, forward state notifications, timers, and finished work into messages, paints changes, runs non-blocking/interruptible effects (discovery task, background restore, attach handoff, manage and forwards actions), and arms the 3-second silent refresh deadline that the model keeps in `App::refresh_at` |
| `src/picker/app.rs` | Picker model (`App`), `Msg` and `Effect` types, `update`, `prepare` (keeps the painted scroll origins and matches, and whether the open dialog fits), and text input editing |
| `src/picker/app/discovery.rs` | Discovery messages: numbered passes (epochs), merge of per-server results, and which effects supersede or rerun a pass |
| `src/picker/app/forwards.rs` | Forwards messages: opens the tab and sets the busy text before the runtime acts, then applies the results |
| `src/picker/app/keys.rs` | Key messages: what each key does in each mode and which effect it asks for |
| `src/picker/app/manage.rs` | Rename and kill in the model: busy text, result, and the dialog cursor when the listed servers change |
| `src/picker/listing.rs` | `Listing::of(&App, Rect)`: frame layout, status line, fuzzy matches, tree rows or the hint that replaces them, scroll origins, dialog rows and choices, and forwards tab rows |
| `src/picker/model.rs` | Picker domain models (`Target`, `SessionChoice`, `ManageTarget`, `ProgramStatus`) and target assembly |
| `src/picker/style.rs` | Compact and tree row styling (`Vec<StyledSpan>` per row), right-aligned column layout, and display-width truncation |
| `src/picker/manage.rs` | Rename and kill RPC execution (`ManageOp`, `run_manage_op`) and the new listing of the changed server |
| `src/picker/tree.rs` | Tree-layout line builders (`Target`, `Session`, `Manage`) |
| `src/picker/screen.rs` | Alternate screen and `ratatui::Terminal` ownership for one picker visit (`Screen`), raw-mode guard (`RawModeGuard`), and Unix `poll(2)` stdin waiter (`StdinWaiter`) + `SIGWINCH` handling |
| `src/picker/view/` | Draws `App` and its `Listing` without changing them: frame and `windows`/`agents` tab bar (`view/mod.rs`), list rows (`attach.rs`, `forwards.rs`), centred dialogs (`dialog.rs`), and span-to-`Line` conversion (`rows.rs`) |
| `src/picker/theme.rs` | Semantic styles per `StyleRole` from the eight ANSI palette colors, honoring `NO_COLOR` |
| `src/picker/keys.rs` | Quit and detach key predicates and the queued quit-key drain after a return from attach |
| `src/picker/forwards.rs` | Interactive `Ctrl-F` forwards view model (`ForwardsView`), key/action handling (`ForwardsAction`), and live forward/listening-port fetching |
| `src/forward/mod.rs` | `zrex forward` (`fwd`) subcommand dispatch (`new`, `open`, `share`, `ssh-agent`, `ls`, `close`), multi-server listing, and table/JSON/quiet formatting |
| `src/forward/spec.rs` | SSH-style `-L`/`-R` TCP and Unix socket spec parsing, `open`/`share` target parsing, and URL host/port rewriting |
| `src/forward/tunnel.rs` | `com.superlogical.tunnel` block lifecycle, `ForwardManager` (per-`(server, session)` `Control` pooling), private atomic Unix socket binding, TCP/Unix listener and dialer loops, reconnect backoff, and `list_server_forwards` |
| `src/forward/store.rs` | `$XDG_STATE_HOME/zrex/forwards.json` persistence and single-instance `forwards.lock` file locking for `zrex pick` |
| `src/forward/browser.rs` | Cross-platform local browser launcher (`$BROWSER`, `open`/`xdg-open`) for `zrex forward open`, picker `o`, and a `client_perform_requested` URL from another client's `rex open` |
| `src/app/mod.rs` | Attach lifecycle: interruptible pre-attach connect, bootstrap, block ownership, sizing, VT stream priming, live pass-through loop, events, and detach-interruptible reconnection |
| `src/app/replies.rs` | Host terminal theme representation, query batching, escape-sequence reply parser (`Replies`), and DA1 detection |
| `src/app/keys.rs` | Detach-key and Alt-passthrough sequence parsing (legacy, Kitty CSI-u, xterm `modifyOtherKeys`) |
| `src/app/terminal.rs` | Raw-mode `Screen`, `InputReader`, `poll(2)` FFI, and bounded theme-probe / post-reset drain loops |
| `src/app/rpc.rs` | In-flight control RPC tracking, VT formatting, clipboard handling, and `/api/data` ticket helpers |
| `src/session.rs` | Session lookup/creation, `session.view` queries, terminal title/process/program-status RPCs, and session/window/block mutation helpers |
| `src/rex/mod.rs` | `BlockRef` addressing, shared timeouts, WebSocket stream type, frame helpers, and `#[cfg(test)]` test support |
| `src/rex/transport/mod.rs` | `Transport` trait, `ServerAddress` parsing/dispatch, shared retry loop, and WebSocket upgrade helper |
| `src/rex/transport/http.rs` | HTTP(S)/WS(S) URL normalization and TCP dialing |
| `src/rex/transport/unix.rs` | `unix://` socket path decoding, local Rex socket discovery, and Unix socket dialing |
| `src/rex/transport/ssh.rs` | `ssh://[USER@]HOST[:PORT][/SOCKET]` parsing, remote Rex socket discovery, managed OpenSSH tunnel pool, and exit cleanup |
| `src/rex/proto.rs` | Control connection JSON messages, `ApiError` classification, responses, and event envelope unwrapping |
| `src/rex/control.rs` | Multiplexed `/api/control` client with background reader/writer tasks and bounded RPC timeouts |
| `src/rex/data.rs` | `/api/data` terminal stream client (`rex.data.terminal.v1`), binary handshake (`HELLO`/`WELCOME`), and `RESUME` support |
| `src/rex/bytes.rs` | `/api/data` raw byte-stream client (`rex.data.bytes.v1`), binary handshake, and bidirectional `relay_io` for tunnel connections |
| `src/rex/stream.rs` | `GHOSTSNP` snapshot framing, in-band Rex APC message extraction, server-answered DSR query suppression, and `zrex:` OSC 0/2 window-title prefixing |

## Picker Loop

The picker keeps its facts in one model, `App`. The runtime turns terminal input, timers, and finished work into `Msg` values. `App::update` applies each message and asks for I/O with `Effect` values. The runtime runs the effects in order and sends their results back as messages.

`update` is the only code that applies a message to the model, and it does no I/O. After startup, two writes occur outside it. `App::prepare` stores the scroll origins and matches of the painted frame, and whether the open dialog fits in it. The runtime arms the refresh deadline `App::refresh_at`, clears it when a pass starts, and clears the busy text before an attach. `update` also clears the deadline when a pass is due or ends, and the runtime waits for the deadline that the model holds.

`Listing::of` is the only code that derives a frame from the model and the terminal size. The view draws that `Listing`, and later keys read what `prepare` stored from it. Key handling and `Listing::of` also share `manage_choices`, so a dialog acts on the choices that it shows.

Each discovery pass has a number, `discovery_epoch`. `update` drops the messages of an older pass.

## Protocol Overview

Every Rex server serves its own protocol and schema documentation:

```sh
curl https://server.example/llms.txt      # protocol guide
curl https://server.example/api/help      # method reference and JSON schemas
```

A client uses two WebSockets, over TCP/TLS, a Unix socket, or an SSH-forwarded Unix socket (`ssh://`):

1. **Control (`/api/control`, subprotocol `rex.control.v1`)**:
   Carries JSON messages (`hello`, `welcome`, `request`, `response`, and `event`). All RPC method calls and server/session events travel over this connection.
2. **Data (`/api/data`, subprotocols `rex.data.terminal.v1` and `rex.data.bytes.v1`)**:
   Opened using a one-time 16-byte ticket from `data.connect` (for terminal streams) or a tunnel connection event (for `rex.data.bytes.v1` tunnel streams). Uses a binary handshake:
   - Client sends a 17-byte `HELLO` (`0x01` + 16-byte ticket) or a 25-byte `RESUME` (`0x02` + 16-byte token + 8-byte little-endian byte offset).
   - Server replies with a 32-byte `WELCOME` (`0x81`, 16-byte reconnect token, 3 zero bytes, 4-byte expiry, and 8-byte channel nonce) or a `REJECT` (`0x82` + reason byte).
   - `rex.data.terminal.v1` streams a single terminal block's output; `rex.data.bytes.v1` carries raw bidirectional byte streams for `com.superlogical.tunnel` connections.

## Pass-Through I/O and Rehydration

Rather than entering the alternate screen or re-rendering cells through a second client-side terminal emulator, `zrex` keeps the host terminal in its normal buffer with raw mode enabled:

1. **Initial VT Rehydration (`Attached::prime`)**:
   Every new `/api/data` stream begins with a binary `GHOSTSNP` (version 1) snapshot header. `rex::stream::snapshot_len` scans chunk headers until tag `6` (`FINISH`) marks the end of the binary snapshot, then `Attached::prime` calls `com.superlogical.terminal.format` (`format: "vt"`, `trim: false`, and all `extra_*` state flags) to fetch the block's scrollback, screen, cursor state, and modes as standard VT escape sequences and writes them to `stdout`.
2. **Live Output Pass-Through (`Attached::feed`)**:
   Subsequent `/api/data` chunks pass through `rex::stream::Filter` and are written directly to `stdout` (any bytes trailing the `GHOSTSNP` snapshot in the initial chunk are fed through `Filter` and discarded before `prime()`, with `Filter::reset_host_state` switching any split pre-prime sequence or multi-byte UTF-8 character into a discard state so its remainder does not leak as raw screen text). `Filter` performs three targeted transforms: (a) it strips in-band Rex APC control sequences (`ESC _ rex1;<NONCE>;<JSON> ESC \`) whose `<NONCE>` matches the 64-bit channel nonce from the data connection's `WELCOME` frame (passing foreign APC, SOS, and PM strings through untouched and aborting cleanly on non-ST `ESC`, `0x9b`, or `CAN`/`SUB`), (b) it strips server-answered primary DSR status and cursor-position queries (`CSI 5 n`, `CSI 6 n`, including `5;n`/`6;n`, arbitrary leading-zero runs, 8-bit `0x9b` CSI forms in non-ground states, and C0/`DEL`/`0xa0..=0xff`-interleaved forms) so the host terminal does not emit duplicate `CSI 0 n` or `CSI <row>;<col> R` replies onto `stdin` (filtering CPR replies on `stdin` instead would collide with modified `F3` keys `CSI 1 ; <mod> R`; non-matching forms rejected by `libghostty-vt` such as `6;0n`, `6;;n`, `6:0n`, `6 n`, private `CSI ? 5 n`/`CSI ? 6 n`, and `ESC P tmux; ... ESC \` passthrough payloads are passed through untouched, with non-DSR leading-zero runs normalized to at most 255 zeros on replay to bound memory), and (c) it prefixes OSC 0 and OSC 2 window-title sequences (including zero-padded codes like `OSC 00;` / `OSC 02;`) with `zrex: ` (or `zrex` when empty) via `format_osc_title` so the host terminal identifies the attached pane (passing all other OSC sequences—such as OSC 52 clipboard and OSC 8 hyperlinks—through untouched). When stripping a Rex APC or DSR query that followed an unfinished sequence already emitted to `stdout`, `Filter` preserves VT500/Ghostty semantics by terminating an open OSC or foreign APC with `ST` (`ESC \`), and cancelling other incomplete escape/CSI/string or partial UTF-8 state with `CAN` (`0x18`). Across a successful `/api/data` `RESUME`, `Filter::set_nonce` updates the channel nonce for subsequent APCs while preserving buffered parser state and any in-flight APC's original nonce, and reconnect title writes are skipped while `stdout` is mid-sequence or mid-UTF-8 (`Filter::host_is_ground`).
3. **Raw Input Forwarding (`Attached::burst`)**:
   `stdin` bytes are read directly and scanned for the configured detach key (default `Ctrl-\`: `0x1c`, Kitty CSI-u `\x1b[92;5u`, or xterm `modifyOtherKeys` `\x1b[27;5;92~`; configurable via `--detach-key` / `-d`, `ZREX_DETACH_KEY`, or `detach_key` in `config.toml`, including `none`), even when batched with preceding input bytes in the same read. `Alt` + the detach key (legacy `\x1b<ctrl>`, Kitty CSI-u mod 7, or xterm `modifyOtherKeys` mod 7) forwards the literal control byte to the remote block so nested `zrex` sessions can be detached. Two categories of `stdin` bytes are intercepted locally instead of forwarded: (a) detach / `Alt`-pass-through sequences, and (b) host terminal query replies (`split_replies` / `Replies`), specifically `OSC 4/10/11/12` color replies, DA1/DA2 (`CSI ?/> ... c`), DECRPM (`CSI ? ... $ y`), Kitty keyboard query replies (`CSI ? ... u`), and DECSET 2031 color-scheme reports (`CSI ? 997 ; ... n`). Ambiguous bare openers (`Esc`, `Alt+[`, `Alt+]`) right after a reply burst are held briefly (`50ms`) before forwarding as typing, while definite partial host replies are held longer (`2s`) so delayed continuations still reassemble and are dropped rather than injected into the remote PTY on stall or detach. All other input bytes—including UTF-8 text, escape sequences, bracketed paste, Kitty keyboard reports, and mouse reports requested by programs running inside the block—are forwarded via `com.superlogical.terminal.write`. Because Rex runs block methods concurrently rather than in arrival order, `zrex` keeps at most one `com.superlogical.terminal.write` request in flight at a time (bounded by `CALL_TIME` so a stalled server triggers recovery) and coalesces any input arriving while it is in flight into the next write, ensuring escape sequences and bracketed-paste delimiters (`\x1b[200~` … `\x1b[201~`) always reach the remote PTY in strict order without blocking output; on detach, any in-flight or queued writes (including bytes typed before a batched detach key) are drained under a short deadline before `session.detach`.
4. **Mode Cleanup on Detach (`Screen::enter` / `Screen::leave_and_drain`)**:
   On attach, `Screen::enter` clears leftover host color overrides (`OSC 104/110/111/112`) and pushes the host window title onto the terminal title stack (`CSI 22 ; 0 t`) before probing theme colors. When detaching or exiting, `Screen::leave_and_drain` emits CAN (`0x18`) to abort any partial sequence, resets terminal modes that a remote program may have enabled while attached (synchronized output, Kitty keyboard stack `<99u`/`=0u` and `modifyOtherKeys` both before and after leaving the alternate screen `?1049l`/`?1047l`/`?47l` because terminals like `foot`, Kitty, and Ghostty keep per-screen keyboard stacks, mouse tracking including SGR-Pixels `?1016l`, focus reporting, bracketed paste, color-scheme reporting, in-band resize `?2048l`, cursor keys, origin/wrap/insert modes, scroll region, custom palette/default colors `OSC 104/110/111/112`, saved window title pop `CSI 23 ; 0 t`, cursor visibility, and SGR attributes), and—when the host terminal has answered queries—sends a DSR status barrier (`CSI 5 n`) and drains stdin in raw mode until `CSI 0 n` arrives (bounded by short deadlines) so delayed SSH replies cannot leak into the parent shell or picker; standalone attaches (`TerminalMode::RestoreOnLeave`) then disable raw mode, while picker-launched attaches (`TerminalMode::KeepRawOnLeave`) keep raw mode enabled across the return-to-picker handoff until `picker::screen::RawModeGuard` drops on exit so a second detach key cannot trigger cooked-mode `SIGQUIT`.

## Host Theme Bridge

Programs in a block ask the server, not the host terminal, for colors and status: the server's `libghostty-vt` answers `OSC 4`, `OSC 10`/`11`/`12`, DA1, `CSI ? 996 n`, and primary DSR (`CSI 5 n`, `CSI 6 n`) from the block's own state, answering the color queries once a theme exists. `zrex` keeps that theme equal to the host terminal's:

1. **Attach probe (`Screen::probe_theme`)**: `theme_query_batches` asks the host for its default foreground, background, and cursor colors and all 256 palette entries using ST-terminated (`ESC \`) OSC queries split into 64-color batches, each terminated by a DA1 (`CSI c`) sentinel. Waiting for each batch's DA1 (under `100ms` idle / `500ms` total deadlines) keeps in-flight replies under 2 KiB—well below a 4 KiB kernel PTY buffer. Batch 0 also enables `WATCH_SCHEME` before its DA1 sentinel so any immediate `CSI ? 997 ; n` report is drained during the probe.
2. **Scheme reports (`WATCH_SCHEME`)**: `CSI ? 2031 h` makes the host report light and dark switches. A `CSI ? 997 ; n` report marks the theme dirty, and `Attached::refresh_theme` re-runs the same DA1-paced `theme_query_batches` probe and forwards the new theme to `com.superlogical.terminal.set_theme`; the server then tells programs that subscribed to scheme reports.
3. **Ownership**: a block takes its size and colors from its owner, and the server gives it to the client that claimed it most recently. `zrex` claims with `session.own_block` (`mode: "take"`) when the user attaches or types in the block, and then applies its size and theme. It never claims in response to `block_owner_changed`, so two clients cannot trade a block forever; while another client owns it, `zrex` holds its size and theme for the next claim. A reconnect claims only when no other client owns the block. Every path that changes the size or the colors (attach, resize, scheme change, claim, ownership gained) publishes through one rule, which pushes only while this client holds the block.

## Protocol Details and Quirks

### Event Envelopes and Scope
- Session events arrive nested inside a `session_event` envelope:
  ```json
  {
    "type": "event",
    "payload": {
      "type": "session_event",
      "payload": {
        "session_id": "session:...",
        "event": {
          "type": "block_closed",
          "payload": { "block_id": "block:..." }
        }
      }
    }
  }
  ```
  Server-level events (such as `session_destroyed`) arrive with their fields directly under `payload.payload`. `rex::proto::unwrap_event` normalizes both into `(event_name, body)` with `session_id` attached.
- `session.bootstrap` with `event_scope: "session"` omits `block_event`, which prevents bell and OSC 52 clipboard events from arriving. `zrex` always bootstraps with `event_scope: "all"`.

### Requests That Name This Client
- `client_perform_requested` asks this client to perform one of its actions for another client's `client.perform`, such as `rex open` sending a URL. The request names a client, not a session: the server passes `session_id` on unchecked, and the requester need not be attached to it. `Attached::event` answers these before its session filter, and `answer_perform` replies with `client.reply` (`result: null` on success, `refused` when disabled or when the URL does not open, `rate_limited` when bursts exceed the limit, `bad_request` without a url, `not_supported` for any other action) so the caller fails fast instead of waiting out its timeout (10 seconds by default). Remote `client.url.open` restricts schemes to `http`, `https`, and `mailto`, rate-limits bursts, and can be disabled via `allow_remote_open = false` in `config.toml` or `ZREX_ALLOW_REMOTE_OPEN=0`.
- A Rex terminal sets `BROWSER=rex-open`, which would send an opened URL back to a Rex server. `build_browser_commands` skips `rex`, `rex-open` and `zrex` entries, and every launched opener runs with `BROWSER` removed so a fallback inside `xdg-open` cannot loop either.

### Windows, Splits, and Block Ownership
- No RPC attaches to a window directly. A client attaches to a session, and `session.view` returns the session's windows, their labels, their `focused_block_id` / `zoomed_block_id`, and their layers' `blocks`.
- A block streams regardless of which window is active in the session. `--window` and `--block` resolve the target block from `session.view` without calling `session.focus_window`. Because `active_window_id` is shared across the session, calling `session.focus_window` would switch the active tab for every other attached client (including Rex.app).
- Mutating window or block state (such as `session.new_window` or `session.own_block`) fails with `conflict` (HTTP 409) until the control connection is attached to the session via `session.attach` or `session.bootstrap`.
- To size a block to the local terminal, the client must first claim ownership with `session.own_block` (`mode: "take"`) before calling `com.superlogical.terminal.resize`.

### Port and Socket Forwarding (`com.superlogical.tunnel`)
- Forwards are detached session blocks created with `session.new_block` using creator `com.superlogical.tunnel` in two flavors: `com.superlogical.tunnel.dial` (`-L`, client listens locally and server dials the target) and `com.superlogical.tunnel.listen` (`-R` and `ssh-agent`, server listens remotely and client dials the local target or SSH agent socket).
- `ForwardManager` pools one `/api/control` connection per `(server, session)` and bounds concurrent byte-stream relays.
- Each forwarded connection opens a `/api/data` WebSocket with subprotocol `rex.data.bytes.v1` (`src/rex/bytes.rs`) and relays raw bytes bidirectionally between the local TCP/Unix stream and the remote tunnel endpoint (`relay_io`).
- `zrex forward ls`, `zrex forward close`, `zrex pick` (`Ctrl-F`), and `__complete` discover active, away, and orphaned forwards by querying `session.list_blocks`, `session.list_clients`, and `com.superlogical.tunnel.info` (`tunnel::list_server_forwards`).
- `zrex forward open <BLOCK>` and the picker's `Ctrl-F` view query `com.superlogical.terminal.ports` to list listening TCP ports inside a terminal block, gracefully falling back on older servers that do not expose the method.
