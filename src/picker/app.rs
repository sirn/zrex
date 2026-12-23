//! The picker's model: `App` holds what the picker knows, `Msg` is what can
//! happen to it, and `Effect` is what it asks its caller to do in return.

mod discovery;
mod forwards;
mod keys;
mod manage;

pub(super) use discovery::ServerDiscoveryEvent;

use std::collections::HashSet;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use fuzzy_matcher::skim::SkimMatcherV2;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthChar;

use super::ServerDiscovery;
use super::forwards::{ForwardsAction, ForwardsView};
use super::listing::{self, Listing};
use super::manage::ManageOp;
use super::model::{ManageScope, ManageTarget, SessionChoice, Target, TargetKey};
use crate::config::{DetachKey, PickerLayout, Server};
use crate::forward::tunnel::ForwardEntry;
use crate::session::ListeningPort;
use crate::text::{clean_one_line, cleans_to};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Feedback {
    pub(super) text: String,
    pub(super) is_error: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FocusTarget {
    pub(super) server_name: String,
    pub(super) session_id: String,
    pub(super) block_id: String,
}

/// Everything that can happen to the model.
pub(super) enum Msg {
    /// The picker opened: the first pass starts.
    Start {
        has_configured_sources: bool,
    },
    Key(KeyEvent),
    Resize(Rect),
    Tick,
    RefreshDue,
    Discovery(DiscoveryMsg),
    Forwards(ForwardsMsg),
    Attached(AttachOutcome),
    ManageDone(ManageResult),
    ForwardDone(ForwardOutcome),
}

/// What `update` asks its caller to do, since the model does no I/O itself.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    /// Starts a discovery pass. The model keeps whether it is silent.
    Discover,
    RestoreForwards {
        server: Server,
        live: HashSet<String>,
    },
    Attach(AttachSelection),
    Manage(ManageOp),
    OpenForwards(ForwardsTarget),
    Forward(ForwardsAction),
    /// The first pass had no server to try.
    NoServer,
    Quit,
}

/// One discovery pass, named by `epoch` so that results from a superseded pass
/// are dropped. `pending` names the servers that have not answered yet.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DiscoveryMsg {
    Started {
        epoch: u64,
        pending: Vec<String>,
    },
    Server {
        epoch: u64,
        event: ServerDiscoveryEvent,
        pending: Vec<String>,
    },
    Finished {
        epoch: u64,
    },
}

impl DiscoveryMsg {
    fn epoch(&self) -> u64 {
        match self {
            Self::Started { epoch, .. } | Self::Server { epoch, .. } | Self::Finished { epoch } => {
                *epoch
            }
        }
    }
}

/// What a finished rename or kill changed.
pub(super) struct ManageResult {
    pub(super) feedback: Feedback,
    /// The server, by index, as it was listed again after the change.
    pub(super) refreshed: Option<(usize, ServerDiscovery)>,
}

pub(super) enum ForwardsMsg {
    /// What the idle clock found in the tunnels this picker runs.
    Pruned {
        active: usize,
        closed: Vec<String>,
    },
    Restored {
        feedback: Feedback,
    },
}

/// What the forwards dialog lists, as it was last fetched.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ForwardsList {
    pub(super) entries: Vec<ForwardEntry>,
    pub(super) ports: Vec<ListeningPort>,
    pub(super) error: Option<String>,
}

/// What a finished forwards action changed.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ForwardOutcome {
    /// `None` when the new list speaks for itself.
    pub(super) feedback: Option<Feedback>,
    /// `None` when the action did not fetch the dialog's lists again.
    pub(super) loaded: Option<ForwardsList>,
    pub(super) closed: Vec<String>,
    pub(super) active: usize,
}

/// How an attached block gave the terminal back to the picker. Quitting from
/// one ends the loop instead, so it is not an outcome the model sees.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum AttachOutcome {
    Return {
        focus: Option<FocusTarget>,
        feedback: Option<Feedback>,
    },
}

