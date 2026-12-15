use anyhow::Result;
use serde_json::Value;

use crate::rex::{BlockRef, control::Control};
use crate::session;
use crate::text::{clean_one_line, clean_truncated};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ProgramStatus {
    pub(super) state: ProgramState,
    pub(super) summary: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ProgramState {
    Blocked,
    Error,
    Working,
    Done,
    Idle,
}

impl ProgramState {
    pub(super) fn from_str(state: &str) -> Self {
        match state {
            "blocked" => Self::Blocked,
            "error" => Self::Error,
            "working" => Self::Working,
            "done" => Self::Done,
            _ => Self::Idle,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Working => "working",
            Self::Done => "done",
            Self::Idle => "idle",
        }
    }

    fn shows_kind(self) -> bool {
        self == Self::Blocked
    }

    fn shows_progress(self) -> bool {
        matches!(self, Self::Working | Self::Blocked)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionChoice {
    pub(super) server_index: usize,
    pub(super) server_name: String,
    pub(super) session_id: String,
    pub(super) label: String,
}

impl SessionChoice {
    pub(super) fn display_name(&self) -> String {
        format!("[{}] {}", self.server_name, self.label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ManageTarget {
    pub(super) server_index: usize,
    pub(super) session_id: String,
    pub(super) scope: ManageScope,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ManageScope {
    Session,
    Window(String),
    Block(String),
}

impl ManageScope {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Window(_) => "Window",
            Self::Block(_) => "Block",
        }
    }

    pub(super) fn kind_name(&self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Window(_) => "window",
            Self::Block(_) => "block",
        }
    }
}

impl ManageTarget {
    pub(super) fn kind_name(&self) -> &'static str {
        self.scope.kind_name()
    }

    pub(super) fn kill_progress_message(&self) -> String {
        match &self.scope {
            ManageScope::Session => "Destroying session…".to_owned(),
            ManageScope::Window(_) | ManageScope::Block(_) => {
                format!("Closing {}…", self.kind_name())
            }
        }
    }

    pub(super) fn kill_done_message(&self) -> String {
        match &self.scope {
            ManageScope::Session => "Destroyed session".to_owned(),
            ManageScope::Window(_) | ManageScope::Block(_) => {
                format!("Closed {}", self.kind_name())
            }
        }
    }

    pub(super) async fn rename(&self, ctrl: &mut Control, label: &str) -> Result<()> {
        match &self.scope {
            ManageScope::Session => session::set_label(ctrl, &self.session_id, label).await,
            ManageScope::Window(window_id) => {
                session::set_window_label(ctrl, &self.session_id, window_id, label).await
            }
            ManageScope::Block(block_id) => {
                session::set_block_label(ctrl, BlockRef::new(&self.session_id, block_id), label)
                    .await
            }
        }
    }

    pub(super) async fn kill(&self, ctrl: &mut Control) -> Result<()> {
        match &self.scope {
            ManageScope::Session => session::destroy(ctrl, &self.session_id).await,
            ManageScope::Window(window_id) => {
                session::close_window(ctrl, &self.session_id, window_id).await
            }
            ManageScope::Block(block_id) => {
                session::close_block(ctrl, BlockRef::new(&self.session_id, block_id)).await
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TargetKey {
    session_id: String,
    window_id: String,
    block_id: String,
}

impl TargetKey {
    pub(super) fn matches_block(&self, target: &Target) -> bool {
        self.matches_window(target) && target.block_id == self.block_id
    }

    pub(super) fn matches_window(&self, target: &Target) -> bool {
        target.session_id == self.session_id && target.window_id == self.window_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) server_index: usize,
    pub(super) session_index: usize,
    pub(super) window_id: String,
    pub(super) window_number: usize,
    pub(super) window_label: Option<String>,
    pub(super) window_block_count: usize,
    pub(super) block_id: String,
    pub(super) block_number: usize,
    pub(super) block_label: Option<String>,
    pub(super) block_raw_label: String,
    pub(super) process: Option<String>,
    pub(super) label: String,
    pub(super) leaf_label: String,
    pub(super) label_parts: TargetLabel,
    pub(super) title: String,
    pub(super) status: Option<ProgramStatus>,
    pub(super) agent_process: bool,
    pub(super) session_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TargetLabel {
    pub(super) session_prefix: String,
    pub(super) index_prefix: String,
    pub(super) window: Option<String>,
    pub(super) block: Option<String>,
    pub(super) fallback: String,
}

impl TargetLabel {
    fn format_detail(&self, process: Option<&str>) -> String {
        let mut detail = Vec::new();
        if let Some(window) = &self.window {
            detail.push(window.as_str());
        }
        if let Some(block) = &self.block
            && !detail.iter().any(|part| part.eq_ignore_ascii_case(block))
        {
            detail.push(block.as_str());
        }
        if let Some(process) = process
            && !detail.iter().any(|part| part.eq_ignore_ascii_case(process))
        {
            detail.push(process);
        }
        if detail.is_empty() && !self.fallback.is_empty() {
            detail.push(self.fallback.as_str());
        }
        detail.join(" / ")
    }

    pub(super) fn format_leaf(&self, process: Option<&str>) -> String {
        let detail = self.format_detail(process);
        if detail.is_empty() {
            self.index_prefix.clone()
        } else if self.index_prefix.is_empty() {
            detail
        } else {
            format!("{} {detail}", self.index_prefix)
        }
    }

    pub(super) fn format(&self, process: Option<&str>) -> String {
        let leaf = self.format_leaf(process);
        if self.session_prefix.is_empty() {
            leaf
        } else if leaf.is_empty() {
            self.session_prefix.clone()
        } else {
            format!("{} / {leaf}", self.session_prefix)
        }
    }
}

struct TargetSpec<'a> {
    session_index: usize,
    session_id: &'a str,
    window_id: &'a str,
    window_number: usize,
    window_label: Option<String>,
    window_block_count: usize,
    block_id: &'a str,
    block_number: usize,
    block_label: Option<String>,
    block_raw_label: String,
    session_prefix: String,
    index_prefix: String,
    fallback: String,
}

impl Target {
    fn from_spec(spec: TargetSpec<'_>) -> Self {
        let label_parts = TargetLabel {
            session_prefix: spec.session_prefix,
            index_prefix: spec.index_prefix,
            window: spec.window_label.clone(),
            block: spec.block_label.clone(),
            fallback: spec.fallback,
        };
        let label = label_parts.format(None);
        let leaf_label = label_parts.format_leaf(None);
        Self {
            server_index: 0,
            session_index: spec.session_index,
            window_id: spec.window_id.to_owned(),
            window_number: spec.window_number,
            window_label: spec.window_label,
            window_block_count: spec.window_block_count,
            block_id: spec.block_id.to_owned(),
            block_number: spec.block_number,
            block_label: spec.block_label,
            block_raw_label: spec.block_raw_label,
            process: None,
            label,
            leaf_label,
            label_parts,
            title: String::new(),
            status: None,
            agent_process: false,
            session_id: spec.session_id.to_owned(),
        }
    }

    pub(super) fn key(&self) -> TargetKey {
        TargetKey {
            session_id: self.session_id.clone(),
            window_id: self.window_id.clone(),
            block_id: self.block_id.clone(),
        }
    }

    pub(super) fn is_agent(&self) -> bool {
        self.status.is_some()
            || self.agent_process
            || self
                .process
                .as_deref()
                .is_some_and(session::is_known_agent_name)
    }

    pub(super) fn status_rank(&self) -> u8 {
        match self.status.as_ref().map(|status| status.state) {
            Some(ProgramState::Blocked) => 0,
            Some(ProgramState::Error) => 1,
            Some(ProgramState::Working) => 2,
            Some(ProgramState::Done) => 3,
            Some(ProgramState::Idle) => 4,
            None => 5,
        }
    }

    pub(super) fn search_text(&self) -> String {
        let mut text = String::new();
        let status = self
            .status
            .as_ref()
            .map_or("", |status| status.summary.as_str());
        for (separator, part) in [
            ("", self.label.as_str()),
            (" — ", self.title.as_str()),
            (" · ", status),
        ] {
            if !part.is_empty() {
                text.push_str(separator);
                text.push_str(part);
            }
        }
        text
    }

    #[cfg(test)]
    pub(super) fn with_status(mut self, state: ProgramState, summary: &str) -> Self {
        self.status = Some(ProgramStatus {
            state,
            summary: summary.to_owned(),
        });
        self
    }

    #[cfg(test)]
    pub(super) fn with_title(mut self, title: &str) -> Self {
        self.title = title.to_owned();
        self
    }

    #[cfg(test)]
    pub(super) fn with_agent_process(mut self, agent_process: bool) -> Self {
        self.agent_process = agent_process;
        self
    }
}

pub(super) fn status_summary(reply: &Value) -> Option<ProgramStatus> {
    let records = reply.get("records")?.as_array()?;
    // Surface the record most likely to need attention. Keep the server's
    // root-first order when records have the same priority.
    let (record, state) = records
        .iter()
        .filter_map(|record| {
            let state = ProgramState::from_str(record.get("state")?.as_str()?);
            Some((record, state))
        })
        .min_by_key(|(_, state)| *state)?;
    let app = clean_json_field(record, "effective_app", 24);
    let app = if app.is_empty() {
        clean_json_field(record, "app", 24)
    } else {
        app
    };
    let mut summary = if app.is_empty() {
        state.label().to_owned()
    } else {
        format!("{} {app}", state.label())
    };
    if state.shows_kind()
        && let Some(kind @ ("permission" | "question" | "auth")) =
            record.get("kind").and_then(Value::as_str)
    {
        summary.push_str(&format!(" ({kind})"));
    }
    if state.shows_progress()
        && let Some(progress @ 0..=100) = record.get("progress").and_then(Value::as_u64)
    {
        summary.push_str(&format!(" {progress}%"));
    }
    let title = clean_json_field(record, "title", 40);
    let message = clean_json_field(record, "msg", 50);
    for detail in [&title, &message]
        .into_iter()
        .filter(|detail| !detail.is_empty())
    {
        summary.push_str(": ");
        summary.push_str(detail);
    }
    Some(ProgramStatus { state, summary })
}

fn clean_json_field(value: &Value, key: &str, max_chars: usize) -> String {
    clean_truncated(
        value.get(key).and_then(Value::as_str).unwrap_or_default(),
        max_chars,
    )
}

fn custom_window_label(label: &str) -> Option<String> {
    let clean = clean_one_line(label);
    if clean.is_empty() || session::is_default_window_label(&clean) {
        None
    } else {
        Some(clean)
    }
}

fn custom_block_label(label: &str) -> Option<String> {
    let clean = clean_one_line(label);
    if clean.is_empty() || clean.eq_ignore_ascii_case("shell") || is_default_block_label(&clean) {
        None
    } else {
        Some(clean)
    }
}

fn is_default_block_label(label: &str) -> bool {
    label
        .strip_prefix("Block ")
        .is_some_and(|hex| hex.len() == 8 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

pub(super) fn targets(
    server: &str,
    session_index: usize,
    session_label: &str,
    session_id: &str,
    view: &Value,
) -> Vec<Target> {
    let session = format!("[{}] {}", clean_one_line(server), session_label);
    let mut targets = Vec::new();
    let windows = session::windows(view);
    for (index, window) in windows.iter().enumerate() {
        let number = index + 1;
        let window_label = custom_window_label(&window.label);
        if window.blocks.len() > 1 {
            let block_count = window.blocks.len();
            for (split_index, block) in window.blocks.iter().enumerate() {
                targets.push(Target::from_spec(TargetSpec {
                    session_index,
                    session_id,
                    window_id: &window.id,
                    window_number: number,
                    window_label: window_label.clone(),
                    window_block_count: block_count,
                    block_id: &block.id,
                    block_number: split_index + 1,
                    block_label: custom_block_label(&block.label),
                    block_raw_label: clean_one_line(&block.label),
                    session_prefix: session.clone(),
                    index_prefix: format!("{number}.{}", split_index + 1),
                    fallback: label_or_id(&block.label, &block.id),
                }));
            }
        } else if let Some(block_id) = window.active_or_first_block_id() {
            let block_label_str = window
                .blocks
                .iter()
                .find(|block| block.id == block_id)
                .map(|block| block.label.as_str())
                .unwrap_or_default();
            let block_raw_label = clean_one_line(block_label_str);
            let fallback = if block_raw_label.is_empty() {
                label_or_id(&window.label, &window.id)
            } else {
                block_raw_label.clone()
            };
            targets.push(Target::from_spec(TargetSpec {
                session_index,
                session_id,
                window_id: &window.id,
                window_number: number,
                window_label,
                window_block_count: 1,
                block_id,
                block_number: 1,
                block_label: custom_block_label(block_label_str),
                block_raw_label,
                session_prefix: session.clone(),
                index_prefix: number.to_string(),
                fallback,
            }));
        }
    }
    targets
}

pub(super) fn label_or_id(label: &str, id: &str) -> String {
    let label = clean_one_line(label);
    if label.is_empty() {
        clean_one_line(id)
    } else {
        label
    }
}

#[cfg(test)]
pub(super) fn test_servers(names: &[&str]) -> Vec<crate::config::Server> {
    names
        .iter()
        .map(|name| crate::config::Server {
            name: (*name).to_owned(),
            address: "http://127.0.0.1:1".parse().expect("test address"),
        })
        .collect()
}

#[cfg(test)]
pub(super) fn test_target(
    server_index: usize,
    session_index: usize,
    label: &str,
    session_id: &str,
    block_id: &str,
) -> Target {
    test_target_full(
        server_index,
        session_index,
        label,
        session_id,
        "window:1",
        1,
        None,
        1,
        block_id,
        1,
        None,
        "shell",
        None,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(super) fn test_target_full(
    server_index: usize,
    session_index: usize,
    label: &str,
    session_id: &str,
    window_id: &str,
    window_number: usize,
    window_label: Option<&str>,
    window_block_count: usize,
    block_id: &str,
    block_number: usize,
    block_label: Option<&str>,
    block_raw_label: &str,
    process: Option<&str>,
) -> Target {
    let (session_prefix, index_prefix) = label
        .split_once(" / ")
        .map_or((String::new(), label.to_owned()), |(session, rest)| {
            (session.to_owned(), rest.to_owned())
        });
    Target {
        server_index,
        session_index,
        window_id: window_id.to_owned(),
        window_number,
        window_label: window_label.map(str::to_owned),
        window_block_count,
        block_id: block_id.to_owned(),
        block_number,
        block_label: block_label.map(str::to_owned),
        block_raw_label: block_raw_label.to_owned(),
        process: process.map(str::to_owned),
        label: label.to_owned(),
        leaf_label: index_prefix.clone(),
        label_parts: TargetLabel {
            session_prefix,
            index_prefix,
            window: window_label.map(str::to_owned),
            block: block_label.map(str::to_owned),
            fallback: String::new(),
        },
        title: String::new(),
        status: None,
        agent_process: false,
        session_id: session_id.to_owned(),
    }
}

#[cfg(test)]
pub(super) fn sample_target(label: &str, title: &str, status: &str) -> Target {
    let status = if status.is_empty() {
        None
    } else {
        Some(ProgramStatus {
            state: ProgramState::from_str(status.split_whitespace().next().unwrap_or_default()),
            summary: status.to_owned(),
        })
    };
    let (session_prefix, index_prefix) = label
        .split_once(" / ")
        .map_or((String::new(), label.to_owned()), |(session, rest)| {
            (session.to_owned(), rest.to_owned())
        });
    Target {
        server_index: 0,
        session_index: 0,
        window_id: "window:1".to_owned(),
        window_number: 1,
        window_label: None,
        window_block_count: 1,
        block_id: "block:1".to_owned(),
        block_number: 1,
        block_label: None,
        block_raw_label: "shell".to_owned(),
        process: None,
        label: label.to_owned(),
        leaf_label: index_prefix.clone(),
        label_parts: TargetLabel {
            session_prefix,
            index_prefix,
            window: None,
            block: None,
            fallback: String::new(),
        },
        title: title.to_owned(),
        status,
        agent_process: false,
        session_id: "session:1".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn status_summary_picks_highest_priority_and_formats_details() {
        let reply = json!({
            "records": [
                {"state": "working", "app": "cargo", "progress": 42, "title": "build"},
                {"state": "blocked", "app": "claude", "effective_app": "claude-code", "kind": "permission", "progress": 80, "title": "shell", "msg": "allow\nrun?"},
                {"state": "blocked", "app": "other", "kind": "question"}
            ]
        });
        assert_eq!(
            status_summary(&reply),
            Some(ProgramStatus {
                state: ProgramState::Blocked,
                summary: "blocked claude-code (permission) 80%: shell: allow run?".to_owned(),
            })
        );

        let fallback = json!({
            "records": [
                {"state": "done", "app": "pytest", "progress": 100, "kind": "permission", "msg": "ok"}
            ]
        });
        // Progress and kind are omitted for non-working/non-blocked states.
        assert_eq!(
            status_summary(&fallback),
            Some(ProgramStatus {
                state: ProgramState::Done,
                summary: "done pytest: ok".to_owned(),
            })
        );

        assert_eq!(status_summary(&json!({"records": []})), None);
    }

    #[test]
    fn targets_hide_default_window_and_shell_labels_and_show_process() {
        let view = json!({
            "active_window_id": "window:1",
            "windows": [
                {
                    "window_id": "window:1",
                    "label": "Window 3926b0bc",
                    "focused_block_id": "block:1",
                    "layers": [{
                        "blocks": [
                            {"block_id": "block:1", "label": "shell"}
                        ]
                    }]
                },
                {
                    "window_id": "window:2",
                    "label": "Window 1133dbdb",
                    "focused_block_id": "block:3",
                    "layers": [{
                        "blocks": [
                            {"block_id": "block:2", "label": "shell"},
                            {"block_id": "block:3", "label": "shell"}
                        ]
                    }]
                },
                {
                    "window_id": "window:3",
                    "label": "dev",
                    "focused_block_id": "block:4",
                    "layers": [{
                        "blocks": [
                            {"block_id": "block:4", "label": "editor"},
                            {"block_id": "block:5", "label": "shell"}
                        ]
                    }]
                }
            ]
        });
        let list = targets("local", 0, "zrex", "session:1", &view);
        assert_eq!(
            list.iter()
                .map(|t| (t.label.as_str(), t.block_id.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("[local] zrex / 1 shell", "block:1"),
                ("[local] zrex / 2.1 shell", "block:2"),
                ("[local] zrex / 2.2 shell", "block:3"),
                ("[local] zrex / 3.1 dev / editor", "block:4"),
                ("[local] zrex / 3.2 dev", "block:5"),
            ]
        );

        let with_processes: Vec<_> = list
            .iter()
            .zip(["agy", "zsh", "zsh", "nvim", "zsh"])
            .map(|(target, proc)| target.label_parts.format(Some(proc)))
            .collect();
        assert_eq!(
            with_processes,
            vec![
                "[local] zrex / 1 agy",
                "[local] zrex / 2.1 zsh",
                "[local] zrex / 2.2 zsh",
                "[local] zrex / 3.1 dev / editor / nvim",
                "[local] zrex / 3.2 dev / zsh",
            ]
        );
    }

    #[test]
    fn custom_block_label_hides_default_shell_and_block_id_labels() {
        assert_eq!(custom_block_label("shell"), None);
        assert_eq!(custom_block_label("SHELL"), None);
        assert_eq!(custom_block_label("Block 89abcdef"), None);
        assert_eq!(custom_block_label("Block 1234ABCD"), None);
        assert_eq!(
            custom_block_label("Block short"),
            Some("Block short".to_owned())
        );
        assert_eq!(custom_block_label("editor"), Some("editor".to_owned()));
    }

    #[test]
    fn target_agent_classification_and_status_ranking() {
        let plain = sample_target("[local] work / 1 zsh", "", "");
        assert!(!plain.is_agent());
        assert_eq!(plain.status_rank(), 5);

        let by_status = sample_target("[local] work / 1 cargo", "", "working cargo");
        assert!(by_status.is_agent());
        assert_eq!(by_status.status_rank(), 2);

        let by_process = test_target_full(
            0,
            0,
            "[local] work / 1 agy",
            "session:1",
            "window:1",
            1,
            None,
            1,
            "block:1",
            1,
            None,
            "shell",
            Some("agy"),
        );
        assert!(by_process.is_agent());
        assert_eq!(by_process.status_rank(), 5);

        let ranks: Vec<u8> = [
            Some(ProgramState::Blocked),
            Some(ProgramState::Error),
            Some(ProgramState::Working),
            Some(ProgramState::Done),
            Some(ProgramState::Idle),
            None,
        ]
        .into_iter()
        .map(|state| {
            let mut target = test_target(0, 0, "[local] work / 1 claude", "session:1", "block:1");
            if let Some(state) = state {
                target = target.with_status(state, state.label());
            }
            target.status_rank()
        })
        .collect();
        assert_eq!(ranks, vec![0, 1, 2, 3, 4, 5]);
    }
}
