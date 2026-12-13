use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyModifiers};
use fuzzy_matcher::{FuzzyMatcher, skim::SkimMatcherV2};
use unicode_width::UnicodeWidthChar;

use super::ServerDiscoveryEvent;
use super::forwards::{ForwardsAction, ForwardsKeyResult, ForwardsView};
use super::keys::{is_ctrl_c, is_detach_key, is_quit_key};
use super::model::{ManageScope, ManageTarget, SessionChoice, Target, TargetKey};
use crate::config::{DetachKey, PickerLayout};
use crate::forward::tunnel::ForwardEntry;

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

pub(super) enum StepEvent {
    Cancel,
    Selected(Selection),
    Discovery(ServerDiscoveryEvent),
    DiscoveryFinished,
    FlushPending,
    AutoRefresh,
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
pub(super) enum Selection {
    Attach(AttachSelection),
    Rename {
        target: ManageTarget,
        label: String,
    },
    Kill {
        target: ManageTarget,
    },
    OpenForwards {
        server_index: usize,
        session_id: String,
        session_label: String,
        block_id: Option<String>,
    },
    Forwards(ForwardsAction),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome {
    Cancel,
    Selected(Selection),
}

impl From<Outcome> for StepEvent {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Cancel => Self::Cancel,
            Outcome::Selected(selection) => Self::Selected(selection),
        }
    }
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

pub(super) enum Mode {
    Attach,
    NewSession {
        server_index: usize,
        first: usize,
        input: TextInput,
    },
    NewWindow {
        session_index: usize,
        first: usize,
        input: TextInput,
    },
    /// Two steps: the tree of scopes to pick from, then the name itself.
    /// `input` is `Some` while the name box is open, and the list keeps its
    /// selection underneath so Esc can step back to it.
    Rename {
        choices: Vec<ManageChoice>,
        selected: usize,
        first: usize,
        input: Option<TextInput>,
    },
    Kill {
        choices: Vec<ManageChoice>,
        selected: usize,
        first: usize,
    },
    Forwards(Box<ForwardsView>),
}

pub(super) struct PickerState {
    pub(super) targets: Vec<Target>,
    pub(super) sessions: Vec<SessionChoice>,
    pub(super) servers: Vec<String>,
    labels: Vec<String>,
    matcher: SkimMatcherV2,
    pub(super) attach_input: TextInput,
    pub(super) matches: Vec<(usize, Vec<usize>)>,
    pub(super) attach_selected: usize,
    pub(super) attach_first: usize,
    pub(super) attach_tree_first: usize,
    pub(super) view: AttachView,
    pub(super) layout: PickerLayout,
    pub(super) mode: Mode,
    pub(super) feedback: Option<Feedback>,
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
}

impl PickerState {
    pub(super) fn new(
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Vec<String>,
    ) -> Self {
        let labels = targets.iter().map(Target::search_text).collect();
        let mut state = Self {
            targets,
            sessions,
            servers,
            labels,
            matcher: SkimMatcherV2::default(),
            attach_input: TextInput::default(),
            matches: Vec::new(),
            attach_selected: 0,
            attach_first: 0,
            attach_tree_first: 0,
            view: AttachView::All,
            layout: PickerLayout::default(),
            mode: Mode::Attach,
            feedback: None,
            discovery_warnings: Vec::new(),
            pending_focus: None,
            refreshing: false,
            loading: Vec::new(),
            loading_is_refresh: false,
            active_forwards_count: 0,
            forwards: Vec::new(),
            detach_key: DetachKey::default(),
        };
        state.recompute_matches();
        state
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
        self.recompute_matches();
        if let Some((prev_server, prev_key)) = prev
            && let Some(pos) = self.matches.iter().position(|&(index, _)| {
                let target = &self.targets[index];
                self.is_on_server(target, &prev_server) && prev_key.matches_block(target)
            })
        {
            self.attach_selected = pos;
        }
    }

    pub(super) fn is_attach_mode(&self) -> bool {
        matches!(self.mode, Mode::Attach)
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
        self.recompute_matches();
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
    pub(super) fn apply_server_update(
        &mut self,
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Vec<String>,
        warning: Option<String>,
        still_loading: bool,
    ) {
        self.update_entries(targets, sessions, Some(servers), still_loading);
        if let Some(warning) = warning {
            self.discovery_warnings.push(warning);
        }
    }

    /// Applies a full server-discovery refresh while preserving the user's
    /// active filter query and selection (or focusing `pending_focus` if the
    /// user has not navigated since returning from attach).
    #[cfg(test)]
    pub(super) fn apply_discovery(
        &mut self,
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Vec<String>,
        warning: Option<Feedback>,
    ) {
        self.update_entries(targets, sessions, Some(servers), false);
        self.loading.clear();
        self.refreshing = false;
        if self.feedback.is_none() {
            self.feedback = warning;
        }
    }

    pub(super) fn refresh(
        &mut self,
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        feedback: Feedback,
    ) {
        self.pending_focus = None;
        self.discovery_warnings.clear();
        self.mode = Mode::Attach;
        let still_loading = !self.loading.is_empty();
        self.update_entries(targets, sessions, None, still_loading);
        self.feedback = Some(feedback);
    }

    fn update_entries(
        &mut self,
        targets: Vec<Target>,
        sessions: Vec<SessionChoice>,
        servers: Option<Vec<String>>,
        still_loading: bool,
    ) {
        let prev = self.selected_identity();
        let prev_selected = self.attach_selected;
        let prev_first = self.attach_first;
        let prev_tree_first = self.attach_tree_first;

        self.targets = targets;
        self.sessions = sessions;
        if let Some(servers) = servers {
            self.servers = servers;
        }
        self.labels = self.targets.iter().map(Target::search_text).collect();
        self.recompute_matches();
        self.attach_first = prev_first;
        self.attach_tree_first = prev_tree_first;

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
                if let Some(pos) = self.matches.iter().position(|&(index, _)| {
                    let target = &self.targets[index];
                    self.is_on_server(target, &prev_server) && prev_key.matches_block(target)
                }) {
                    self.attach_selected = pos;
                } else if let Some(pos) = self.matches.iter().position(|&(index, _)| {
                    let target = &self.targets[index];
                    self.is_on_server(target, &prev_server) && prev_key.matches_window(target)
                }) {
                    self.attach_selected = pos;
                } else if !self.matches.is_empty() {
                    self.attach_selected = prev_selected.min(self.matches.len() - 1);
                }
            } else if !self.matches.is_empty() {
                self.attach_selected = prev_selected.min(self.matches.len() - 1);
            }
        }

