# zrex

A lightweight command-line client for a [Rex](https://www.superlogical.com/rex/docs) server.

`zrex` attaches your terminal to one block of a Rex session in the pass-through style of [`zmx`](https://zmx.sh): no local tab bar, no split borders, no alternate-screen hijacking, and no client-side terminal re-rendering. Rex keeps your sessions, windows, layouts, and blocks running on the server; `zrex` rehydrates the block's scrollback and screen on attach and streams raw VT input and output directly through your terminal.

## Features

- **Session management**: List, create, attach to, and destroy sessions by label, full ID, or 4+ character ID suffix.
- **Attach picker**: Fuzzy-search existing sessions, windows, and splits across saved Rex servers, switch to an attention-sorted **Agents** view (`Ctrl-G`), create new sessions (`Ctrl-N`) and windows (`Ctrl-T`), and rename (`Ctrl-R`) or kill (`Ctrl-K`) sessions, windows, or blocks on the fly.
- **Window and split selection**: List windows and split panes (`1.1`, `1.2`, ...), attach to any window or split with `--window` (`-w`) and `--block` (`-b`), or create new windows on demand without changing the active window shown in Rex.app.
- **Direct terminal pass-through**: Runs in your terminal's normal screen buffer so native scrollback, native mouse text selection, clickable URLs, Kitty graphics, and OSC escape sequences work directly without an intermediate renderer (OSC 0/2 window titles are prefixed with `zrex:` while attached and restored on detach).
- **Full state rehydration**: Restores scrollback history, cursor state, colors, and terminal modes from the server on attach, and resets terminal modes cleanly on detach.
- **Automatic reconnection**: Reconnects when the network drops and resumes the terminal stream from the last received byte.
- **Port and socket forwarding**: Forward TCP ports, Unix sockets, and SSH agents with `zrex forward` (`zrex fwd`), open remote web servers in your local browser, or manage forwards interactively with `Ctrl-F` in `zrex pick`.

## Requirements

- Rust (`cargo`). A Nix flake (`nix develop`) is also available.
- A Rex server reachable over HTTP, HTTPS, a Unix socket, or SSH (`ssh://`).

## Build

```sh
cargo build --release
```

## Usage

```sh
# Fuzzy-pick an existing session, window, or split (`zrex p` is short for `zrex pick`)
zrex pick

# List sessions, windows, split blocks, and terminal titles
zrex -S https://server.example ls

# Attach to a session (creates it if no session matches)
zrex -S https://server.example a work

# Attach to a specific window by number or label
zrex -S https://server.example a work --window 2
zrex -S https://server.example a work --window build

# Attach to a specific split block inside a window
zrex -S https://server.example a work --window 1.2
zrex -S https://server.example a work --window 1 --block 2
zrex -S https://server.example a work --block 2

# Create a new window with a server-chosen label and attach to it
zrex -S https://server.example a work -w -

# Destroy a session
zrex -S https://server.example kill work
```

### Server Address

The server is read from `--server` (`-S`), then `REX_SERVER`. It may be a saved server name from `~/.config/zrex/config.toml` (or `$XDG_CONFIG_HOME/zrex/config.toml`), `local` for the local Rex server, an HTTP(S) URL, a Unix socket address such as `unix:///Users/you/Library/Application%20Support/rex/server.sock`, or an SSH address such as `ssh://alice@build.example.com` or `ssh://alice@build.example.com:2222/run/rex/server.sock`. Without either, `zrex` uses a local Rex server's Unix socket when one is running, and otherwise defaults to `http://127.0.0.1:7297`. An address without a port uses the scheme's default port: 80 for HTTP, 443 for HTTPS (for `ssh://`, omitting the port lets your `ssh` config choose).

When an `ssh://` address omits `/SOCKET`, `zrex` discovers the remote Rex server's Unix socket over SSH (checking `rex` in `PATH`, `~/.local/bin`, and `Rex.app`, auto-starting a personal server unless `REX_AUTOSTART=0` is set, and falling back to standard socket paths) and forwards it through a managed local Unix socket using your system `ssh` keys, agent, and `~/.ssh/config`.

```sh
# Use a saved server alias from config.toml with any command
zrex -S office ls
zrex -S office a work
zrex -S office pick
zrex -S office kill work

# Target only the local server. The name `local` is reserved (case-insensitive);
# use another alias for a saved server.
zrex -S local ls
```

To reach a Rex server on another machine over Tailscale, use the HTTPS address that `rex server status` reports (for example `https://my-mac.tail1234.ts.net`). The Tailscale node serves HTTPS on port 443, so a bare IP with no port falls back to HTTP on port 80 and is refused.

### Attach Picker

Run `zrex pick` (or `zrex p`), type to filter, and use the arrow keys (or `Tab`/`Shift-Tab`) and Enter to attach in the same terminal. The top row is a tab bar: the **windows** tab (the default) lists every window, and the **agents** tab lists only panes reporting OSC 7501 program status or running a known coding agent process, sorted by attention priority (`blocked`, `error`, `working`, `done`, `idle`, then statusless agents). Press the left and right arrows, or `Ctrl-G`, to switch tabs. Press `Ctrl-V` to toggle between the default `compact` layout and the host-and-session `tree` layout (with right-aligned status and details); set `picker_layout = "tree"` in `~/.config/zrex/config.toml` or `ZREX_PICKER_LAYOUT=tree` to start in tree layout by default. The picker draws the tab bar, a bordered filter box, a bordered list titled after the selected tab, and key hints in the footer that drop whole hints rather than clip one; creating, renaming, or killing opens a dialog over the list. Detaching (`Ctrl-\`) from a session attached via the picker returns you to the picker—staying on the agents tab if you attached from it—with a refreshed view, and pressing `Ctrl-\` in the picker quits back to your shell—so a double `Ctrl-\` detaches all the way out. Press `Ctrl-N` to create a new session (optionally choosing a server and name, or pressing Enter for the default), `Ctrl-T` to create a new window in a session (defaulting to the highlighted target's session), `Ctrl-R` to rename: choose the session, window, or block from the tree of scopes (with `Tab`/arrows or `s`/`w`/`b`) and press `Enter`, then type the new name in the box that follows (`Ctrl-U` clears it back to the server default and `Esc` steps back to the tree), or `Ctrl-K` to kill a session, window, or block (the same tree of scopes, with `Tab`/arrows or `s`/`w`/`b` to choose one and `Enter`/`y` to confirm). Both dialogs draw their scopes as a tree, whatever layout the list behind them uses. Renames and kills update the picker in place so you can keep working without leaving it. Press `Ctrl-F` to open the Forwards view for the highlighted session and terminal, where you can inspect active forwards and detected listening ports, forward (`Enter`) or open (`o`) a port in your browser, start a custom `-L`/`-R` spec (`n`), toggle SSH agent forwarding (`a`), or close a forward (`d`/`Ctrl-K`). Forwards started in the picker stay active while you attach to panes and close when you exit the picker. `Ctrl-U` clears the current input, `Esc` backs out of a prompt (or the agents and forwards views) or quits the picker, and `Ctrl-C` or `Ctrl-\` quits immediately from any prompt.

Use `Alt/Option-←` and `Alt/Option-→` to move by word. `Ctrl-←`/`Ctrl-→` and `Alt-B`/`Alt-F` also work, depending on what your terminal sends. `Home`/`End` or `Ctrl-A`/`Ctrl-E` go to the start or end of the query.

Each row shows the server, session, window/split index, foreground process (and any custom window or split label), plus the terminal title and OSC 7501 program status when Rex has them. You can search the displayed text, for example `blocked`, `zsh`, or `zrex 22`. If a pane reports multiple statuses, the picker shows the one that most needs attention. Metadata is fetched when the picker opens and refreshed silently in the background every 3 seconds while idle.

To search multiple servers, save their names and addresses in `~/.config/zrex/config.toml` (or `$XDG_CONFIG_HOME/zrex/config.toml`):

```toml
[servers]
office = "https://office.example.com"
lab = "ssh://alice@lab.example.com"
```

Each choice shows its server name. `zrex pick` (or `zrex p`) opens immediately and queries saved servers alongside a running local server (or `REX_SERVER`, if set) in parallel, displaying each server's sessions as it connects and showing a notification in the status banner if a server times out or cannot be reached. If no local server is running, it is silently skipped when saved servers are configured, and `zrex pick` exits with an error when no local or saved server is available. Use `zrex -S SERVER pick` (or `zrex -S SERVER p`, with a saved server name, `local`, or a URL) to search just one server.

`zrex ls` (without `--server` or `REX_SERVER`) likewise lists sessions from any running local server and saved servers in `config.toml`, silently skipping an absent local server when saved servers are configured and exiting with an error when no local or saved server is available.

### Selecting Sessions, Windows, and Blocks

- **`SESSION`**: Matches a session label, full ID, or the last 4+ characters of an ID. On `attach` (`a`), if no session matches, `zrex` creates a new session with that label. If omitted, `zrex` attaches to the first session on the server.
- **`--window` (`-w`)**: Selects a window by its 1-based number from `zrex ls`, its `window.block` index (such as `1.2`), its label, or `-` for a new window with a default Rex label. Passing a label that no window has creates a new window with that label and one shell block.
- **`--block` (`-b`)**: Selects a block within the target (or active) window by its 1-based number, label, full ID, or 4+ character ID suffix.

`ls` prints each window's label and, beside it, the live terminal title its focused block reports (falling back to the foreground process name when no live title is set).

### Port and Socket Forwarding

Use `zrex forward` (or `zrex fwd`) to forward TCP ports, Unix sockets, and your local SSH agent over the Rex connection.

```sh
# Forward local port 8080 to localhost:3000 on the remote server (-L)
zrex -S office fwd new -L 8080:localhost:3000

# Expose local port 5173 on remote port 9000 (-R) and combine multiple specs
zrex -S office fwd new -s work -L 8080:localhost:3000 -R 9000:localhost:5173

# Forward a remote port, URL, or terminal block's listening port and open it locally
zrex -S office fwd open 3000
zrex -S office fwd open http://localhost:3000/dashboard --url-only

# Expose a local port or URL on the remote server
zrex -S office fwd share 5173

# Forward the local SSH agent ($SSH_AUTH_SOCK or --agent PATH) to a remote session
zrex -S office fwd ssh-agent -s work

# List active forwards across servers (or filter by server/session)
zrex fwd ls
zrex -S office fwd ls -s work --json

# Close forwards by short 6-character ID, --orphaned, or --all
zrex -S office fwd close a1b2c3
zrex -S office fwd close --orphaned
```

### Shell Completion

`zrex completion` prints a script that completes saved server names for `--server` (`-S`), `forward` (`fwd`) subcommands and flags, session labels (including `-s`/`--session`), window numbers and labels, block numbers and labels, and live forward IDs for `zrex forward close`.

```sh
# zsh (after compinit, in ~/.zshrc)
source <(zrex completion zsh)

# bash (in ~/.bashrc)
source <(zrex completion bash)

# fish
zrex completion fish | source
```

You can also install the completion file directly with `--install` (or `--install --dir DIR` to choose a target directory):

```sh
# Installs to ~/.local/share/bash-completion/completions/zrex (or $XDG_DATA_HOME)
zrex completion bash --install

# Installs to ~/.config/fish/completions/zrex.fish (or $XDG_CONFIG_HOME)
zrex completion fish --install

# Installs to ~/.local/share/zsh/site-functions/_zrex (or $XDG_DATA_HOME);
# prints the fpath + compinit snippet if that directory is not already in $fpath.
zrex completion zsh --install
```

## Controls While Attached

| Input | Action |
| --- | --- |
| `Ctrl-\` | Detach and leave the session running (returns to the picker if launched from it; press `Ctrl-\` again to quit to your shell) |
| `Alt-Ctrl-\` | Forward a literal `Ctrl-\` to the remote block (for detaching a nested `zrex` session) |

You can change or disable the detach key with `--detach-key` (`-d`), `ZREX_DETACH_KEY`, or `detach_key` in `~/.config/zrex/config.toml` (e.g. `ctrl-]`, `ctrl-^`, or `none`). When customized, `Alt` with that key forwards the literal control byte to the remote block, and detaching from a nested `zrex` can also be done by re-attaching the outer session with `--detach-key ctrl-]` or `--detach-key none`.

All other input—including keys, bracketed paste, Kitty keyboard sequences, and mouse events when requested by a running program—is passed directly to the remote block. Scrollback, search, and text selection are handled natively by your host terminal.

To switch to another window or split block, detach with `Ctrl-\` to pick another target (or re-attach directly with `--window` or `--block`).

## Documentation

See [`docs/architecture.md`](docs/architecture.md) for codebase structure, Rex protocol details, and the stream rehydration architecture.