impl AttachOutcome {
    pub(super) fn with_feedback(text: String, is_error: bool) -> Self {
        Self::Return {
            focus: None,
            feedback: Some(Feedback { text, is_error }),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AttachSelection {
    Existing(usize),
    NewSession {
        server_index: usize,
        label: Option<String>,
    },
    NewWindow {
        session_index: usize,
        label: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ForwardsTarget {
    pub(super) server_index: usize,
    pub(super) session_id: String,
    pub(super) session_label: String,
    pub(super) block_id: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum EditOutcome {
    Changed,
    Moved,
    Unhandled,
}

#[derive(Default)]
pub(super) struct TextInput {
    chars: Vec<char>,
    cursor: usize,
}

impl TextInput {
    fn from_text(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let cursor = chars.len();
        Self { chars, cursor }
    }

    pub(super) fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub(super) fn trimmed_non_empty(&self) -> Option<String> {
        let text = self.text();
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub(super) fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> EditOutcome {
        match (code, modifiers) {
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                if self.chars.is_empty() {
                    return EditOutcome::Moved;
                }
                self.chars.clear();
                self.cursor = 0;
                EditOutcome::Changed
            }
            (KeyCode::Backspace, _) if self.cursor > 0 => {
                self.cursor -= 1;
                self.chars.remove(self.cursor);
                EditOutcome::Changed
            }
            (KeyCode::Delete, _) if self.cursor < self.chars.len() => {
                self.chars.remove(self.cursor);
                EditOutcome::Changed
            }
            (KeyCode::Left, KeyModifiers::ALT | KeyModifiers::CONTROL)
            | (KeyCode::Char('b'), KeyModifiers::ALT) => {
                self.cursor = word_left(&self.chars, self.cursor);
                EditOutcome::Moved
            }
            (KeyCode::Right, KeyModifiers::ALT | KeyModifiers::CONTROL)
            | (KeyCode::Char('f'), KeyModifiers::ALT) => {
                self.cursor = word_right(&self.chars, self.cursor);
                EditOutcome::Moved
            }
            (KeyCode::Home, _) | (KeyCode::Char('a'), KeyModifiers::CONTROL) => {
                self.cursor = 0;
                EditOutcome::Moved
            }
            (KeyCode::End, _) | (KeyCode::Char('e'), KeyModifiers::CONTROL) => {
                self.cursor = self.chars.len();
                EditOutcome::Moved
            }
            (KeyCode::Left, _) => {
                self.cursor = self.cursor.saturating_sub(1);
                EditOutcome::Moved
            }
            (KeyCode::Right, _) => {
                self.cursor = (self.cursor + 1).min(self.chars.len());
                EditOutcome::Moved
            }
            (KeyCode::Char(ch), mods)
                if !ch.is_control() && mods.difference(KeyModifiers::SHIFT).is_empty() =>
            {
                self.chars.insert(self.cursor, ch);
                self.cursor += 1;
                EditOutcome::Changed
            }
            _ => EditOutcome::Unhandled,
        }
    }

    pub(super) fn visible(&self, max_width: usize) -> (String, usize) {
        let mut start = self.cursor;
        let mut offset = 0;
        while start > 0 {
            let next = offset + self.chars[start - 1].width().unwrap_or(0);
            if next > max_width {
                break;
            }
            offset = next;
            start -= 1;
        }
        let mut remaining = max_width;
        let displayed: String = self.chars[start..]
            .iter()
            .copied()
            .take_while(|ch| {
                let width = ch.width().unwrap_or(0);
                if width > remaining {
                    return false;
                }
                remaining -= width;
                true
            })
            .collect();
        (displayed, offset)
    }
}

pub(super) struct ManageChoice {
    pub(super) target: ManageTarget,
    pub(super) server_name: String,
    pub(super) display: String,
    pub(super) leaf_label: String,
    pub(super) detail: String,
    pub(super) initial_label: String,
}

/// The row a rename or kill dialog was opened on. The dialog derives its
/// choices from it for every frame, so they follow discovery.
pub(super) struct ManageAnchor {
    pub(super) server_index: usize,
    pub(super) session_id: String,
    /// `None` when no window was listed.
    pub(super) window_id: Option<String>,
    pub(super) block_id: Option<String>,
}

/// The row a dialog is on. Every dialog that acts on a listed row uses it, so
/// that none acts on a row the user did not pick.
#[derive(Clone, Copy)]
pub(super) struct ListCursor {
    pub(super) index: usize,
    /// Names what went away when the row did and the cursor moved by itself.
    /// The new one can be a wider scope or another server that the user never
    /// aimed at, so the confirm key needs one more press first.
    pub(super) confirm_again: Option<&'static str>,
}

impl ListCursor {
    fn new(index: usize) -> Self {
        Self {
            index,
            confirm_again: None,
        }
    }

    /// Puts the cursor on a row that the user picked.
    fn select(&mut self, index: usize) {
        *self = Self::new(index);
    }

    /// The cursor of a dialog that opens from this one, on the row at `index`.
    /// That row derives from this one, so it is no more the user's pick.
    fn carry_to(self, index: usize) -> Self {
        Self {
            index,
            confirm_again: self.confirm_again,
        }
    }

    /// Follows the row to where it is `found` after the list changed to `len`
    /// rows, or moves to the nearest one left. `noun` names the row if it went away.
    fn follow(&mut self, found: Option<usize>, len: usize, noun: &'static str) {
        self.index = found.unwrap_or_else(|| neighbour(self.index, len));
        if found.is_none() {
            self.confirm_again = Some(noun);
        }
    }

    /// True when the confirm key can act. After the cursor moved by itself, the
    /// first press only acknowledges the new row.
    fn confirm(&mut self) -> bool {
        self.confirm_again.take().is_none()
    }
}

/// The choice a rename or kill dialog is on. The identity is what Enter acts
/// on, because the choices can move while the dialog is open.
pub(super) struct ManageCursor {
    pub(super) target: ManageTarget,
    pub(super) row: ListCursor,
}

impl ManageCursor {
    pub(super) fn position(&self, choices: &[ManageChoice]) -> Option<usize> {
        choices
            .iter()
            .position(|choice| choice.target == self.target)
    }

    /// Puts the cursor on a choice that the user picked.
    fn move_to(&mut self, choices: &[ManageChoice], index: usize) {
        self.target = choices[index].target.clone();
        self.row.select(index);
    }
}

/// A server index that matches no server, for a dialog or tab whose server is
/// no longer listed.
const NO_SERVER: usize = usize::MAX;

pub(super) const SCOPE_COLUMN_WIDTH: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttachView {
    All,
    Agents,
}

impl AttachView {
    /// Tabs in the order the bar draws them. The arrows, `Ctrl-G`, and the bar
    /// itself all walk this list, so adding a tab needs no other wiring.
    pub(super) const ORDER: [Self; 2] = [Self::All, Self::Agents];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "windows",
            Self::Agents => "agents",
        }
    }

    pub(super) fn position(self) -> usize {
        Self::ORDER.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    /// Wraps, so `Left` on the first tab lands on the last and the reverse.
    pub(super) fn step(self, forward: bool) -> Self {
        let len = Self::ORDER.len();
        let next = if forward {
            (self.position() + 1) % len
        } else {
            (self.position() + len - 1) % len
        };
        Self::ORDER[next]
    }
}

impl Mode {
    /// True while a dialog's cursor moved by itself, so that the first Enter
    /// only acknowledges where it went.
    pub(super) fn confirm_waits(&self) -> bool {
        match self {
            Self::NewSession { server: cursor, .. }
            | Self::NewWindow {
                session: cursor, ..
            } => cursor.confirm_again.is_some(),
            Self::Rename { selected, .. } | Self::Kill { selected, .. } => {
                selected.row.confirm_again.is_some()
            }
            Self::Attach | Self::Forwards(_) => false,
        }
    }
}

pub(super) enum Mode {
    Attach,
    NewSession {
        server: ListCursor,
        first: usize,
        input: TextInput,
    },
    NewWindow {
        session: ListCursor,
        first: usize,
        input: TextInput,
    },
    /// Two steps: the tree of scopes to pick from, then the name itself.
    /// `input` is `Some` while the name box is open, and the list keeps its
    /// selection underneath so Esc can step back to it.
    Rename {
        anchor: ManageAnchor,
        selected: ManageCursor,
        first: usize,
        input: Option<TextInput>,
    },
    Kill {
        anchor: ManageAnchor,
        selected: ManageCursor,
        first: usize,
    },
    Forwards(Box<ForwardsView>),
}

pub(super) struct App {
    pub(super) targets: Vec<Target>,
    pub(super) sessions: Vec<SessionChoice>,
    /// The servers that answered, in the order of their discovery slots.
    pub(super) servers: Vec<Server>,
    /// The discovery slot of each entry in `servers`.
    server_slots: Vec<usize>,
    /// The configuration names a server, whether or not it can be reached.
    pub(super) has_configured_sources: bool,
    /// A pass found something to connect to, even if that failed.
    attempted_any: bool,
    /// The number of the newest discovery pass.
    pub(super) discovery_epoch: u64,
    /// The newest pass shows no progress and hides its failures.
    pub(super) discovery_silent: bool,
    /// The newest pass has not finished.
    pub(super) discovering: bool,
    /// True until the first pass ends or the user acts on its results.
    initial_pass: bool,
    pub(super) labels: Vec<String>,
    pub(super) matcher: SkimMatcherV2,
    pub(super) attach_input: TextInput,
    /// Target index of each match, in list order.
    pub(super) match_targets: Vec<usize>,
    pub(super) attach_selected: usize,
    pub(super) attach_first: usize,
    pub(super) view: AttachView,
    pub(super) layout: PickerLayout,
    pub(super) mode: Mode,
    pub(super) feedback: Option<Feedback>,
    /// What a running action is doing. It hides the feedback until cleared.
    pub(super) busy: Option<String>,
    pub(super) discovery_warnings: Vec<String>,
    pending_focus: Option<FocusTarget>,
    pub(super) refreshing: bool,
    pub(super) loading: Vec<String>,
    pub(super) loading_is_refresh: bool,
    pub(super) active_forwards_count: usize,
    /// Server-wide tunnels per host, as `(server_index, entry)`, for the rows
    /// the list shows under each host.
    pub(super) forwards: Vec<(usize, ForwardEntry)>,
    detach_key: DetachKey,
    pub(super) size: Rect,
    /// Set by `prepare` when the frame has no room for the open dialog.
    pub(super) dialog_hidden: bool,
    /// When the next silent refresh starts. `None` while a pass runs.
    pub(super) refresh_at: Option<Instant>,
}

impl App {
    pub(super) fn new(
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Vec<Server>,
    ) -> Self {
        let labels = targets.iter().map(Target::search_text).collect();
        let mut state = Self {
            targets,
            sessions,
            server_slots: (0..servers.len()).collect(),
            servers,
            has_configured_sources: false,
            attempted_any: false,
            discovery_epoch: 0,
            discovery_silent: false,
            discovering: false,
            initial_pass: true,
            labels,
            matcher: SkimMatcherV2::default(),
            attach_input: TextInput::default(),
            match_targets: Vec::new(),
            attach_selected: 0,
            attach_first: 0,
            view: AttachView::All,
            layout: PickerLayout::default(),
            mode: Mode::Attach,
            feedback: None,
            busy: None,
            discovery_warnings: Vec::new(),
            pending_focus: None,
            refreshing: false,
            loading: Vec::new(),
            loading_is_refresh: false,
            active_forwards_count: 0,
            forwards: Vec::new(),
            detach_key: DetachKey::default(),
            size: Rect::ZERO,
            dialog_hidden: false,
            refresh_at: None,
        };
        state.rematch();
        state
    }

    /// Applies `msg` and pushes what it asks for onto `effects`. The caller
    /// redraws the frame when this returns true.
    pub(super) fn update(&mut self, msg: Msg, effects: &mut Vec<Effect>) -> bool {
        let first_new = effects.len();
        let changed = match msg {
            Msg::Start {
                has_configured_sources,
            } => {
                self.has_configured_sources = has_configured_sources;
                self.request_discovery(false, effects);
                false
            }
            Msg::Key(key) => keys::update_key(self, key, effects),
            Msg::Resize(size) => {
                self.size = size;
                true
            }
            Msg::RefreshDue => {
                self.refresh_at = None;
                self.request_discovery(true, effects);
                false
            }
            Msg::Attached(AttachOutcome::Return { focus, feedback }) => {
                self.reset_after_attach(focus, feedback);
                self.request_discovery(false, effects);
                true
            }
            Msg::Discovery(msg) => discovery::update_discovery(self, msg, effects),
            Msg::ManageDone(result) => {
                manage::apply_manage_result(self, result);
                true
            }
            Msg::ForwardDone(outcome) => {
                forwards::apply_forward_outcome(self, outcome);
                true
            }
            Msg::Forwards(msg) => {
                forwards::apply_forwards_msg(self, msg);
                true
            }
            // Nothing drawn depends on the clock.
            Msg::Tick => false,
        };
        self.note_action(first_new, effects);
        if let Some(effect) = effects.get(first_new) {
            self.begin_effect(effect);
        }
        changed
    }

    /// Shows what `effect` is about to do. The frame painted before it runs is
    /// the only one until its result lands.
    fn begin_effect(&mut self, effect: &Effect) {
        match effect {
            Effect::Manage(op) => manage::begin_manage(self, op),
            Effect::OpenForwards(target) => forwards::open_forwards_modal(self, target),
            Effect::Forward(action) => forwards::begin_forwards_action(self, action),
            _ => {}
        }
    }

    /// Derives the frame for `area` and keeps what later keys depend on: the
    /// scroll origins and the matches the selection indexes into.
    pub(super) fn prepare(&mut self, area: Rect) -> Option<Listing> {
        let listing = Listing::of(self, area);
        self.dialog_hidden = listing
            .as_ref()
            .is_none_or(|listing| listing.dialog.as_ref().is_some_and(|d| d.height.is_none()));
        let listing = listing?;
        self.attach_first = listing.first;
        self.match_targets = listing.matches.iter().map(|&(index, _)| index).collect();
        match &mut self.mode {
            Mode::NewSession { first, .. }
            | Mode::NewWindow { first, .. }
            | Mode::Rename { first, .. }
            | Mode::Kill { first, .. } => {
                if let Some(dialog) = &listing.dialog {
                    *first = dialog.first;
                }
            }
            Mode::Forwards(view) => {
                if let Some(dialog) = &listing.dialog {
                    view.first = dialog.first;
                }
            }
            Mode::Attach => {}
        }
        Some(listing)
    }

    pub(super) fn set_detach_key(&mut self, detach_key: DetachKey) {
        self.detach_key = detach_key;
    }

    pub(super) fn set_layout(&mut self, layout: PickerLayout) {
        if self.layout == layout {
            return;
        }
        let prev = self.selected_identity();
        self.layout = layout;
        self.rematch();
        if let Some((prev_server, prev_key)) = prev
            && let Some(pos) = self.match_targets.iter().position(|&index| {
                let target = &self.targets[index];
                self.is_on_server(target, &prev_server) && prev_key.matches_block(target)
            })
        {
            self.attach_selected = pos;
        }
    }

    pub(super) fn set_loading(&mut self, servers: Vec<String>, is_refresh: bool) {
        self.loading = servers;
        self.loading_is_refresh = is_refresh;
        self.refreshing = !self.loading.is_empty();
    }

    pub(super) fn finish_loading(&mut self) {
        self.loading.clear();
        self.refreshing = false;
        self.pending_focus = None;
    }

    pub(super) fn set_active_forwards_count(&mut self, count: usize) {
        self.active_forwards_count = count;
    }

    #[cfg(test)]
    pub(super) fn set_forwards(&mut self, forwards: Vec<(usize, ForwardEntry)>) {
        self.forwards = forwards;
    }

    /// Drops a closed forward right away so the host rows stop listing it
    /// before the next discovery pass reports the same thing.
    pub(super) fn forget_forward(&mut self, block_id: &str) {
        self.forwards
            .retain(|(_, entry)| entry.block_id != block_id);
    }

    pub(super) fn set_feedback(&mut self, feedback: Feedback) {
        self.feedback = Some(feedback);
    }

    pub(super) fn set_busy(&mut self, message: &str) {
        self.busy = Some(message.to_owned());
    }

    pub(super) fn clear_busy(&mut self) {
        self.busy = None;
    }

    /// Resets the picker after returning from an attached block: clears any
    /// prior filter query, returns to attach mode, focuses `focus` if it is
    /// already present (and remembers it until the user interacts so a
    /// background refresh can focus a newly created session or window), and
    /// shows a refreshing status banner until background discovery completes.
    pub(super) fn reset_after_attach(
        &mut self,
        focus: Option<FocusTarget>,
        feedback: Option<Feedback>,
    ) {
        self.attach_input = TextInput::default();
        self.mode = Mode::Attach;
        self.rematch();
        if let Some(target) = &focus
            && let Some(pos) = self.find_focus_target(target)
        {
            self.attach_selected = pos;
        }
        self.pending_focus = focus;
        self.feedback = feedback;
        self.discovery_warnings.clear();
        self.loading.clear();
        self.loading_is_refresh = true;
        self.refreshing = true;
    }

    /// Applies an incremental server discovery update while preserving the
    /// user's active filter query, selection, and pending focus (until either
    /// the target arrives, the user interacts, or all servers finish).
    #[cfg(test)]
    pub(super) fn apply_server_update(
        &mut self,
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Vec<Server>,
        warning: Option<String>,
        still_loading: bool,
    ) {
        self.change_entries(still_loading, |app| {
            app.targets = targets;
            app.sessions = sessions;
            app.server_slots = (0..servers.len()).collect();
            app.servers = servers;
        });
        if let Some(warning) = warning {
            self.discovery_warnings.push(warning);
        }
    }

    /// Applies a full server-discovery refresh while preserving the user's
    /// active filter query and selection (or focusing `pending_focus` if the
    /// user has not navigated since returning from attach).
    #[cfg(test)]
    pub(super) fn replace_listing(
        &mut self,
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Vec<Server>,
        warning: Option<Feedback>,
    ) {
        self.apply_server_update(targets, sessions, servers, None, false);
        self.loading.clear();
        self.refreshing = false;
        if self.feedback.is_none() {
            self.feedback = warning;
        }
    }

    /// Returns to the list after a manage, with what `change` did to it.
    pub(super) fn refresh(&mut self, feedback: Feedback, change: impl FnOnce(&mut Self)) {
        self.pending_focus = None;
        self.discovery_warnings.clear();
        self.mode = Mode::Attach;
        let still_loading = !self.loading.is_empty();
        self.change_entries(still_loading, change);
        self.feedback = Some(feedback);
    }

    /// Changes the listed servers and keeps the selection, and whatever an open
    /// dialog or tab points at, on the same thing.
    fn change_entries(&mut self, still_loading: bool, change: impl FnOnce(&mut Self)) {
        let prev = self.selected_identity();
        let prev_selected = self.attach_selected;
        let prev_first = self.attach_first;
        let prev_servers: Vec<_> = self
            .server_slots
            .iter()
            .copied()
            .zip(self.servers.iter().cloned())
            .collect();
        let prev_window_session = match &self.mode {
            Mode::NewWindow { session, .. } => self.sessions.get(session.index).cloned(),
            _ => None,
        };

        change(self);
        self.follow_mode(&prev_servers, prev_window_session);
        self.labels = self.targets.iter().map(Target::search_text).collect();
        self.rematch();
        self.attach_first = prev_first;

        if let Some(focus) = self.pending_focus.as_ref()
            && let Some(pos) = self.find_focus_target(focus)
        {
            self.attach_selected = pos;
            self.pending_focus = None;
        } else {
            if !still_loading {
                self.pending_focus = None;
            }
            if let Some((prev_server, prev_key)) = prev {
                if let Some(pos) = self.match_targets.iter().position(|&index| {
                    let target = &self.targets[index];
                    self.is_on_server(target, &prev_server) && prev_key.matches_block(target)
                }) {
                    self.attach_selected = pos;
                } else if let Some(pos) = self.match_targets.iter().position(|&index| {
                    let target = &self.targets[index];
                    self.is_on_server(target, &prev_server) && prev_key.matches_window(target)
                }) {
                    self.attach_selected = pos;
                } else if self.match_count() > 0 {
                    self.attach_selected = prev_selected.min(self.match_count() - 1);
                }
            } else if self.match_count() > 0 {
                self.attach_selected = prev_selected.min(self.match_count() - 1);
            }
        }

        if !still_loading {
            self.refreshing = false;
        }
    }

    pub(super) fn server_name(&self, server_index: usize) -> Option<String> {
        self.servers
            .get(server_index)
            .map(|server| clean_one_line(&server.name))
    }

    pub(super) fn server_names(&self) -> Vec<String> {
        (0..self.servers.len())
            .filter_map(|index| self.server_name(index))
            .collect()
    }

    fn is_on_server(&self, target: &Target, server_name: &str) -> bool {
        self.servers
            .get(target.server_index)
            .is_some_and(|server| cleans_to(&server.name, server_name))
    }

    fn selected_identity(&self) -> Option<(String, TargetKey)> {
        let &index = self.match_targets.get(self.attach_selected)?;
        let target = &self.targets[index];
        let server = self.server_name(target.server_index)?;
        Some((server, target.key()))
    }

    fn find_focus_target(&self, focus: &FocusTarget) -> Option<usize> {
        self.match_targets.iter().position(|&index| {
            let target = &self.targets[index];
            self.is_on_server(target, &focus.server_name)
                && target.session_id == focus.session_id
                && target.block_id == focus.block_id
        })
    }

    pub(super) fn has_agents(&self) -> bool {
        self.targets.iter().any(Target::is_agent)
    }

    fn set_view(&mut self, view: AttachView) {
        if self.view == view {
            return;
        }
        let prev = self.selected_identity();
        self.view = view;
        self.rematch();
        if let Some((prev_server, prev_key)) = prev
            && let Some(pos) = self.match_targets.iter().position(|&index| {
                let target = &self.targets[index];
                self.is_on_server(target, &prev_server) && prev_key.matches_block(target)
            })
        {
            self.attach_selected = pos;
        }
    }

    pub(super) fn match_count(&self) -> usize {
        self.match_targets.len()
    }

    /// Matches again after the query, tab, layout, or data changed, and starts
    /// the list over from the top.
    fn rematch(&mut self) {
        self.match_targets = listing::ranked_matches(self)
            .into_iter()
            .map(|(index, _)| index)
            .collect();
        self.attach_selected = 0;
        self.attach_first = 0;
    }

    fn default_server_index(&self) -> usize {
        self.match_targets
            .get(self.attach_selected)
            .map(|&index| self.targets[index].server_index)
            .unwrap_or(0)
    }

    fn default_session_index(&self) -> usize {
        self.match_targets
            .get(self.attach_selected)
            .map(|&index| self.targets[index].session_index)
            .unwrap_or(0)
    }

    /// The selected row's scope, or the first session when no row matches.
    fn forwards_target(&self) -> Option<ForwardsTarget> {
        if let Some(&target_index) = self.match_targets.get(self.attach_selected) {
            let target = &self.targets[target_index];
            let session_label = self
                .sessions
                .get(target.session_index)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| target.session_id.clone());
            return Some(ForwardsTarget {
                server_index: target.server_index,
                session_id: target.session_id.clone(),
                session_label,
                block_id: Some(target.block_id.clone()),
            });
        }
        let session = self.sessions.first()?;
        Some(ForwardsTarget {
            server_index: session.server_index,
            session_id: session.session_id.clone(),
            session_label: session.label.clone(),
            block_id: None,
        })
    }

    /// Where a rename or kill dialog opens: on the selected row, or on the first
    /// session when there are no windows at all.
    fn manage_anchor(&self) -> Option<(ManageAnchor, ManageCursor)> {
        if self.targets.is_empty() {
            let session = self.sessions.first()?;
            let anchor = ManageAnchor {
                server_index: session.server_index,
                session_id: session.session_id.clone(),
                window_id: None,
                block_id: None,
            };
            let cursor = ManageCursor {
                target: ManageTarget {
                    server_index: session.server_index,
                    session_id: session.session_id.clone(),
                    scope: ManageScope::Session,
                },
                row: ListCursor::new(0),
            };
            return Some((anchor, cursor));
        }

        let &target_index = self.match_targets.get(self.attach_selected)?;
        let target = &self.targets[target_index];
        // The session comes first, then its window, then the block.
        let (scope, index) = if target.window_block_count > 1 {
            (ManageScope::Block(target.block_id.clone()), 2)
        } else {
            (ManageScope::Window(target.window_id.clone()), 1)
        };
        let anchor = ManageAnchor {
            server_index: target.server_index,
            session_id: target.session_id.clone(),
            window_id: Some(target.window_id.clone()),
            block_id: Some(target.block_id.clone()),
        };
        let cursor = ManageCursor {
            target: ManageTarget {
                server_index: target.server_index,
                session_id: target.session_id.clone(),
                scope,
            },
            row: ListCursor::new(index),
        };
        Some((anchor, cursor))
    }
}

/// The row to select in a list of `len` once the one at `index` is gone: the
/// row above it, which in a tree of scopes is the one that held it.
fn neighbour(index: usize, len: usize) -> usize {
    index.saturating_sub(1).min(len.saturating_sub(1))
}

fn word_left(query: &[char], cursor: usize) -> usize {
    cursor - word_distance(query[..cursor].iter().rev())
}

fn word_right(query: &[char], cursor: usize) -> usize {
    cursor + word_distance(query[cursor..].iter())
}

fn word_distance<'a>(chars: impl Iterator<Item = &'a char>) -> usize {
    let mut chars = chars.peekable();
    let mut distance = 0;
    while chars.next_if(|ch| !ch.is_alphanumeric()).is_some() {
        distance += 1;
    }
    while chars.next_if(|ch| ch.is_alphanumeric()).is_some() {
        distance += 1;
    }
    distance
}

#[cfg(test)]
pub(super) fn send_key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Vec<Effect> {
    let mut effects = Vec::new();
    app.update(Msg::Key(KeyEvent::new(code, modifiers)), &mut effects);
    effects
}

#[cfg(test)]
pub(super) fn type_text(app: &mut App, text: &str) {
    for ch in text.chars() {
        let effects = send_key(app, KeyCode::Char(ch), KeyModifiers::NONE);
        assert_eq!(effects, vec![]);
    }
}

/// Lists the servers again without `block_id`, as a pass reports it after
/// another client closed the block.
#[cfg(test)]
pub(super) fn remove_block(app: &mut App, block_id: &str) {
    let mut targets = app.targets.clone();
    targets.retain(|target| target.block_id != block_id);
    let (sessions, servers) = (app.sessions.clone(), app.servers.clone());
    app.apply_server_update(targets, sessions, servers, None, false);
}

#[cfg(test)]
pub(super) fn sample_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<Server>) {
    use crate::picker::model::{test_servers, test_target};

    let servers = test_servers(&["local", "office"]);
    let sessions = vec![
        SessionChoice {
            server_index: 0,
            server_name: "local".to_owned(),
            session_id: "session:1".to_owned(),
            label: "work".to_owned(),
        },
        SessionChoice {
            server_index: 1,
            server_name: "office".to_owned(),
            session_id: "session:2".to_owned(),
            label: "api".to_owned(),
        },
    ];
    let targets = vec![
        test_target(0, 0, "[local] work / 1 zsh", "session:1", "block:1"),
        test_target(1, 1, "[office] api / 1 nvim", "session:2", "block:2"),
    ];
    (targets, sessions, servers)
}

#[cfg(test)]
pub(super) fn split_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<Server>) {
    use crate::picker::model::{test_servers, test_target_full};

    let servers = test_servers(&["local"]);
    let sessions = vec![
        SessionChoice {
            server_index: 0,
            server_name: "local".to_owned(),
            session_id: "session:1".to_owned(),
            label: "work".to_owned(),
        },
        SessionChoice {
            server_index: 0,
            server_name: "local".to_owned(),
            session_id: "session:empty".to_owned(),
            label: "idle".to_owned(),
        },
    ];
    let targets = vec![
        test_target_full(
            0,
            0,
            "[local] work / 1 zsh",
            "session:1",
            "window:1",
            1,
            None,
            1,
            "block:1",
            1,
            None,
            "shell",
            Some("zsh"),
        ),
        test_target_full(
            0,
            0,
            "[local] work / 2.1 dev / editor / nvim",
            "session:1",
            "window:2",
            2,
            Some("dev"),
            2,
            "block:2",
            1,
            Some("editor"),
            "editor",
            Some("nvim"),
        ),
        test_target_full(
            0,
            0,
            "[local] work / 2.2 dev / zsh",
            "session:1",
            "window:2",
            2,
            Some("dev"),
            2,
            "block:3",
            2,
            None,
            "shell",
            Some("zsh"),
        ),
    ];
    (targets, sessions, servers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picker::model::{ProgramState, test_servers, test_target};
    use crate::picker::view::{render_rows, render_text, row_selected, row_texts};

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    fn agents_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<Server>) {
        let servers = test_servers(&["local", "office"]);
        let sessions = vec![
            SessionChoice {
                server_index: 0,
                server_name: "local".to_owned(),
                session_id: "session:1".to_owned(),
                label: "work".to_owned(),
            },
            SessionChoice {
                server_index: 1,
                server_name: "office".to_owned(),
                session_id: "session:2".to_owned(),
                label: "api".to_owned(),
            },
        ];
        let targets = vec![
            // 0: plain shell (not an agent)
            test_target(0, 0, "[local] work / 1 zsh", "session:1", "block:zsh"),
            // 1: agent process with no OSC 7501 status
            test_target(0, 0, "[local] work / 2 agy", "session:1", "block:agy")
                .with_agent_process(true),
            // 2: idle agent
            test_target(0, 0, "[local] work / 3 claude", "session:1", "block:idle")
                .with_status(ProgramState::Idle, "idle claude"),
            // 3: done agent
            test_target(1, 1, "[office] api / 1 codex", "session:2", "block:done")
                .with_status(ProgramState::Done, "done codex"),
            // 4: working agent (first)
            test_target(1, 1, "[office] api / 2 claude", "session:2", "block:work1")
                .with_status(ProgramState::Working, "working claude"),
            // 5: error agent
            test_target(0, 0, "[local] work / 4 opencode", "session:1", "block:err")
                .with_status(ProgramState::Error, "error opencode"),
            // 6: blocked agent
            test_target(1, 1, "[office] api / 3 claude", "session:2", "block:blk")
                .with_status(ProgramState::Blocked, "blocked claude (permission)"),
            // 7: working agent (second, preserves discovery order after index 4)
            test_target(0, 0, "[local] work / 5 gemini", "session:1", "block:work2")
                .with_status(ProgramState::Working, "working gemini"),
        ];
        (targets, sessions, servers)
    }

    fn app_fixture() -> App {
        let (targets, sessions, servers) = sample_fixture();
        App::new(targets, sessions, servers)
    }

    #[test]
    fn enter_on_a_target_asks_for_an_attach_effect() {
        let mut app = app_fixture();
        let mut effects = Vec::new();
        let changed = app.update(
            Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut effects,
        );
        assert!(changed);
        assert_eq!(effects, vec![Effect::Attach(AttachSelection::Existing(0))]);
    }

    #[test]
    fn ctrl_k_on_a_block_asks_for_a_kill_effect() {
        let mut app = app_fixture();
        app.update(
            Msg::Key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            &mut Vec::new(),
        );
        let mut effects = Vec::new();
        app.update(
            Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut effects,
        );
        assert!(matches!(
            effects.as_slice(),
            [Effect::Manage(ManageOp::Kill { .. })]
        ));
    }

    #[test]
    fn update_reports_when_the_frame_needs_a_redraw() {
        let key = |code, modifiers| Msg::Key(KeyEvent::new(code, modifiers));
        let cases = [
            (
                "typed character",
                key(KeyCode::Char('o'), KeyModifiers::NONE),
                true,
            ),
            ("Down", key(KeyCode::Down, KeyModifiers::NONE), true),
            (
                "Ctrl-K",
                key(KeyCode::Char('k'), KeyModifiers::CONTROL),
                true,
            ),
            ("Resize", Msg::Resize(Rect::new(0, 0, 80, 24)), true),
            // Nothing drawn depends on the clock.
            ("Tick", Msg::Tick, false),
            ("unbound key", key(KeyCode::F(1), KeyModifiers::NONE), false),
        ];
        for (name, msg, redraw) in cases {
            let mut app = app_fixture();
            assert_eq!(app.update(msg, &mut Vec::new()), redraw, "{name}");
        }
    }

    #[test]
    fn a_key_reports_a_change_only_when_the_model_changes() {
        let mut app = app_fixture();
        let mut effects = Vec::new();
        let unbound = || Msg::Key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(!app.update(unbound(), &mut effects));

        // Any key dismisses the feedback, which changes the frame.
        app.set_feedback(Feedback {
            text: "Killed block".to_owned(),
            is_error: false,
        });
        assert!(app.update(unbound(), &mut effects));
        assert_eq!(app.feedback, None);
        assert_eq!(effects, vec![]);
    }

    #[test]
    fn word_navigation_moves_across_delimiters_and_words() {
        let query = chars("  office / dev-1  ");
        assert_eq!(word_left(&query, 0), 0);
        assert_eq!(word_left(&query, query.len()), 15);
        assert_eq!(word_left(&query, 15), 11);
        assert_eq!(word_left(&query, 11), 2);
        assert_eq!(word_left(&query, 2), 0);

        assert_eq!(word_right(&query, 0), 8);
        assert_eq!(word_right(&query, 8), 14);
        assert_eq!(word_right(&query, 14), 16);
        assert_eq!(word_right(&query, 16), query.len());
        assert_eq!(word_right(&query, query.len()), query.len());
    }

    #[test]
    fn word_navigation_handles_empty_and_unicode_queries() {
        let empty = chars("");
        assert_eq!(word_left(&empty, 0), 0);
        assert_eq!(word_right(&empty, 0), 0);

        let unicode = chars("π-αβ");
        assert_eq!(word_right(&unicode, 0), 1);
        assert_eq!(word_right(&unicode, 1), 4);
        assert_eq!(word_left(&unicode, 4), 2);
        assert_eq!(word_left(&unicode, 2), 0);
    }

    #[test]
    fn ctrl_n_creates_new_session_with_default_or_custom_label_and_server_choice() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        // Highlight [office] api, then press Ctrl-N: office (index 1) is pre-selected.
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL),
            vec![]
        );
        // Tab wraps to local (index 0); type a name with surrounding spaces.
        assert_eq!(
            send_key(&mut state, KeyCode::Tab, KeyModifiers::NONE),
            vec![]
        );
        type_text(&mut state, "  scratch  ");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::NewSession {
                server_index: 0,
                label: Some("scratch".to_owned()),
            })]
        );

        // Blank or whitespace-only name produces None (default Rex label).
        let mut state = App::new(targets, sessions, servers);
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "   ");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::NewSession {
                server_index: 1,
                label: None,
            })]
        );
    }

    #[test]
    fn ctrl_t_creates_new_window_in_highlighted_or_cycled_session() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        // Highlight [office] api, then press Ctrl-T: session 1 is pre-selected.
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "logs");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::NewWindow {
                session_index: 1,
                label: Some("logs".to_owned()),
            })]
        );

        // Can cycle to another session and submit empty name for default label.
        let mut state = App::new(targets, sessions, servers);
        assert_eq!(
            send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::NewWindow {
                session_index: 1,
                label: None,
            })]
        );
    }

    #[test]
    fn esc_returns_to_attach_preserving_query_and_ctrl_c_cancels_from_any_mode() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);

        type_text(&mut state, "api");
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "temp");
        // Esc backs out to Attach without cancelling the picker.
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::Existing(1))]
        );

        // Ctrl-C cancels immediately even inside NewWindow mode.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL),
            vec![Effect::Quit]
        );
    }

    #[test]
    fn ctrl_backslash_cancels_from_every_picker_mode() {
        let (targets, sessions, servers) = split_fixture();
        // Both Kitty/modifyOtherKeys (Ctrl-\) and legacy 0x1c (crossterm Ctrl-4) must cancel.
        for detach_key in [KeyCode::Char('\\'), KeyCode::Char('4')] {
            for enter_mode in [
                None,
                Some(KeyCode::Char('g')),
                Some(KeyCode::Char('n')),
                Some(KeyCode::Char('t')),
                Some(KeyCode::Char('r')),
                Some(KeyCode::Char('k')),
            ] {
                let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
                if let Some(key) = enter_mode {
                    assert_eq!(send_key(&mut state, key, KeyModifiers::CONTROL), vec![]);
                }
                assert_eq!(
                    send_key(&mut state, detach_key, KeyModifiers::CONTROL),
                    vec![Effect::Quit],
                    "expected {detach_key:?} to cancel in mode {enter_mode:?}"
                );
            }
        }
    }

    #[test]
    fn empty_server_allows_ctrl_n_and_ignores_ctrl_t() {
        let servers = test_servers(&["local"]);
        let mut state = App::new(Vec::new(), Vec::new(), servers);

        // Ctrl-T, Ctrl-R, Ctrl-K are ignored when there are no sessions.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
        // Render empty state cleanly.
        let screen = render_text(&mut state, 80, 10).join("\n");
        assert!(screen.contains("No sessions yet"));
        assert!(screen.contains("Ctrl-N"));

        // Ctrl-N creates a session on the sole reachable server.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "dev");
        let rows = render_rows(&mut state, 80, 14);
        let new_screen = row_texts(&rows).join("\n");
        assert!(new_screen.contains("New session"));
        assert!(new_screen.contains("│ [local]"));
        assert!(new_screen.contains("dev"));
        assert!(row_selected(&rows, "[local]"));

        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::NewSession {
                server_index: 0,
                label: Some("dev".to_owned()),
            })]
        );
    }

    #[test]
    fn switching_between_new_session_and_new_window_preserves_context() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);

        // Open NewSession on local (index 0), move to office (index 1), then press Ctrl-T.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL),
            vec![]
        );
        // Should land on office's session (index 1).
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::NewWindow {
                session_index: 1,
                label: None,
            })]
        );
    }

    #[test]
    fn ctrl_r_picks_a_scope_then_asks_for_the_new_name() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        // Step one is a tree of scopes with no name box, whichever layout the
        // list behind it uses.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        let screen = render_text(&mut state, 100, 18).join("\n");
        assert!(screen.contains("[local]"), "{screen}");
        assert!(screen.contains("enter name"), "{screen}");
        assert!(!screen.contains("Name:"), "{screen}");
        // Esc leaves the list without renaming anything.
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));

        // Split row 2.1 defaults to Block scope; Up moves to its Window ("dev")
        // without opening the name box.
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Up, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Rename { input: None, .. }));

        // Enter opens the second step, pre-filled from the picked scope.
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![]
        );
        let screen = render_text(&mut state, 100, 18).join("\n");
        assert!(screen.contains("Rename window"), "{screen}");
        assert!(screen.contains("Name: dev"), "{screen}");
        // Step two is a single scope above the name box.
        let dialog_hint_text = "enter rename · ^u clear · esc back";
        assert!(screen.contains(dialog_hint_text), "{screen}");
        // The list is gone, so the arrows cannot move the scope under the name.
        assert_eq!(
            send_key(&mut state, KeyCode::Up, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Rename { input: Some(_), .. }));

        // Esc steps back to the list, and again cancels.
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Rename { input: None, .. }));
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));

        // Typing happens in the second step and is trimmed on the way out.
        let mut state = App::new(targets, sessions, servers);
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "ignored");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![]
        );
        let screen = render_text(&mut state, 100, 18).join("\n");
        assert!(screen.contains("Rename block"), "{screen}");
        assert!(screen.contains("Name: editor"), "{screen}");
        assert_eq!(
            send_key(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "  backend  ");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Block("block:2".to_owned()),
                },
                label: "backend".to_owned(),
            })]
        );
    }

    #[test]
    fn ctrl_k_kills_session_window_or_block_with_confirmation_and_shortcuts() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        // Highlight split row 2.1, open Kill: defaults to Block.
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );

        let rows = render_text(&mut state, 100, 14);
        let screen = rows.join("\n");
        assert!(
            rows[3].contains("kill"),
            "expected the list border to mark kill mode: {:?}",
            rows[3]
        );
        assert!(screen.contains("(2 windows, 3 blocks)"));
        assert!(screen.contains("(2 blocks)"));
        assert!(screen.contains("(no windows)"));
        // The list behind the dialog is compact, but the scopes still read as a
        // tree: the choice is about which level of the hierarchy to kill.
        assert_eq!(state.layout, PickerLayout::Compact);
        assert!(screen.contains("└─ "), "{screen}");

        // 'n' backs out to Attach without killing.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));

        // Re-open Kill on split row 2.1: confirm default Block with 'y'.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('y'), KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Block("block:2".to_owned()),
                },
            })]
        );

        // 'w' selects Window, 's' selects Session, 'b' selects Block.
        let mut state = App::new(targets, sessions, servers);
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('w'), KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Window("window:2".to_owned()),
                },
            })]
        );

        assert_eq!(
            send_key(&mut state, KeyCode::Char('s'), KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            })]
        );
    }

    #[test]
    fn the_dialog_footer_says_when_enter_needs_another_press() {
        let cases = [
            (
                'k',
                "enter kill · ↑↓ select · esc cancel",
                "row gone · enter again to kill this one · esc cancel",
            ),
            (
                'r',
                "enter name · ↑↓ select · esc cancel",
                "row gone · enter again to rename this one · esc cancel",
            ),
        ];
        for (key, usual, closed) in cases {
            for clears in [KeyCode::Enter, KeyCode::Up] {
                let (targets, sessions, servers) = split_fixture();
                let mut state = App::new(targets, sessions, servers);
                send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
                send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
                let footer = |state: &mut App, width| {
                    let screen = render_text(state, width, 18).join("\n");
                    (screen.contains(usual), screen.contains(closed))
                };

                // The cursor is on block 2, so this only moves its row.
                remove_block(&mut state, "block:1");
                assert_eq!(footer(&mut state, 100), (true, false), "Ctrl-{key}");

                remove_block(&mut state, "block:2");
                // 61 columns is the narrowest frame that holds both lines whole.
                for width in [100, 80, 61] {
                    assert_eq!(footer(&mut state, width), (false, true), "Ctrl-{key}");
                }

                assert_eq!(send_key(&mut state, clears, KeyModifiers::NONE), vec![]);
                assert_eq!(footer(&mut state, 100), (true, false), "Ctrl-{key}");
            }
        }
    }

    #[test]
    fn the_create_dialog_footer_says_when_enter_needs_another_press() {
        let cases = [
            (
                'n',
                "enter create · tab server · esc cancel",
                "server gone · enter again to create here · esc cancel",
            ),
            (
                't',
                "enter create · tab session · esc cancel",
                "session gone · enter again to create here · esc cancel",
            ),
        ];
        for (key, usual, closed) in cases {
            let (mut targets, mut sessions, mut servers) = sample_fixture();
            let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
            // On the second server, which then goes away.
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            let footer = |state: &mut App, width| {
                let screen = render_text(state, width, 18).join("\n");
                (screen.contains(usual), screen.contains(closed))
            };
            assert_eq!(footer(&mut state, 100), (true, false), "Ctrl-{key}");

            targets.pop();
            sessions.pop();
            servers.pop();
            state.apply_server_update(targets, sessions, servers, None, false);
            // 61 columns is the narrowest frame that holds both lines whole.
            for width in [100, 80, 61] {
                assert_eq!(footer(&mut state, width), (false, true), "Ctrl-{key}");
            }

            assert_eq!(
                send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
                vec![]
            );
            let screen = render_text(&mut state, 100, 18).join("\n");
            assert!(
                screen.contains("enter create · esc cancel"),
                "Ctrl-{key}: {screen}"
            );
            assert!(!screen.contains(closed), "Ctrl-{key}: {screen}");
        }
    }

    #[test]
    fn the_footer_still_names_what_closed_after_a_switch_of_create_dialog() {
        // Only the session closes in the second case, so its server must not
        // be reported as closed.
        let cases = [
            ('n', 't', "server gone", "enter create · esc cancel"),
            ('t', 'n', "session gone", "enter create · tab server"),
        ];
        for (from, to, closed, usual) in cases {
            let (mut targets, mut sessions, mut servers) = sample_fixture();
            let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
            send_key(&mut state, KeyCode::Char(from), KeyModifiers::CONTROL);
            targets.pop();
            sessions.pop();
            if from == 'n' {
                servers.pop();
            }
            state.apply_server_update(targets, sessions, servers, None, false);
            send_key(&mut state, KeyCode::Char(to), KeyModifiers::CONTROL);

            let closed = format!("{closed} · enter again to create here · esc cancel");
            for width in [100, 80, 61] {
                let screen = render_text(&mut state, width, 18).join("\n");
                assert!(screen.contains(&closed), "Ctrl-{to} at {width}: {screen}");
            }
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE);
            let screen = render_text(&mut state, 100, 18).join("\n");
            assert!(screen.contains(usual), "Ctrl-{to}: {screen}");
        }
    }

    #[test]
    fn the_filter_box_and_footer_do_not_promise_one_enter_while_it_needs_two() {
        let screen = |state: &mut App| render_text(state, 100, 18).join("\n");
        for (key, verb) in [('k', "kill"), ('r', "rename")] {
            let (targets, sessions, servers) = split_fixture();
            let mut state = App::new(targets, sessions, servers);
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            let once = format!("Press Enter to {verb} the selection");
            let twice = format!("Press Enter twice to {verb} the selection");
            let text = screen(&mut state);
            assert!(
                text.contains(&once) && text.contains("enter confirm"),
                "{text}"
            );

            remove_block(&mut state, "block:2");
            let text = screen(&mut state);
            assert!(
                !text.contains(&once) && !text.contains("enter confirm"),
                "{text}"
            );
            assert!(
                text.contains(&twice) && text.contains("enter twice confirm"),
                "{text}"
            );

            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE);
            let text = screen(&mut state);
            assert!(
                text.contains(&once) && text.contains("enter confirm"),
                "{text}"
            );
        }
        for key in ['n', 't'] {
            let (mut targets, mut sessions, mut servers) = sample_fixture();
            let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            targets.pop();
            sessions.pop();
            servers.pop();
            state.apply_server_update(targets, sessions, servers, None, false);
            let text = screen(&mut state);
            assert!(!text.contains("enter confirm"), "Ctrl-{key}: {text}");
            assert!(text.contains("enter twice confirm"), "Ctrl-{key}: {text}");
        }
    }

    #[test]
    fn a_new_window_dialog_with_one_session_left_shows_it_while_enter_waits() {
        let (_, sessions, servers) = split_fixture();
        let mut state = App::new(Vec::new(), sessions.clone(), servers.clone());
        send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL);
        send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
        let mut left = sessions;
        left.retain(|session| session.session_id != "session:empty");
        state.apply_server_update(Vec::new(), left, servers, None, false);
        let hint = "Type a window name";

        let rows = render_rows(&mut state, 100, 18);
        assert!(row_selected(&rows, "work"), "{:#?}", row_texts(&rows));
        assert!(!row_texts(&rows).join("\n").contains(hint));

        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![]
        );
        let text = render_text(&mut state, 100, 18).join("\n");
        assert!(text.contains(hint), "{text}");
    }

    /// At 23x2 the frame keeps one row for the list, and no dialog fits in it.
    #[test]
    fn dialog_keys_wait_while_the_frame_has_no_room_for_the_dialog() {
        for key in ['k', 'r', 'n', 't'] {
            let mut state = app_fixture();
            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            let text = render_text(&mut state, 23, 2).join("\n");
            assert!(!text.contains("enter kill"), "Ctrl-{key}: {text}");
            assert!(!text.contains("enter name"), "Ctrl-{key}: {text}");
            assert!(!text.contains("enter create"), "Ctrl-{key}: {text}");
            for code in [
                KeyCode::Enter,
                KeyCode::Down,
                KeyCode::Tab,
                KeyCode::Char('y'),
            ] {
                assert_eq!(
                    send_key(&mut state, code, KeyModifiers::NONE),
                    vec![],
                    "Ctrl-{key} {code:?}"
                );
            }

            render_text(&mut state, 80, 30);
            let effects = send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE);
            match key {
                'k' => assert!(
                    matches!(effects.as_slice(), [Effect::Manage(ManageOp::Kill { .. })]),
                    "{effects:?}"
                ),
                'r' => assert_eq!(effects, vec![]),
                'n' => assert_eq!(
                    effects,
                    vec![Effect::Attach(AttachSelection::NewSession {
                        server_index: 0,
                        label: None,
                    })]
                ),
                _ => assert_eq!(
                    effects,
                    vec![Effect::Attach(AttachSelection::NewWindow {
                        session_index: 0,
                        label: None,
                    })]
                ),
            }

            let mut state = app_fixture();
            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            render_text(&mut state, 23, 2);
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE);
            let text = render_text(&mut state, 80, 30).join("\n");
            assert!(text.contains("Filter:"), "Esc closes Ctrl-{key}: {text}");

            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            render_text(&mut state, 23, 2);
            assert_eq!(
                send_key(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL),
                vec![Effect::Quit]
            );
        }
    }

    /// Only Esc acts on a dialog that the frame has no room for, so nothing on
    /// the frame may offer Enter. A bare frame has no rows left for the create
    /// dialogs' name box, so they are the ones not drawn there.
    #[test]
    fn a_hidden_dialog_does_not_offer_enter() {
        for key in ['n', 't'] {
            let mut state = app_fixture();
            send_key(&mut state, KeyCode::Char(key), KeyModifiers::CONTROL);
            let text = render_text(&mut state, 80, 5);
            assert!(
                text.iter().all(|row| !row.contains("Enter")),
                "Ctrl-{key}: {text:#?}"
            );
            assert!(
                !text.iter().any(|row| row.contains("New ")),
                "Ctrl-{key}: {text:#?}"
            );
            assert!(
                text.iter().any(|row| row.trim() == "esc cancel"),
                "Ctrl-{key}: {text:#?}"
            );
        }
    }

    #[test]
    fn forwards_modal_keys_wait_while_the_frame_has_no_room() {
        use crate::session::ListeningPort;

        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);
        let mut view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            Some("block:1".to_owned()),
        );
        let ports = [5000, 5001]
            .map(|port| ListeningPort {
                port,
                address: "127.0.0.1".to_owned(),
                protocol: "tcp".to_owned(),
                pid: None,
                process_label: None,
            })
            .to_vec();
        view.apply_loaded(Vec::new(), ports, None);
        state.mode = Mode::Forwards(Box::new(view));

        render_text(&mut state, 23, 2);
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![]
        );
        let Mode::Forwards(view) = &state.mode else {
            panic!("the forwards modal is open");
        };
        assert_eq!(view.selected, 0);

        // Once the frame has room, the same keys act.
        render_text(&mut state, 80, 30);
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        let effects = send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        let [Effect::Forward(ForwardsAction::ForwardPort { port, .. })] = effects.as_slice() else {
            panic!("Enter should forward the selected port: {effects:?}");
        };
        assert_eq!(port.port, 5001);

        // Esc still closes the modal when the frame has no room for it.
        render_text(&mut state, 23, 2);
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
    }

    /// The agents tab orders agents differently in each layout.
    #[test]
    fn ctrl_v_in_the_new_window_dialog_keeps_the_highlighted_agent() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets, sessions, servers);
        send_key(&mut state, KeyCode::Right, KeyModifiers::NONE);
        send_key(&mut state, KeyCode::Char('v'), KeyModifiers::CONTROL);
        send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
        send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
        let highlighted = |state: &mut App| {
            let rows = render_rows(state, 100, 30);
            [
                "done codex",
                "working claude",
                "working gemini",
                "error opencode",
            ]
            .into_iter()
            .find(|status| row_selected(&rows, status))
        };
        let before = highlighted(&mut state);
        assert!(before.is_some());

        send_key(&mut state, KeyCode::Char('t'), KeyModifiers::CONTROL);
        send_key(&mut state, KeyCode::Char('v'), KeyModifiers::CONTROL);
        send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(highlighted(&mut state), before);
    }

    #[test]
    fn empty_windows_still_allow_renaming_and_killing_sessions() {
        let servers = test_servers(&["local"]);
        let sessions = vec![SessionChoice {
            server_index: 0,
            server_name: "local".to_owned(),
            session_id: "session:1".to_owned(),
            label: "empty-work".to_owned(),
        }];
        let mut state = App::new(Vec::new(), sessions, servers);

        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "fresh");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
                label: "fresh".to_owned(),
            })]
        );

        // Two Escapes: out of the name box, then out of the scope list.
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            })]
        );
    }

    #[test]
    fn refresh_preserves_query_selection_and_clears_feedback_on_next_key() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers);
        type_text(&mut state, "dev");
        assert_eq!(state.match_count(), 2);
        // Select second match (block:3).
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );

        // Simulate renaming block:3 and refreshing (overwriting any prior banner).
        state.set_feedback(Feedback {
            text: "Old warning".to_owned(),
            is_error: true,
        });
        let mut updated = targets;
        updated[2].block_label = Some("logs".to_owned());
        let renamed = Feedback {
            text: "Renamed block to logs".to_owned(),
            is_error: false,
        };
        state.refresh(renamed, |app| {
            app.targets = updated;
            app.sessions = sessions;
        });
        assert_eq!(state.attach_input.text(), "dev");
        assert_eq!(
            state.feedback,
            Some(Feedback {
                text: "Renamed block to logs".to_owned(),
                is_error: false,
            })
        );
        // Previously selected block:3 stays selected after refresh.
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::Existing(2))]
        );
        // Feedback cleared after keypress.
        assert!(state.feedback.is_none());
    }

    #[test]
    fn ctrl_k_s_cycles_through_all_sessions_including_empty_ones() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = App::new(targets, sessions, servers);

        // Highlight split row 2.1 (Block selected by default in Kill mode).
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );

        // First 's' jumps to the active session ("work").
        assert_eq!(
            send_key(&mut state, KeyCode::Char('s'), KeyModifiers::NONE),
            vec![]
        );
        // Second 's' advances to the empty session ("idle").
        assert_eq!(
            send_key(&mut state, KeyCode::Char('s'), KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:empty".to_owned(),
                    scope: ManageScope::Session,
                },
            })]
        );

        // 'S' wraps back around to the first session ("work").
        assert_eq!(
            send_key(&mut state, KeyCode::Char('S'), KeyModifiers::SHIFT),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Manage(ManageOp::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            })]
        );
    }

    #[test]
    fn reset_after_attach_clears_query_and_focuses_detached_or_newly_created_block() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        // User filtered before attaching.
        type_text(&mut state, "api");
        assert_eq!(state.match_count(), 1);

        // Detaching from [office] api clears the filter, focuses [office] api immediately,
        // and shows a refreshing status row until discovery finishes.
        state.reset_after_attach(
            Some(FocusTarget {
                server_name: "office".to_owned(),
                session_id: "session:2".to_owned(),
                block_id: "block:2".to_owned(),
            }),
            None,
        );
        assert_eq!(state.attach_input.text(), "");
        assert_eq!(state.match_count(), 2);
        let screen = render_text(&mut state, 80, 10).join("\n");
        assert!(screen.contains("Refreshing…"));

        // When discovery finishes with a new server order (office moved to index 0),
        // the detached block stays highlighted and the refreshing banner clears.
        let reordered_servers = test_servers(&["office", "local"]);
        let reordered_sessions = vec![
            SessionChoice {
                server_index: 0,
                server_name: "office".to_owned(),
                session_id: "session:2".to_owned(),
                label: "api".to_owned(),
            },
            SessionChoice {
                server_index: 1,
                server_name: "local".to_owned(),
                session_id: "session:1".to_owned(),
                label: "work".to_owned(),
            },
        ];
        let reordered_targets = vec![
            test_target(0, 0, "[office] api / 1 nvim", "session:2", "block:2"),
            test_target(1, 1, "[local] work / 1 zsh", "session:1", "block:1"),
        ];
        state.replace_listing(
            reordered_targets,
            reordered_sessions,
            reordered_servers,
            None,
        );
        let screen = render_text(&mut state, 80, 10).join("\n");
        assert!(!screen.contains("Refreshing…"));
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::Existing(0))]
        );

        // Detaching from a brand-new session that was not yet in the pre-attach list
        // focuses it as soon as discovery brings it in.
        state.reset_after_attach(
            Some(FocusTarget {
                server_name: "local".to_owned(),
                session_id: "session:new".to_owned(),
                block_id: "block:new".to_owned(),
            }),
            None,
        );
        let mut new_sessions = sessions;
        new_sessions.push(SessionChoice {
            server_index: 0,
            server_name: "local".to_owned(),
            session_id: "session:new".to_owned(),
            label: "scratch".to_owned(),
        });
        let mut new_targets = targets;
        new_targets.push(test_target(
            0,
            2,
            "[local] scratch / 1 zsh",
            "session:new",
            "block:new",
        ));
        state.replace_listing(new_targets, new_sessions, servers, None);
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::Existing(2))]
        );
    }

    #[test]
    fn user_navigation_during_refresh_overrides_pending_detach_focus() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        state.reset_after_attach(
            Some(FocusTarget {
                server_name: "office".to_owned(),
                session_id: "session:2".to_owned(),
                block_id: "block:2".to_owned(),
            }),
            None,
        );
        // User moves up to [local] work before refresh completes.
        assert_eq!(
            send_key(&mut state, KeyCode::Up, KeyModifiers::NONE),
            vec![]
        );

        state.replace_listing(targets, sessions, servers, None);
        // Selection stays on [local] work (index 0) instead of snapping back to [office] api.
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::Existing(0))]
        );
    }

    #[test]
    fn arrows_switch_tabs_and_wrap_at_both_ends() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets, sessions, servers);
        assert_eq!(state.view, AttachView::All);

        assert_eq!(
            send_key(&mut state, KeyCode::Right, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(
            send_key(&mut state, KeyCode::Right, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.view, AttachView::All);
        assert_eq!(
            send_key(&mut state, KeyCode::Left, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(
            send_key(&mut state, KeyCode::Left, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.view, AttachView::All);

        // Arrow keys move tabs, not the text cursor, so a query survives.
        type_text(&mut state, "api");
        assert_eq!(
            send_key(&mut state, KeyCode::Right, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.attach_input.text(), "api");
        assert_eq!(state.attach_input.cursor, 3);
    }

    #[test]
    fn ctrl_g_filters_to_agents_sorted_by_status_priority_and_preserves_ctrl_a() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets, sessions, servers);

        assert_eq!(state.match_count(), 8);
        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);

        // Excludes plain zsh (0); sorts blocked(6), error(5), working(4, 7), done(3), idle(2), none(1).
        assert_eq!(state.match_targets, vec![6, 5, 4, 7, 3, 2, 1]);

        // The tab bar lists both tabs.
        let rows = render_text(&mut state, 100, 12);
        assert!(rows[3].contains("Windows"));
        assert!(rows[3].contains("Agents"));

        // Ctrl-A still moves cursor to start of query instead of toggling Agents.
        type_text(&mut state, "claude");
        assert_eq!(
            send_key(&mut state, KeyCode::Char('a'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.attach_input.cursor, 0);
        // Typing at cursor 0 prepends to query.
        type_text(&mut state, "api ");
        assert_eq!(state.attach_input.text(), "api claude");
    }

    #[test]
    fn toggling_between_all_and_agents_preserves_highlighted_agent_and_esc_backs_out() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets, sessions, servers);

        // Toggle into Agents: blocked agent (index 6) is selected.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        // Move down to error agent (index 5).
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.match_targets[state.attach_selected], 5);

        // Esc from Agents returns to All view and keeps index 5 selected.
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.view, AttachView::All);
        assert_eq!(state.match_targets[state.attach_selected], 5);

        // Ctrl-G from All while highlighting an agent keeps it selected in Agents.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.match_targets[state.attach_selected], 5);

        // Ctrl-G back to All, then Esc from All cancels the picker.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(state.view, AttachView::All);
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![Effect::Quit]
        );
    }

    #[test]
    fn attach_and_detach_from_agents_view_returns_to_agents_view_and_refocuses() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers.clone());

        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        // Filter and attach to the blocked agent (index 6).
        type_text(&mut state, "blocked");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Attach(AttachSelection::Existing(6))]
        );

        // Detach returns to Agents view, clears query, and highlights block:blk.
        state.reset_after_attach(
            Some(FocusTarget {
                server_name: "office".to_owned(),
                session_id: "session:2".to_owned(),
                block_id: "block:blk".to_owned(),
            }),
            None,
        );
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.attach_input.text(), "");
        assert_eq!(state.match_targets[state.attach_selected], 6);

        // Background refresh updates block:blk from blocked -> working; it stays in Agents view
        // and stays highlighted even though its sorted rank moved behind error (index 5).
        let mut refreshed_targets = targets;
        refreshed_targets[6] = refreshed_targets[6]
            .clone()
            .with_status(ProgramState::Working, "working claude");
        state.replace_listing(refreshed_targets, sessions, servers, None);
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.match_targets, vec![5, 4, 6, 7, 3, 2, 1]);
        assert_eq!(state.match_targets[state.attach_selected], 6);
    }

    #[test]
    fn agents_view_handles_no_active_agents_and_manage_roundtrips() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);

        // Switch to Agents when no targets are agents.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);
        assert!(state.match_targets.is_empty());
        // Enter, Ctrl-R, Ctrl-K are no-ops when no agent row is available.
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));

        let rows = render_text(&mut state, 80, 12);
        assert!(rows.iter().any(|line| line.contains("No active agents")));
        assert!(rows[3].contains("Agents"));

        // Manage (rename) from Agents view returns to Agents view after Esc and refresh.
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets.clone(), sessions.clone(), servers);
        assert_eq!(
            send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(state.view, AttachView::Agents);
        assert!(matches!(state.mode, Mode::Attach));

        let renamed = Feedback {
            text: "Renamed window".to_owned(),
            is_error: false,
        };
        state.refresh(renamed, |app| {
            app.targets = targets;
            app.sessions = sessions;
        });
        assert_eq!(state.view, AttachView::Agents);
    }

    #[test]
    fn ctrl_f_opens_forwards_mode_from_attach() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);

        assert_eq!(
            send_key(&mut state, KeyCode::Char('f'), KeyModifiers::CONTROL),
            vec![Effect::OpenForwards(ForwardsTarget {
                server_index: 0,
                session_id: "session:1".to_owned(),
                session_label: "work".to_owned(),
                block_id: Some("block:1".to_owned()),
            })]
        );

        // Moving to the second target emits its server/session/block.
        assert!(matches!(state.mode, Mode::Forwards(_)));
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('f'), KeyModifiers::CONTROL),
            vec![Effect::OpenForwards(ForwardsTarget {
                server_index: 1,
                session_id: "session:2".to_owned(),
                session_label: "api".to_owned(),
                block_id: Some("block:2".to_owned()),
            })]
        );
    }

    #[test]
    fn forwards_mode_keybindings() {
        use crate::forward::tunnel::{ForwardEntry, ForwardState};
        use crate::session::ListeningPort;

        let (targets, sessions, servers) = sample_fixture();
        let mut state = App::new(targets, sessions, servers);

        let mut view = ForwardsView::new(
            0,
            "local".to_owned(),
            "session:1".to_owned(),
            "work".to_owned(),
            Some("block:1".to_owned()),
        );
        let fwd = ForwardEntry {
            server: Some("local".to_owned()),
            session_id: "session:1".to_owned(),
            session_label: "work".to_owned(),
            block_id: "block:fwd1".to_owned(),
            state: ForwardState::Active,
            flavor: crate::session::TunnelFlavor::Dial,
            ssh_agent: false,
            client: Some("laptop".to_owned()),
            listen: Some("127.0.0.1:8080".to_owned()),
            connect: Some("127.0.0.1:3000".to_owned()),
            connections: 1,
            owned_locally: true,
        };
        let port = ListeningPort {
            port: 5173,
            address: "127.0.0.1".to_owned(),
            protocol: "tcp".to_owned(),
            pid: Some(42),
            process_label: Some("vite".to_owned()),
        };
        view.apply_loaded(vec![fwd], vec![port.clone()], None);
        state.mode = Mode::Forwards(Box::new(view));

        // Row 0 is the active dial forward: 'o' emits OpenForward, 'd' and Ctrl-K emit CloseForward.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('o'), KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::OpenForward {
                listen_addr: "127.0.0.1:8080".to_owned(),
            })]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('d'), KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::CloseForward {
                session_id: "session:1".to_owned(),
                block_id: "block:fwd1".to_owned(),
            })]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('k'), KeyModifiers::CONTROL),
            vec![Effect::Forward(ForwardsAction::CloseForward {
                session_id: "session:1".to_owned(),
                block_id: "block:fwd1".to_owned(),
            })]
        );

        // Move down to row 1 (detected listening port): Enter forwards, 'o' forwards & opens browser.
        assert_eq!(
            send_key(&mut state, KeyCode::Down, KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::ForwardPort {
                port: port.clone(),
                open_browser: false,
            })]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('o'), KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::ForwardPort {
                port,
                open_browser: true,
            })]
        );

        // 'a' toggles ssh-agent, 'r' refreshes.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('a'), KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::ToggleSshAgent)]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('r'), KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::Refresh)]
        );

        // 'n' opens custom input; Esc cancels it without leaving Mode::Forwards.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::NONE),
            vec![]
        );
        type_text(&mut state, "9000:localhost:4000");
        assert_eq!(
            send_key(&mut state, KeyCode::Esc, KeyModifiers::NONE),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Forwards(_)));

        // Ctrl-N also opens custom input; typing + Enter emits StartCustom.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::CONTROL),
            vec![]
        );
        type_text(&mut state, "8080:localhost:3000");
        assert_eq!(
            send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE),
            vec![Effect::Forward(ForwardsAction::StartCustom {
                raw_spec: "8080:localhost:3000".to_owned(),
            })]
        );

        // Ctrl-C still cancels the picker immediately.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL),
            vec![Effect::Quit]
        );

        // Detach key (Ctrl-\) inside custom input cancels input without leaving Mode::Forwards.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('n'), KeyModifiers::NONE),
            vec![]
        );
        assert_eq!(
            send_key(&mut state, KeyCode::Char('\\'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Forwards(_)));

        // Detach key (Ctrl-\) in Mode::Forwards returns to Mode::Attach instead of quitting.
        assert_eq!(
            send_key(&mut state, KeyCode::Char('\\'), KeyModifiers::CONTROL),
            vec![]
        );
        assert!(matches!(state.mode, Mode::Attach));
    }

    #[test]
    fn rename_scope_step_supports_s_w_b_shortcuts_and_step_two_types_them() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = App::new(targets, sessions, servers);
        send_key(&mut state, KeyCode::Down, KeyModifiers::NONE);
        send_key(&mut state, KeyCode::Char('r'), KeyModifiers::CONTROL);

        // 'w' selects Window, 's' selects Session, 'b' selects Block in step 1.
        send_key(&mut state, KeyCode::Char('w'), KeyModifiers::NONE);
        let listing = state.prepare(Rect::new(0, 0, 100, 18)).expect("listing");
        let dialog = listing.dialog.expect("dialog");
        assert!(matches!(
            dialog.choices[dialog.selected.expect("selected")]
                .target
                .scope,
            ManageScope::Window(_)
        ));

        send_key(&mut state, KeyCode::Char('s'), KeyModifiers::NONE);
        let listing = state.prepare(Rect::new(0, 0, 100, 18)).expect("listing");
        let dialog = listing.dialog.expect("dialog");
        assert_eq!(
            dialog.choices[dialog.selected.expect("selected")]
                .target
                .scope,
            ManageScope::Session
        );

        send_key(&mut state, KeyCode::Char('b'), KeyModifiers::NONE);
        let listing = state.prepare(Rect::new(0, 0, 100, 18)).expect("listing");
        let dialog = listing.dialog.expect("dialog");
        assert!(matches!(
            dialog.choices[dialog.selected.expect("selected")]
                .target
                .scope,
            ManageScope::Block(_)
        ));

        // Step 2 treats s/w/b as literal text.
        send_key(&mut state, KeyCode::Enter, KeyModifiers::NONE);
        send_key(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        type_text(&mut state, "swb");
        let Mode::Rename {
            input: Some(input), ..
        } = &state.mode
        else {
            panic!("expected rename step two");
        };
        assert_eq!(input.text(), "swb");
    }

    #[test]
    fn empty_filter_match_shows_clear_hint_for_current_tab() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = App::new(targets, sessions, servers);

        type_text(&mut state, "zzzz-no-match");
        let text = render_text(&mut state, 80, 12).join("\n");
        assert!(
            text.contains("No matching windows — press Ctrl-U to clear filter"),
            "{text}"
        );

        // Switching to agents keeps the query and updates the tab noun.
        send_key(&mut state, KeyCode::Char('g'), KeyModifiers::CONTROL);
        let text = render_text(&mut state, 80, 12).join("\n");
        assert!(
            text.contains("No matching agents — press Ctrl-U to clear filter"),
            "{text}"
        );

        // Ctrl-U clears the query and restores matching rows.
        send_key(&mut state, KeyCode::Char('u'), KeyModifiers::CONTROL);
        let text = render_text(&mut state, 80, 12).join("\n");
        assert!(!text.contains("No matching"), "{text}");
    }
}