        if !still_loading {
            self.refreshing = false;
        }
    }

    fn is_on_server(&self, target: &Target, server_name: &str) -> bool {
        self.servers
            .get(target.server_index)
            .is_some_and(|name| name == server_name)
    }

    fn selected_identity(&self) -> Option<(String, TargetKey)> {
        let &(index, _) = self.matches.get(self.attach_selected)?;
        let target = &self.targets[index];
        let server = self.servers.get(target.server_index)?.clone();
        Some((server, target.key()))
    }

    fn find_focus_target(&self, focus: &FocusTarget) -> Option<usize> {
        self.matches.iter().position(|&(index, _)| {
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
        self.recompute_matches();
        if let Some((prev_server, prev_key)) = prev
            && let Some(pos) = self.matches.iter().position(|&(index, _)| {
                let target = &self.targets[index];
                self.is_on_server(target, &prev_server) && prev_key.matches_block(target)
            })
        {
            self.attach_selected = pos;
        }
    }

    fn recompute_matches(&mut self) {
        let pattern = self.attach_input.text();
        let agents_only = self.view == AttachView::Agents;
        let mut ranked: Vec<_> = self
            .labels
            .iter()
            .enumerate()
            .filter(|&(index, _)| !agents_only || self.targets[index].is_agent())
            .filter_map(|(index, label)| {
                self.matcher
                    .fuzzy_indices(label, &pattern)
                    .map(|(score, indices)| {
                        let status_rank = if agents_only {
                            self.targets[index].status_rank()
                        } else {
                            0
                        };
                        (Reverse(score), status_rank, index, indices)
                    })
            })
            .collect();
        if agents_only && self.layout == PickerLayout::Tree && pattern.is_empty() {
            // Group by host and session for the tree view while floating the
            // highest-priority host, session, and agent to the top.
            let mut host_rank: HashMap<usize, u8> = HashMap::new();
            let mut session_rank: HashMap<usize, u8> = HashMap::new();
            for &(_, status_rank, index, _) in &ranked {
                let target = &self.targets[index];
                host_rank
                    .entry(target.server_index)
                    .and_modify(|rank| *rank = (*rank).min(status_rank))
                    .or_insert(status_rank);
                session_rank
                    .entry(target.session_index)
                    .and_modify(|rank| *rank = (*rank).min(status_rank))
                    .or_insert(status_rank);
            }
            ranked.sort_unstable_by_key(|&(_, status_rank, index, _)| {
                let target = &self.targets[index];
                (
                    host_rank[&target.server_index],
                    target.server_index,
                    session_rank[&target.session_index],
                    target.session_index,
                    status_rank,
                    index,
                )
            });
        } else {
            ranked.sort_unstable_by_key(|&(score, status_rank, index, _)| {
                (score, status_rank, index)
            });
        }
        self.matches = ranked
            .into_iter()
            .map(|(_, _, index, indices)| (index, indices))
            .collect();
        self.attach_selected = 0;
        self.attach_first = 0;
        self.attach_tree_first = 0;
    }

    fn default_server_index(&self) -> usize {
        self.matches
            .get(self.attach_selected)
            .map(|&(index, _)| self.targets[index].server_index)
            .unwrap_or(0)
    }

    fn default_session_index(&self) -> usize {
        self.matches
            .get(self.attach_selected)
            .map(|&(index, _)| self.targets[index].session_index)
            .unwrap_or(0)
    }

    fn open_forwards_selection(&self) -> Option<Selection> {
        if let Some(&(target_index, _)) = self.matches.get(self.attach_selected) {
            let target = &self.targets[target_index];
            let session_label = self
                .sessions
                .get(target.session_index)
                .map(|s| s.label.clone())
                .unwrap_or_else(|| target.session_id.clone());
            return Some(Selection::OpenForwards {
                server_index: target.server_index,
                session_id: target.session_id.clone(),
                session_label,
                block_id: Some(target.block_id.clone()),
            });
        }
        let session = self.sessions.first()?;
        Some(Selection::OpenForwards {
            server_index: session.server_index,
            session_id: session.session_id.clone(),
            session_label: session.label.clone(),
            block_id: None,
        })
    }

    fn session_counts(&self, session_index: usize) -> (usize, usize) {
        let mut windows = HashSet::new();
        let mut blocks = 0;
        for target in &self.targets {
            if target.session_index == session_index {
                windows.insert(target.window_id.as_str());
                blocks += 1;
            }
        }
        (windows.len(), blocks)
    }

    fn build_manage_choices(&self, for_kill: bool) -> Option<(Vec<ManageChoice>, usize)> {
        if self.sessions.is_empty() {
            return None;
        }
        if self.targets.is_empty() {
            let choices = self
                .sessions
                .iter()
                .map(|session| ManageChoice {
                    target: ManageTarget {
                        server_index: session.server_index,
                        session_id: session.session_id.clone(),
                        scope: ManageScope::Session,
                    },
                    server_name: session.server_name.clone(),
                    display: session.display_name(),
                    leaf_label: session.label.clone(),
                    detail: "(no windows)".to_owned(),
                    initial_label: session.label.clone(),
                })
                .collect();
            return Some((choices, 0));
        }

        let &(target_index, _) = self.matches.get(self.attach_selected)?;
        let target = &self.targets[target_index];
        let session = &self.sessions[target.session_index];
        let session_display = session.display_name();
        let (win_count, blk_count) = self.session_counts(target.session_index);

        let session_detail = if for_kill {
            format!(
                "({win_count} {}, {blk_count} {})",
                plural(win_count, "window", "windows"),
                plural(blk_count, "block", "blocks"),
            )
        } else {
            String::new()
        };

        let window_leaf = match &target.window_label {
            Some(label) => format!("{} {label}", target.window_number),
            None => target.window_number.to_string(),
        };
        let window_display = format!("{session_display} / {window_leaf}");
        let window_detail = if for_kill {
            format!(
                "({} {})",
                target.window_block_count,
                plural(target.window_block_count, "block", "blocks"),
            )
        } else {
            String::new()
        };

        let block_index_text = if target.window_block_count > 1 {
            format!("{}.{}", target.window_number, target.block_number)
        } else {
            target.window_number.to_string()
        };
        let block_name = target
            .block_label
            .as_deref()
            .or(target.process.as_deref())
            .or((!target.block_raw_label.is_empty()).then_some(target.block_raw_label.as_str()));
        let block_leaf = match block_name {
            Some(name) => format!("{block_index_text} {name}"),
            None => block_index_text,
        };
        let block_display = format!("{session_display} / {block_leaf}");
        let block_detail = if for_kill && target.window_block_count == 1 {
            "(closes window)".to_owned()
        } else {
            String::new()
        };

        let mut choices = vec![
            ManageChoice {
                target: ManageTarget {
                    server_index: target.server_index,
                    session_id: target.session_id.clone(),
                    scope: ManageScope::Session,
                },
                server_name: session.server_name.clone(),
                display: session_display,
                leaf_label: session.label.clone(),
                detail: session_detail,
                initial_label: session.label.clone(),
            },
            ManageChoice {
                target: ManageTarget {
                    server_index: target.server_index,
                    session_id: target.session_id.clone(),
                    scope: ManageScope::Window(target.window_id.clone()),
                },
                server_name: session.server_name.clone(),
                display: window_display,
                leaf_label: window_leaf,
                detail: window_detail,
                initial_label: target.window_label.clone().unwrap_or_default(),
            },
            ManageChoice {
                target: ManageTarget {
                    server_index: target.server_index,
                    session_id: target.session_id.clone(),
                    scope: ManageScope::Block(target.block_id.clone()),
                },
                server_name: session.server_name.clone(),
                display: block_display,
                leaf_label: block_leaf,
                detail: block_detail,
                initial_label: target.block_label.clone().unwrap_or_default(),
            },
        ];

        // Also include any empty sessions so they remain manageable even when
        // other sessions have open windows. Keep empty sessions on the target's
        // server right after it so each host stays under a single tree header.
        let mut same_server_empty = Vec::new();
        let mut other_server_empty = Vec::new();
        for (idx, other) in self.sessions.iter().enumerate() {
            if idx == target.session_index {
                continue;
            }
            if !self.targets.iter().any(|t| t.session_index == idx) {
                let choice = ManageChoice {
                    target: ManageTarget {
                        server_index: other.server_index,
                        session_id: other.session_id.clone(),
                        scope: ManageScope::Session,
                    },
                    server_name: other.server_name.clone(),
                    display: other.display_name(),
                    leaf_label: other.label.clone(),
                    detail: "(no windows)".to_owned(),
                    initial_label: other.label.clone(),
                };
                if other.server_index == target.server_index {
                    same_server_empty.push(choice);
                } else {
                    other_server_empty.push(choice);
                }
            }
        }
        choices.extend(same_server_empty);
        choices.extend(other_server_empty);

        let default_selected = if target.window_block_count > 1 { 2 } else { 1 };
        Some((choices, default_selected))
    }

    pub(super) fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Option<Outcome> {
        self.feedback = None;
        self.discovery_warnings.clear();
        self.pending_focus = None;
        if matches!(self.mode, Mode::Forwards(_)) {
            if is_ctrl_c(code, modifiers) {
                return Some(Outcome::Cancel);
            }
            if is_detach_key(code, modifiers, self.detach_key) {
                if let Mode::Forwards(view) = &mut self.mode {
                    if view.custom_input.is_some() {
                        view.custom_input = None;
                    } else {
                        self.mode = Mode::Attach;
                    }
                }
                return None;
            }
        } else if is_quit_key(code, modifiers, self.detach_key) {
            return Some(Outcome::Cancel);
        }
        match &mut self.mode {
            Mode::Attach => match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    if self.view == AttachView::Agents {
                        self.set_view(AttachView::All);
                        None
                    } else {
                        Some(Outcome::Cancel)
                    }
                }
                (KeyCode::Char('g'), KeyModifiers::CONTROL) => {
                    let next = match self.view {
                        AttachView::All => AttachView::Agents,
                        AttachView::Agents => AttachView::All,
                    };
                    self.set_view(next);
                    None
                }
                (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                    self.set_layout(self.layout.toggle());
                    None
                }
                (KeyCode::Left, _) => {
                    self.set_view(self.view.step(false));
                    None
                }
                (KeyCode::Right, _) => {
                    self.set_view(self.view.step(true));
                    None
                }
                (KeyCode::Enter, _) if !self.matches.is_empty() => {
                    Some(Outcome::Selected(Selection::Attach(
                        AttachSelection::Existing(self.matches[self.attach_selected].0),
                    )))
                }
                (KeyCode::Char('n'), KeyModifiers::CONTROL) if !self.servers.is_empty() => {
                    let server_index = self.default_server_index();
                    self.mode = Mode::NewSession {
                        server_index,
                        first: 0,
                        input: TextInput::default(),
                    };
                    None
                }
                (KeyCode::Char('t'), KeyModifiers::CONTROL) if !self.sessions.is_empty() => {
                    let session_index = self.default_session_index();
                    self.mode = Mode::NewWindow {
                        session_index,
                        first: 0,
                        input: TextInput::default(),
                    };
                    None
                }
                (KeyCode::Char('r'), KeyModifiers::CONTROL) => {
                    if let Some((choices, selected)) = self.build_manage_choices(false) {
                        self.mode = Mode::Rename {
                            choices,
                            selected,
                            first: 0,
                            input: None,
                        };
                    }
                    None
                }
                (KeyCode::Char('k'), KeyModifiers::CONTROL) => {
                    if let Some((choices, selected)) = self.build_manage_choices(true) {
                        self.mode = Mode::Kill {
                            choices,
                            selected,
                            first: 0,
                        };
                    }
                    None
                }
                (KeyCode::Char('f'), KeyModifiers::CONTROL) => {
                    self.open_forwards_selection().map(Outcome::Selected)
                }
                (KeyCode::Up | KeyCode::BackTab, _) if !self.matches.is_empty() => {
                    step_selection(&mut self.attach_selected, self.matches.len(), false);
                    None
                }
                (KeyCode::Down | KeyCode::Tab, _) if !self.matches.is_empty() => {
                    step_selection(&mut self.attach_selected, self.matches.len(), true);
                    None
                }
                _ => {
                    if self.attach_input.handle_key(code, modifiers) == EditOutcome::Changed {
                        self.recompute_matches();
                    }
                    None
                }
            },
            Mode::NewSession {
                server_index,
                input,
                ..
            } => match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    self.mode = Mode::Attach;
                    None
                }
                (KeyCode::Enter, _) => Some(Outcome::Selected(Selection::Attach(
                    AttachSelection::NewSession {
                        server_index: *server_index,
                        label: input.trimmed_non_empty(),
                    },
                ))),
                (KeyCode::Char('t'), KeyModifiers::CONTROL) if !self.sessions.is_empty() => {
                    let chosen_server = *server_index;
                    let session_index = self
                        .sessions
                        .iter()
                        .position(|session| session.server_index == chosen_server)
                        .unwrap_or_else(|| self.default_session_index());
                    self.mode = Mode::NewWindow {
                        session_index,
                        first: 0,
                        input: TextInput::default(),
                    };
                    None
                }
                (KeyCode::Up | KeyCode::BackTab, _) if self.servers.len() > 1 => {
                    step_selection(server_index, self.servers.len(), false);
                    None
                }
                (KeyCode::Down | KeyCode::Tab, _) if self.servers.len() > 1 => {
                    step_selection(server_index, self.servers.len(), true);
                    None
                }
                _ => {
                    input.handle_key(code, modifiers);
                    None
                }
            },
            Mode::NewWindow {
                session_index,
                first,
                input,
            } => match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    self.mode = Mode::Attach;
                    None
                }
                (KeyCode::Char('v'), KeyModifiers::CONTROL) => {
                    self.layout = self.layout.toggle();
                    *first = 0;
                    None
                }
                (KeyCode::Enter, _) => Some(Outcome::Selected(Selection::Attach(
                    AttachSelection::NewWindow {
                        session_index: *session_index,
                        label: input.trimmed_non_empty(),
                    },
                ))),
                (KeyCode::Char('n'), KeyModifiers::CONTROL) if !self.servers.is_empty() => {
                    let server_index = self.sessions[*session_index].server_index;
                    self.mode = Mode::NewSession {
                        server_index,
                        first: 0,
                        input: TextInput::default(),
                    };
                    None
                }
                (KeyCode::Up | KeyCode::BackTab, _) if self.sessions.len() > 1 => {
                    step_selection(session_index, self.sessions.len(), false);
                    None
                }
                (KeyCode::Down | KeyCode::Tab, _) if self.sessions.len() > 1 => {
                    step_selection(session_index, self.sessions.len(), true);
                    None
                }
                _ => {
                    input.handle_key(code, modifiers);
                    None
                }
            },
            Mode::Rename {
                choices,
                selected,
                input,
                ..
            } => match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    if input.is_some() {
                        *input = None;
                    } else {
                        self.mode = Mode::Attach;
                    }
                    None
                }
                (KeyCode::Enter, _) => match input {
                    Some(input) => {
                        let target = choices[*selected].target.clone();
                        let label = input.text().trim().to_owned();
                        Some(Outcome::Selected(Selection::Rename { target, label }))
                    }
                    None => {
                        *input = Some(TextInput::from_text(&choices[*selected].initial_label));
                        None
                    }
                },
                (KeyCode::Up | KeyCode::BackTab, _) if input.is_none() && choices.len() > 1 => {
                    step_selection(selected, choices.len(), false);
                    None
                }
                (KeyCode::Down | KeyCode::Tab, _) if input.is_none() && choices.len() > 1 => {
                    step_selection(selected, choices.len(), true);
                    None
                }
                _ => {
                    if let Some(input) = input {
                        input.handle_key(code, modifiers);
                    }
                    None
                }
            },
            Mode::Kill {
                choices, selected, ..
            } => match (code, modifiers) {
                (KeyCode::Esc, _) => {
                    self.mode = Mode::Attach;
                    None
                }
                (KeyCode::Char('n' | 'N'), mods)
                    if mods.difference(KeyModifiers::SHIFT).is_empty() =>
                {
                    self.mode = Mode::Attach;
                    None
                }
                (KeyCode::Enter, _) => Some(Outcome::Selected(Selection::Kill {
                    target: choices[*selected].target.clone(),
                })),
                (KeyCode::Char('y' | 'Y'), mods)
                    if mods.difference(KeyModifiers::SHIFT).is_empty() =>
                {
                    Some(Outcome::Selected(Selection::Kill {
                        target: choices[*selected].target.clone(),
                    }))
                }
                (KeyCode::Char('s' | 'S'), mods)
                    if mods.difference(KeyModifiers::SHIFT).is_empty() =>
                {
                    let next = if matches!(choices[*selected].target.scope, ManageScope::Session) {
                        choices[*selected + 1..]
                            .iter()
                            .position(|c| matches!(c.target.scope, ManageScope::Session))
                            .map(|offset| *selected + 1 + offset)
                            .or_else(|| {
                                choices
                                    .iter()
                                    .position(|c| matches!(c.target.scope, ManageScope::Session))
                            })
                    } else {
                        choices
                            .iter()
                            .position(|c| matches!(c.target.scope, ManageScope::Session))
                    };
                    if let Some(pos) = next {
                        *selected = pos;
                    }
                    None
                }
                (KeyCode::Char('w' | 'W'), mods)
                    if mods.difference(KeyModifiers::SHIFT).is_empty() =>
                {
                    if let Some(pos) = choices
                        .iter()
                        .position(|c| matches!(c.target.scope, ManageScope::Window(_)))
                    {
                        *selected = pos;
                    }
                    None
                }
                (KeyCode::Char('b' | 'B'), mods)
                    if mods.difference(KeyModifiers::SHIFT).is_empty() =>
                {
                    if let Some(pos) = choices
                        .iter()
                        .position(|c| matches!(c.target.scope, ManageScope::Block(_)))
                    {
                        *selected = pos;
                    }
                    None
                }
                (KeyCode::Up | KeyCode::BackTab, _) if choices.len() > 1 => {
                    step_selection(selected, choices.len(), false);
                    None
                }
                (KeyCode::Down | KeyCode::Tab, _) if choices.len() > 1 => {
                    step_selection(selected, choices.len(), true);
                    None
                }
                _ => None,
            },
            Mode::Forwards(view) => match view.handle_key(code, modifiers) {
                ForwardsKeyResult::Handled => None,
                ForwardsKeyResult::ExitToAttach => {
                    self.mode = Mode::Attach;
                    None
                }
                ForwardsKeyResult::Action(action) => {
                    Some(Outcome::Selected(Selection::Forwards(action)))
                }
            },
        }
    }
}

fn step_selection(selected: &mut usize, len: usize, forward: bool) {
    if forward {
        *selected = (*selected + 1) % len;
    } else {
        *selected = (*selected + len - 1) % len;
    }
}

fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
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
pub(super) fn type_text(state: &mut PickerState, text: &str) {
    for ch in text.chars() {
        assert_eq!(
            state.handle_key(KeyCode::Char(ch), KeyModifiers::NONE),
            None
        );
    }
}

#[cfg(test)]
pub(super) fn sample_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<String>) {
    use crate::picker::model::test_target;

    let servers = vec!["local".to_owned(), "office".to_owned()];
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
pub(super) fn split_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<String>) {
    use crate::picker::model::test_target_full;

    let servers = vec!["local".to_owned()];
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
    use crate::picker::model::{ProgramState, test_target};
    use crate::picker::view::{render_rows, render_text, row_selected, row_texts};

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    fn agents_fixture() -> (Vec<Target>, Vec<SessionChoice>, Vec<String>) {
        let servers = vec!["local".to_owned(), "office".to_owned()];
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
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        // Highlight [office] api, then press Ctrl-N: office (index 1) is pre-selected.
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::CONTROL),
            None
        );
        // Tab wraps to local (index 0); type a name with surrounding spaces.
        assert_eq!(state.handle_key(KeyCode::Tab, KeyModifiers::NONE), None);
        type_text(&mut state, "  scratch  ");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::NewSession {
                    server_index: 0,
                    label: Some("scratch".to_owned()),
                }
            )))
        );

        // Blank or whitespace-only name produces None (default Rex label).
        let mut state = PickerState::new(targets, sessions, servers);
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "   ");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::NewSession {
                    server_index: 1,
                    label: None,
                }
            )))
        );
    }

    #[test]
    fn ctrl_t_creates_new_window_in_highlighted_or_cycled_session() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        // Highlight [office] api, then press Ctrl-T: session 1 is pre-selected.
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "logs");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::NewWindow {
                    session_index: 1,
                    label: Some("logs".to_owned()),
                }
            )))
        );

        // Can cycle to another session and submit empty name for default label.
        let mut state = PickerState::new(targets, sessions, servers);
        assert_eq!(
            state.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::NewWindow {
                    session_index: 1,
                    label: None,
                }
            )))
        );
    }

    #[test]
    fn esc_returns_to_attach_preserving_query_and_ctrl_c_cancels_from_any_mode() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        type_text(&mut state, "api");
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "temp");
        // Esc backs out to Attach without cancelling the picker.
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::Existing(1)
            )))
        );

        // Ctrl-C cancels immediately even inside NewWindow mode.
        assert_eq!(
            state.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(Outcome::Cancel)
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
                let mut state =
                    PickerState::new(targets.clone(), sessions.clone(), servers.clone());
                if let Some(key) = enter_mode {
                    assert_eq!(state.handle_key(key, KeyModifiers::CONTROL), None);
                }
                assert_eq!(
                    state.handle_key(detach_key, KeyModifiers::CONTROL),
                    Some(Outcome::Cancel),
                    "expected {detach_key:?} to cancel in mode {enter_mode:?}"
                );
            }
        }
    }

    #[test]
    fn empty_server_allows_ctrl_n_and_ignores_ctrl_t() {
        let servers = vec!["local".to_owned()];
        let mut state = PickerState::new(Vec::new(), Vec::new(), servers);

        // Ctrl-T, Ctrl-R, Ctrl-K are ignored when there are no sessions.
        assert_eq!(
            state.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));

        // Render empty state cleanly.
        let screen = render_text(&mut state, 80, 10).join("\n");
        assert!(screen.contains("No sessions yet"));
        assert!(screen.contains("Ctrl-N"));

        // Ctrl-N creates a session on the sole reachable server.
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "dev");
        let rows = render_rows(&mut state, 80, 14);
        let new_screen = row_texts(&rows).join("\n");
        assert!(new_screen.contains("New session"));
        assert!(new_screen.contains("  [local]"));
        assert!(new_screen.contains("dev"));
        assert!(row_selected(&rows, "[local]"));

        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::NewSession {
                    server_index: 0,
                    label: Some("dev".to_owned()),
                }
            )))
        );
    }

    #[test]
    fn switching_between_new_session_and_new_window_preserves_context() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        // Open NewSession on local (index 0), move to office (index 1), then press Ctrl-T.
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('t'), KeyModifiers::CONTROL),
            None
        );
        // Should land on office's session (index 1).
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::NewWindow {
                    session_index: 1,
                    label: None,
                }
            )))
        );
    }

    #[test]
    fn ctrl_r_picks_a_scope_then_asks_for_the_new_name() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        // Step one is a tree of scopes with no name box, whichever layout the
        // list behind it uses.
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        let screen = render_text(&mut state, 100, 18).join("\n");
        assert!(screen.contains("[local]"), "{screen}");
        assert!(screen.contains("Enter name"), "{screen}");
        assert!(!screen.contains("Name:"), "{screen}");
        // Esc leaves the list without renaming anything.
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Attach));

        // Split row 2.1 defaults to Block scope; Up moves to its Window ("dev")
        // without opening the name box.
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.handle_key(KeyCode::Up, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Rename { input: None, .. }));

        // Enter opens the second step, pre-filled from the picked scope.
        assert_eq!(state.handle_key(KeyCode::Enter, KeyModifiers::NONE), None);
        let screen = render_text(&mut state, 100, 18).join("\n");
        assert!(screen.contains("Rename window"), "{screen}");
        assert!(screen.contains("Name: dev"), "{screen}");
        assert!(screen.contains("Esc back"), "{screen}");
        // The list is gone, so the arrows cannot move the scope under the name.
        assert_eq!(state.handle_key(KeyCode::Up, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Rename { input: Some(_), .. }));

        // Esc steps back to the list, and again cancels.
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Rename { input: None, .. }));
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Attach));

        // Typing happens in the second step and is trimmed on the way out.
        let mut state = PickerState::new(targets, sessions, servers);
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "ignored");
        assert_eq!(state.handle_key(KeyCode::Enter, KeyModifiers::NONE), None);
        let screen = render_text(&mut state, 100, 18).join("\n");
        assert!(screen.contains("Rename block"), "{screen}");
        assert!(screen.contains("Name: editor"), "{screen}");
        assert_eq!(
            state.handle_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "  backend  ");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Block("block:2".to_owned()),
                },
                label: "backend".to_owned(),
            }))
        );
    }

    #[test]
    fn ctrl_k_kills_session_window_or_block_with_confirmation_and_shortcuts() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        // Highlight split row 2.1, open Kill: defaults to Block.
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );

        let rows = render_text(&mut state, 100, 14);
        let screen = rows.join("\n");
        assert!(
            rows[0].ends_with("kill"),
            "expected the header to mark kill mode: {:?}",
            rows[0]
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
            state.handle_key(KeyCode::Char('n'), KeyModifiers::NONE),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));

        // Re-open Kill on split row 2.1: confirm default Block with 'y'.
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('y'), KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Block("block:2".to_owned()),
                },
            }))
        );

        // 'w' selects Window, 's' selects Session, 'b' selects Block.
        let mut state = PickerState::new(targets, sessions, servers);
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('w'), KeyModifiers::NONE),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Window("window:2".to_owned()),
                },
            }))
        );

        assert_eq!(
            state.handle_key(KeyCode::Char('s'), KeyModifiers::NONE),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            }))
        );
    }

    #[test]
    fn empty_windows_still_allow_renaming_and_killing_sessions() {
        let servers = vec!["local".to_owned()];
        let sessions = vec![SessionChoice {
            server_index: 0,
            server_name: "local".to_owned(),
            session_id: "session:1".to_owned(),
            label: "empty-work".to_owned(),
        }];
        let mut state = PickerState::new(Vec::new(), sessions, servers);

        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.handle_key(KeyCode::Enter, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('u'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "fresh");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Rename {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
                label: "fresh".to_owned(),
            }))
        );

        // Two Escapes: out of the name box, then out of the scope list.
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            }))
        );
    }

    #[test]
    fn refresh_preserves_query_selection_and_clears_feedback_on_next_key() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers);
        type_text(&mut state, "dev");
        assert_eq!(state.matches.len(), 2);
        // Select second match (block:3).
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);

        // Simulate renaming block:3 and refreshing (overwriting any prior banner).
        state.set_feedback(Feedback {
            text: "Old warning".to_owned(),
            is_error: true,
        });
        let mut updated = targets;
        updated[2].block_label = Some("logs".to_owned());
        state.refresh(
            updated,
            sessions,
            Feedback {
                text: "Renamed block to logs".to_owned(),
                is_error: false,
            },
        );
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
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::Existing(2)
            )))
        );
        // Feedback cleared after keypress.
        assert!(state.feedback.is_none());
    }

    #[test]
    fn ctrl_k_s_cycles_through_all_sessions_including_empty_ones() {
        let (targets, sessions, servers) = split_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        // Highlight split row 2.1 (Block selected by default in Kill mode).
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );

        // First 's' jumps to the active session ("work").
        assert_eq!(
            state.handle_key(KeyCode::Char('s'), KeyModifiers::NONE),
            None
        );
        // Second 's' advances to the empty session ("idle").
        assert_eq!(
            state.handle_key(KeyCode::Char('s'), KeyModifiers::NONE),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:empty".to_owned(),
                    scope: ManageScope::Session,
                },
            }))
        );

        // 'S' wraps back around to the first session ("work").
        assert_eq!(
            state.handle_key(KeyCode::Char('S'), KeyModifiers::SHIFT),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Kill {
                target: ManageTarget {
                    server_index: 0,
                    session_id: "session:1".to_owned(),
                    scope: ManageScope::Session,
                },
            }))
        );
    }

    #[test]
    fn reset_after_attach_clears_query_and_focuses_detached_or_newly_created_block() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        // User filtered before attaching.
        type_text(&mut state, "api");
        assert_eq!(state.matches.len(), 1);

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
        assert_eq!(state.matches.len(), 2);
        let screen = render_text(&mut state, 80, 10).join("\n");
        assert!(screen.contains("Refreshing…"));

        // When discovery finishes with a new server order (office moved to index 0),
        // the detached block stays highlighted and the refreshing banner clears.
        let reordered_servers = vec!["office".to_owned(), "local".to_owned()];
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
        state.apply_discovery(
            reordered_targets,
            reordered_sessions,
            reordered_servers,
            None,
        );
        let screen = render_text(&mut state, 80, 10).join("\n");
        assert!(!screen.contains("Refreshing…"));
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::Existing(0)
            )))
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
        state.apply_discovery(new_targets, new_sessions, servers, None);
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::Existing(2)
            )))
        );
    }

    #[test]
    fn user_navigation_during_refresh_overrides_pending_detach_focus() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        state.reset_after_attach(
            Some(FocusTarget {
                server_name: "office".to_owned(),
                session_id: "session:2".to_owned(),
                block_id: "block:2".to_owned(),
            }),
            None,
        );
        // User moves up to [local] work before refresh completes.
        assert_eq!(state.handle_key(KeyCode::Up, KeyModifiers::NONE), None);

        state.apply_discovery(targets, sessions, servers, None);
        // Selection stays on [local] work (index 0) instead of snapping back to [office] api.
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::Existing(0)
            )))
        );
    }

    #[test]
    fn arrows_switch_tabs_and_wrap_at_both_ends() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = PickerState::new(targets, sessions, servers);
        assert_eq!(state.view, AttachView::All);

        assert_eq!(state.handle_key(KeyCode::Right, KeyModifiers::NONE), None);
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.handle_key(KeyCode::Right, KeyModifiers::NONE), None);
        assert_eq!(state.view, AttachView::All);
        assert_eq!(state.handle_key(KeyCode::Left, KeyModifiers::NONE), None);
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.handle_key(KeyCode::Left, KeyModifiers::NONE), None);
        assert_eq!(state.view, AttachView::All);

        // Arrow keys move tabs, not the text cursor, so a query survives.
        type_text(&mut state, "api");
        assert_eq!(state.handle_key(KeyCode::Right, KeyModifiers::NONE), None);
        assert_eq!(state.attach_input.text(), "api");
        assert_eq!(state.attach_input.cursor, 3);
    }

    #[test]
    fn ctrl_g_filters_to_agents_sorted_by_status_priority_and_preserves_ctrl_a() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        assert_eq!(state.matches.len(), 8);
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.view, AttachView::Agents);

        // Excludes plain zsh (0); sorts blocked(6), error(5), working(4, 7), done(3), idle(2), none(1).
        let ordered: Vec<usize> = state.matches.iter().map(|&(idx, _)| idx).collect();
        assert_eq!(ordered, vec![6, 5, 4, 7, 3, 2, 1]);

        // The tab bar lists both tabs.
        let rows = render_text(&mut state, 100, 12);
        assert!(rows[0].contains("windows"));
        assert!(rows[0].contains("agents"));

        // Ctrl-A still moves cursor to start of query instead of toggling Agents.
        type_text(&mut state, "claude");
        assert_eq!(
            state.handle_key(KeyCode::Char('a'), KeyModifiers::CONTROL),
            None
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
        let mut state = PickerState::new(targets, sessions, servers);

        // Toggle into Agents: blocked agent (index 6) is selected.
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        // Move down to error agent (index 5).
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(state.matches[state.attach_selected].0, 5);

        // Esc from Agents returns to All view and keeps index 5 selected.
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert_eq!(state.view, AttachView::All);
        assert_eq!(state.matches[state.attach_selected].0, 5);

        // Ctrl-G from All while highlighting an agent keeps it selected in Agents.
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.view, AttachView::Agents);
        assert_eq!(state.matches[state.attach_selected].0, 5);

        // Ctrl-G back to All, then Esc from All cancels the picker.
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.view, AttachView::All);
        assert_eq!(
            state.handle_key(KeyCode::Esc, KeyModifiers::NONE),
            Some(Outcome::Cancel)
        );
    }

    #[test]
    fn attach_and_detach_from_agents_view_returns_to_agents_view_and_refocuses() {
        let (targets, sessions, servers) = agents_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers.clone());

        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        // Filter and attach to the blocked agent (index 6).
        type_text(&mut state, "blocked");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Attach(
                AttachSelection::Existing(6)
            )))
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
        assert_eq!(state.matches[state.attach_selected].0, 6);

        // Background refresh updates block:blk from blocked -> working; it stays in Agents view
        // and stays highlighted even though its sorted rank moved behind error (index 5).
        let mut refreshed_targets = targets;
        refreshed_targets[6] = refreshed_targets[6]
            .clone()
            .with_status(ProgramState::Working, "working claude");
        state.apply_discovery(refreshed_targets, sessions, servers, None);
        assert_eq!(state.view, AttachView::Agents);
        let ordered: Vec<usize> = state.matches.iter().map(|&(idx, _)| idx).collect();
        assert_eq!(ordered, vec![5, 4, 6, 7, 3, 2, 1]);
        assert_eq!(state.matches[state.attach_selected].0, 6);
    }

    #[test]
    fn agents_view_handles_no_active_agents_and_manage_roundtrips() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        // Switch to Agents when no targets are agents.
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.view, AttachView::Agents);
        assert!(state.matches.is_empty());
        // Enter, Ctrl-R, Ctrl-K are no-ops when no agent row is available.
        assert_eq!(state.handle_key(KeyCode::Enter, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));

        let rows = render_text(&mut state, 80, 12);
        assert!(rows.iter().any(|line| line.contains("No active agents")));
        assert!(rows[0].contains("agents"));

        // Manage (rename) from Agents view returns to Agents view after Esc and refresh.
        let (targets, sessions, servers) = agents_fixture();
        let mut state = PickerState::new(targets.clone(), sessions.clone(), servers);
        assert_eq!(
            state.handle_key(KeyCode::Char('g'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::CONTROL),
            None
        );
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert_eq!(state.view, AttachView::Agents);
        assert!(matches!(state.mode, Mode::Attach));

        state.refresh(
            targets,
            sessions,
            Feedback {
                text: "Renamed window".to_owned(),
                is_error: false,
            },
        );
        assert_eq!(state.view, AttachView::Agents);
    }

    #[test]
    fn ctrl_f_opens_forwards_mode_from_attach() {
        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

        assert_eq!(
            state.handle_key(KeyCode::Char('f'), KeyModifiers::CONTROL),
            Some(Outcome::Selected(Selection::OpenForwards {
                server_index: 0,
                session_id: "session:1".to_owned(),
                session_label: "work".to_owned(),
                block_id: Some("block:1".to_owned()),
            }))
        );

        // Moving to the second target emits its server/session/block.
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Char('f'), KeyModifiers::CONTROL),
            Some(Outcome::Selected(Selection::OpenForwards {
                server_index: 1,
                session_id: "session:2".to_owned(),
                session_label: "api".to_owned(),
                block_id: Some("block:2".to_owned()),
            }))
        );
    }

    #[test]
    fn forwards_mode_keybindings() {
        use crate::forward::tunnel::{ForwardEntry, ForwardState};
        use crate::session::ListeningPort;

        let (targets, sessions, servers) = sample_fixture();
        let mut state = PickerState::new(targets, sessions, servers);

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
            state.handle_key(KeyCode::Char('o'), KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::OpenForward {
                    listen_addr: "127.0.0.1:8080".to_owned(),
                }
            )))
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('d'), KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::CloseForward {
                    session_id: "session:1".to_owned(),
                    block_id: "block:fwd1".to_owned(),
                }
            )))
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('k'), KeyModifiers::CONTROL),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::CloseForward {
                    session_id: "session:1".to_owned(),
                    block_id: "block:fwd1".to_owned(),
                }
            )))
        );

        // Move down to row 1 (detected listening port): Enter forwards, 'o' forwards & opens browser.
        assert_eq!(state.handle_key(KeyCode::Down, KeyModifiers::NONE), None);
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::ForwardPort {
                    port: port.clone(),
                    open_browser: false,
                }
            )))
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('o'), KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::ForwardPort {
                    port,
                    open_browser: true,
                }
            )))
        );

        // 'a' toggles ssh-agent, 'r' refreshes.
        assert_eq!(
            state.handle_key(KeyCode::Char('a'), KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::ToggleSshAgent
            )))
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('r'), KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::Refresh
            )))
        );

        // 'n' opens custom input; Esc cancels it without leaving Mode::Forwards.
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::NONE),
            None
        );
        type_text(&mut state, "9000:localhost:4000");
        assert_eq!(state.handle_key(KeyCode::Esc, KeyModifiers::NONE), None);
        assert!(matches!(state.mode, Mode::Forwards(_)));

        // Ctrl-N also opens custom input; typing + Enter emits StartCustom.
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::CONTROL),
            None
        );
        type_text(&mut state, "8080:localhost:3000");
        assert_eq!(
            state.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            Some(Outcome::Selected(Selection::Forwards(
                ForwardsAction::StartCustom {
                    raw_spec: "8080:localhost:3000".to_owned(),
                }
            )))
        );

        // Ctrl-C still cancels the picker immediately.
        assert_eq!(
            state.handle_key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            Some(Outcome::Cancel)
        );

        // Detach key (Ctrl-\) inside custom input cancels input without leaving Mode::Forwards.
        assert_eq!(
            state.handle_key(KeyCode::Char('n'), KeyModifiers::NONE),
            None
        );
        assert_eq!(
            state.handle_key(KeyCode::Char('\\'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Forwards(_)));

        // Detach key (Ctrl-\) in Mode::Forwards returns to Mode::Attach instead of quitting.
        assert_eq!(
            state.handle_key(KeyCode::Char('\\'), KeyModifiers::CONTROL),
            None
        );
        assert!(matches!(state.mode, Mode::Attach));
    }
}
