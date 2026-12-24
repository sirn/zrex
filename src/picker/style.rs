use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::model::{ProgramState, Target};
use crate::forward::tunnel::{ForwardEntry, ForwardState};
use crate::session::ListeningPort;
use crate::text::{clean_one_line, prefix_to_columns, truncate_to_columns};

const RIGHT_COLUMN_GAP: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StyleRole {
    Server,
    Label,
    /// Host-level decoration such as a tunnel. Dimmed by the theme so it never
    /// competes with the window rows a reader actually navigates.
    Forward,
    Separator,
    Title,
    Status(ProgramState),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct StyledSpan {
    pub(super) role: StyleRole,
    pub(super) text: String,
    /// Starting char index in `Target::search_text()`, or `None` for a synthetic ellipsis.
    pub(super) search_offset: Option<usize>,
}

pub(super) fn styled_server_row(server_name: &str, columns: usize) -> Vec<StyledSpan> {
    styled_label(&format!("[{server_name}]"), columns)
}

/// A tunnel as the picker lists it: `-L :8080 -> localhost:8080` for a dial
/// forward, `-R localhost:5660 -> :5660` for a listen one. The arrow always
/// points from the listening side to the connecting side, which is the order
/// the forwards dialog uses, so one tunnel reads the same in both places.
/// `server` adds the host prefix that flat rows carry; grouped rows leave it
/// out.
pub(super) fn styled_forward_row(
    server: Option<&str>,
    entry: &ForwardEntry,
    columns: usize,
) -> Vec<StyledSpan> {
    if columns == 0 {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let mut remaining = columns;
    if let Some(server) = server {
        let prefix = format!("[{}] ", clean_one_line(server));
        let width = push_truncated_span(&mut spans, StyleRole::Server, &prefix, remaining, None);
        remaining = remaining.saturating_sub(width);
        if remaining == 0 {
            return spans;
        }
    }
    let direction = if entry.ssh_agent {
        "ssh-agent"
    } else if entry.flavor.is_dial() {
        "-L"
    } else {
        "-R"
    };
    let text = format!(
        "{direction} {} -> {}",
        entry.listen.as_deref().unwrap_or("-"),
        entry.connect.as_deref().unwrap_or("-"),
    );
    let role = match entry.state {
        ForwardState::Active => StyleRole::Forward,
        ForwardState::Away => StyleRole::Status(ProgramState::Blocked),
        ForwardState::Orphaned => StyleRole::Status(ProgramState::Error),
    };
    push_truncated_span(&mut spans, role, &text, remaining, None);
    spans
}

pub(super) fn styled_forwards_tab_row(entry: &ForwardEntry, columns: usize) -> Vec<StyledSpan> {
    if columns == 0 {
        return Vec::new();
    }
    let indent = "  ";
    if columns <= indent.width() {
        return vec![StyledSpan {
            role: StyleRole::Separator,
            text: prefix_to_columns(indent, columns),
            search_offset: None,
        }];
    }
    let mut spans = vec![StyledSpan {
        role: StyleRole::Separator,
        text: indent.to_owned(),
        search_offset: None,
    }];
    let dir = if entry.ssh_agent {
        "ssh-agent"
    } else if entry.flavor.is_dial() {
        "-L"
    } else {
        "-R"
    };
    let dir_tag = format!("{dir:<9}  ");
    let after_indent = columns - indent.width();
    if after_indent <= dir_tag.width() {
        push_truncated_span(&mut spans, StyleRole::Title, &dir_tag, after_indent, None);
        return spans;
    }
    spans.push(StyledSpan {
        role: StyleRole::Title,
        text: dir_tag.clone(),
        search_offset: None,
    });

    let fixed_w = indent.width() + dir_tag.width();
    let listen = entry.listen.as_deref().unwrap_or("-");
    let connect = entry.connect.as_deref().unwrap_or("-");
    let arrow = " -> ";
    let endpoint_w = listen.width() + arrow.width() + connect.width();

    let mut status_parts = vec![
        entry.state.as_str().to_owned(),
        format!(
            "{} {}",
            entry.connections,
            if entry.connections == 1 {
                "conn"
            } else {
                "conns"
            }
        ),
    ];
    if entry.owned_locally {
        status_parts.push("local".to_owned());
    }
    let status_text = status_parts.join(" · ");
    let status_role = match entry.state {
        ForwardState::Active => StyleRole::Status(ProgramState::Done),
        ForwardState::Away => StyleRole::Status(ProgramState::Blocked),
        ForwardState::Orphaned => StyleRole::Status(ProgramState::Error),
    };
    let right = RightColumn::plan(
        &status_text,
        status_role,
        columns,
        fixed_w,
        fixed_w + endpoint_w,
        12,
        8,
    );
    let left_budget = left_column_budget(columns, fixed_w, right.as_ref());
    let rendered_left = if endpoint_w <= left_budget {
        spans.push(StyledSpan {
            role: StyleRole::Label,
            text: listen.to_owned(),
            search_offset: None,
        });
        spans.push(StyledSpan {
            role: StyleRole::Separator,
            text: arrow.to_owned(),
            search_offset: None,
        });
        spans.push(StyledSpan {
            role: StyleRole::Label,
            text: connect.to_owned(),
            search_offset: None,
        });
        fixed_w + endpoint_w
    } else {
        let combined = format!("{listen}{arrow}{connect}");
        fixed_w + push_truncated_span(&mut spans, StyleRole::Label, &combined, left_budget, None)
    };
    if let Some(right) = right {
        right.push(&mut spans, columns, rendered_left);
    }
    spans
}

pub(super) fn styled_port_row(
    port: &ListeningPort,
    forwarded: bool,
    columns: usize,
) -> Vec<StyledSpan> {
    if columns == 0 {
        return Vec::new();
    }
    let indent = "  ";
    if columns <= indent.width() {
        return vec![StyledSpan {
            role: StyleRole::Separator,
            text: prefix_to_columns(indent, columns),
            search_offset: None,
        }];
    }
    let mut spans = vec![StyledSpan {
        role: StyleRole::Separator,
        text: indent.to_owned(),
        search_offset: None,
    }];
    let port_text = format!(":{:<5}", port.port);
    let after_indent = columns - indent.width();
    if after_indent <= port_text.width() {
        push_truncated_span(&mut spans, StyleRole::Label, &port_text, after_indent, None);
        return spans;
    }
    let fixed_w = indent.width() + port_text.width();
    spans.push(StyledSpan {
        role: StyleRole::Label,
        text: port_text,
        search_offset: None,
    });

    let addr_text = format!("  {}", port.address);
    let label = port.process_label.as_deref().filter(|s| !s.is_empty());
    let sep = " — ";
    let full_left_w =
        fixed_w + addr_text.width() + label.map_or(0, |text| sep.width() + text.width());

    let right = forwarded
        .then(|| {
            RightColumn::plan(
                "forwarded",
                StyleRole::Status(ProgramState::Done),
                columns,
                fixed_w,
                full_left_w,
                12,
                8,
            )
        })
        .flatten();

    let left_budget = left_column_budget(columns, fixed_w, right.as_ref());
    let mut used = 0;
    if addr_text.width() <= left_budget {
        spans.push(StyledSpan {
            role: StyleRole::Title,
            text: addr_text.clone(),
            search_offset: None,
        });
        used += addr_text.width();
        if let Some(label) = label {
            let rem = left_budget.saturating_sub(used);
            if rem > sep.width() {
                spans.push(StyledSpan {
                    role: StyleRole::Separator,
                    text: sep.to_owned(),
                    search_offset: None,
                });
                used += sep.width();
                used += push_truncated_span(
                    &mut spans,
                    StyleRole::Title,
                    label,
                    rem - sep.width(),
                    None,
                );
            }
        }
    } else {
        used += push_truncated_span(&mut spans, StyleRole::Title, &addr_text, left_budget, None);
    }

    if let Some(right) = right {
        right.push(&mut spans, columns, fixed_w + used);
    }
    spans
}

fn push_truncation_result(
    spans: &mut Vec<StyledSpan>,
    role: StyleRole,
    visible: String,
    truncated: bool,
    search_offset: Option<usize>,
) {
    if !visible.is_empty() {
        spans.push(StyledSpan {
            role,
            text: visible,
            search_offset,
        });
    }
    if truncated {
        spans.push(StyledSpan {
            role,
            text: "…".to_owned(),
            search_offset: None,
        });
    }
}

fn push_truncated_span(
    spans: &mut Vec<StyledSpan>,
    role: StyleRole,
    text: &str,
    limit: usize,
    search_offset: Option<usize>,
) -> usize {
    let (visible, truncated) = truncate_to_columns(text, limit);
    let ellipsis_w = '…'.width().unwrap_or(1);
    let width = visible.width() + if truncated { ellipsis_w } else { 0 };
    push_truncation_result(spans, role, visible, truncated, search_offset);
    width
}

struct RightColumn {
    role: StyleRole,
    visible: String,
    truncated: bool,
    rendered_width: usize,
}

impl RightColumn {
    fn plan(
        text: &str,
        role: StyleRole,
        columns: usize,
        fixed_w: usize,
        full_left_w: usize,
        min_columns_pad: usize,
        min_left_pad: usize,
    ) -> Option<Self> {
        let text_w = text.width();
        if text_w == 0 || columns < fixed_w + min_columns_pad {
            return None;
        }
        let min_left = (columns / 2).max(fixed_w + min_left_pad);
        let left_floor = full_left_w.min(min_left);
        let max_right_w = columns.saturating_sub(left_floor + RIGHT_COLUMN_GAP);
        let right_budget = text_w.min(max_right_w);
        if right_budget < 2 {
            return None;
        }
        let (visible, truncated) = truncate_to_columns(text, right_budget);
        let ellipsis_w = '…'.width().unwrap_or(1);
        let rendered_width = visible.width() + if truncated { ellipsis_w } else { 0 };
        if rendered_width == 0 || rendered_width + RIGHT_COLUMN_GAP + fixed_w >= columns {
            return None;
        }
        Some(Self {
            role,
            visible,
            truncated,
            rendered_width,
        })
    }

    fn push(self, spans: &mut Vec<StyledSpan>, columns: usize, rendered_left: usize) {
        let pad = columns.saturating_sub(rendered_left + self.rendered_width);
        if pad > 0 {
            spans.push(StyledSpan {
                role: StyleRole::Separator,
                text: " ".repeat(pad),
                search_offset: None,
            });
        }
        push_truncation_result(spans, self.role, self.visible, self.truncated, None);
    }
}

fn left_column_budget(columns: usize, fixed_w: usize, right: Option<&RightColumn>) -> usize {
    match right {
        Some(right) => columns
            .saturating_sub(right.rendered_width + RIGHT_COLUMN_GAP)
            .saturating_sub(fixed_w),
        None => columns.saturating_sub(fixed_w),
    }
}

impl Target {
    pub(super) fn styled_row(&self, columns: usize) -> Vec<StyledSpan> {
        if columns == 0 {
            return Vec::new();
        }
        struct Part<'a> {
            separator: &'static str,
            sep_offset: usize,
            text: &'a str,
            text_offset: usize,
            role: StyleRole,
            width: usize,
            limit: usize,
        }

        let mut parts = Vec::with_capacity(3);
        let mut char_pos = 0usize;
        let candidates = [
            ("", self.label.as_str(), StyleRole::Label),
            (" — ", self.title.as_str(), StyleRole::Title),
            (
                " · ",
                self.status
                    .as_ref()
                    .map_or("", |status| status.summary.as_str()),
                StyleRole::Status(
                    self.status
                        .as_ref()
                        .map_or(ProgramState::Idle, |status| status.state),
                ),
            ),
        ];
        for (separator, text, role) in candidates {
            if text.is_empty() {
                continue;
            }
            let sep_offset = char_pos;
            char_pos += separator.chars().count();
            let text_offset = char_pos;
            char_pos += text.chars().count();
            parts.push(Part {
                separator,
                sep_offset,
                text,
                text_offset,
                role,
                width: text.width(),
                limit: 0,
            });
        }
        if parts.is_empty() {
            return Vec::new();
        }

        // Drop trailing parts until each kept part can show its separator plus
        // at least one non-ellipsis character (or its full width if shorter).
        while parts.len() > 1 {
            let separators: usize = parts.iter().map(|part| part.separator.width()).sum();
            let min_text: usize = parts.iter().map(|part| part.width.min(2)).sum();
            if columns >= separators + min_text {
                break;
            }
            parts.pop();
        }

        let separators: usize = parts.iter().map(|part| part.separator.width()).sum();
        let budget = columns.saturating_sub(separators);
        let total_width: usize = parts.iter().map(|part| part.width).sum();
        if total_width <= budget {
            for part in &mut parts {
                part.limit = part.width;
            }
        } else {
            // Share display columns evenly across the kept parts.
            for _ in 0..budget {
                let Some(part) = parts
                    .iter_mut()
                    .filter(|part| part.limit < part.width)
                    .min_by_key(|part| part.limit)
                else {
                    break;
                };
                part.limit += 1;
            }
        }

        let mut spans = Vec::new();
        for part in parts {
            if part.limit == 0 {
                continue;
            }
            if !part.separator.is_empty() {
                spans.push(StyledSpan {
                    role: StyleRole::Separator,
                    text: part.separator.to_owned(),
                    search_offset: Some(part.sep_offset),
                });
            }
            if part.role == StyleRole::Label {
                let (visible, truncated) = truncate_to_columns(part.text, part.limit);
                push_label_spans(&mut spans, &visible, part.text_offset, truncated);
            } else {
                push_truncated_span(
                    &mut spans,
                    part.role,
                    part.text,
                    part.limit,
                    Some(part.text_offset),
                );
            }
        }
        spans
    }

    fn tree_left_width(&self, prefix_width: usize) -> usize {
        let mut width = prefix_width + self.leaf_label.width();
        if !self.title.is_empty() {
            width += " — ".width() + self.title.width();
        }
        width
    }

    pub(super) fn styled_tree_row(&self, prefix: &str, columns: usize) -> Vec<StyledSpan> {
        if columns == 0 {
            return Vec::new();
        }
        let prefix_w = prefix.width();
        if prefix_w >= columns {
            let visible = prefix_to_columns(prefix, columns);
            return if visible.is_empty() {
                Vec::new()
            } else {
                vec![StyledSpan {
                    role: StyleRole::Separator,
                    text: visible,
                    search_offset: None,
                }]
            };
        }

        let mut spans = vec![StyledSpan {
            role: StyleRole::Separator,
            text: prefix.to_owned(),
            search_offset: None,
        }];

        let status_column = self.status.as_ref().and_then(|status| {
            RightColumn::plan(
                &status.summary,
                StyleRole::Status(status.state),
                columns,
                prefix_w,
                self.tree_left_width(prefix_w),
                12,
                8,
            )
        });

        let left_budget = left_column_budget(columns, prefix_w, status_column.as_ref());
        let rendered_left =
            prefix_w + push_tree_left(&mut spans, &self.leaf_label, &self.title, left_budget);

        if let Some(status_column) = status_column {
            status_column.push(&mut spans, columns, rendered_left);
        }

        spans
    }

    #[cfg(test)]
    fn row(&self, columns: usize) -> String {
        self.styled_row(columns)
            .into_iter()
            .map(|span| span.text)
            .collect()
    }
}

pub(super) fn styled_tree_session_row(
    session_name: &str,
    is_last: bool,
    columns: usize,
) -> Vec<StyledSpan> {
    if columns == 0 {
        return Vec::new();
    }
    let connector = if is_last { "└─ " } else { "├─ " };
    let conn_w = connector.width();
    if conn_w >= columns {
        let visible = prefix_to_columns(connector, columns);
        return if visible.is_empty() {
            Vec::new()
        } else {
            vec![StyledSpan {
                role: StyleRole::Separator,
                text: visible,
                search_offset: None,
            }]
        };
    }
    let mut spans = vec![StyledSpan {
        role: StyleRole::Separator,
        text: connector.to_owned(),
        search_offset: None,
    }];
    push_truncated_span(
        &mut spans,
        StyleRole::Label,
        session_name,
        columns - conn_w,
        None,
    );
    spans
}

fn push_tree_left(
    spans: &mut Vec<StyledSpan>,
    leaf_label: &str,
    title: &str,
    budget: usize,
) -> usize {
    if budget == 0 {
        return 0;
    }
    let label_w = leaf_label.width();
    let sep = " — ";
    let sep_w = sep.width();
    let ellipsis_w = '…'.width().unwrap_or(1);

    if !title.is_empty() && label_w + sep_w + title.width() <= budget {
        push_label_spans(spans, leaf_label, 0, false);
        spans.push(StyledSpan {
            role: StyleRole::Separator,
            text: sep.to_owned(),
            search_offset: None,
        });
        spans.push(StyledSpan {
            role: StyleRole::Title,
            text: title.to_owned(),
            search_offset: None,
        });
        label_w + sep_w + title.width()
    } else if !title.is_empty() && label_w + sep_w + ellipsis_w < budget {
        push_label_spans(spans, leaf_label, 0, false);
        spans.push(StyledSpan {
            role: StyleRole::Separator,
            text: sep.to_owned(),
            search_offset: None,
        });
        let title_budget = budget - label_w - sep_w;
        let title_w = push_truncated_span(spans, StyleRole::Title, title, title_budget, None);
        label_w + sep_w + title_w
    } else {
        let (visible, truncated) = truncate_to_columns(leaf_label, budget);
        let vis_w = visible.width();
        push_label_spans(spans, &visible, 0, truncated);
        vis_w + if truncated { ellipsis_w } else { 0 }
    }
}

fn push_label_spans(
    spans: &mut Vec<StyledSpan>,
    visible: &str,
    mut offset: usize,
    truncated: bool,
) {
    let mut rest = visible;
    if rest.starts_with('[') {
        if let Some(end) = rest.find(']') {
            let server = &rest[..=end];
            spans.push(StyledSpan {
                role: StyleRole::Server,
                text: server.to_owned(),
                search_offset: Some(offset),
            });
            offset += server.chars().count();
            rest = &rest[end + 1..];
        } else {
            spans.push(StyledSpan {
                role: StyleRole::Server,
                text: rest.to_owned(),
                search_offset: Some(offset),
            });
            if truncated {
                spans.push(StyledSpan {
                    role: StyleRole::Server,
                    text: "…".to_owned(),
                    search_offset: None,
                });
            }
            return;
        }
    }

    let mut first = true;
    for segment in rest.split(" / ") {
        if !first {
            spans.push(StyledSpan {
                role: StyleRole::Separator,
                text: " / ".to_owned(),
                search_offset: Some(offset),
            });
            offset += 3;
        }
        first = false;
        if !segment.is_empty() {
            spans.push(StyledSpan {
                role: StyleRole::Label,
                text: segment.to_owned(),
                search_offset: Some(offset),
            });
            offset += segment.chars().count();
        }
    }
    if truncated {
        spans.push(StyledSpan {
            role: StyleRole::Label,
            text: "…".to_owned(),
            search_offset: None,
        });
    }
}

pub(super) fn styled_scope_row(
    tag: &str,
    target: &str,
    detail: &str,
    columns: usize,
) -> Vec<StyledSpan> {
    if columns == 0 {
        return Vec::new();
    }
    let ellipsis_width = '…'.width().unwrap_or(1);
    let mut spans = Vec::new();
    let tag_width = tag.width();
    if tag_width >= columns {
        push_truncated_span(&mut spans, StyleRole::Title, tag, columns, None);
        return spans;
    }

    spans.push(StyledSpan {
        role: StyleRole::Title,
        text: tag.to_owned(),
        search_offset: None,
    });
    let remaining = columns - tag_width;

    let target_width = target.width();
    if !detail.is_empty() && target_width + 1 + detail.width() <= remaining {
        push_label_spans(&mut spans, target, 0, false);
        spans.push(StyledSpan {
            role: StyleRole::Title,
            text: format!(" {detail}"),
            search_offset: None,
        });
    } else if !detail.is_empty() && target_width + 1 + ellipsis_width < remaining {
        push_label_spans(&mut spans, target, 0, false);
        let (visible, _) = truncate_to_columns(detail, remaining - target_width - 1);
        if !visible.is_empty() {
            spans.push(StyledSpan {
                role: StyleRole::Title,
                text: format!(" {visible}…"),
                search_offset: None,
            });
        }
    } else {
        let (visible, truncated) = truncate_to_columns(target, remaining);
        push_label_spans(&mut spans, &visible, 0, truncated);
    }
    spans
}

pub(super) fn styled_tree_manage_row(
    prefix: &str,
    tag: &str,
    label: &str,
    detail: &str,
    columns: usize,
) -> Vec<StyledSpan> {
    if columns == 0 {
        return Vec::new();
    }
    let prefix_w = prefix.width();
    if prefix_w >= columns {
        let visible = prefix_to_columns(prefix, columns);
        return if visible.is_empty() {
            Vec::new()
        } else {
            vec![StyledSpan {
                role: StyleRole::Separator,
                text: visible,
                search_offset: None,
            }]
        };
    }

    let mut spans = vec![StyledSpan {
        role: StyleRole::Separator,
        text: prefix.to_owned(),
        search_offset: None,
    }];
    let tag_w = tag.width();
    if prefix_w + tag_w >= columns {
        push_truncated_span(&mut spans, StyleRole::Title, tag, columns - prefix_w, None);
        return spans;
    }

    spans.push(StyledSpan {
        role: StyleRole::Title,
        text: tag.to_owned(),
        search_offset: None,
    });

    let fixed_w = prefix_w + tag_w;
    let ellipsis_w = '…'.width().unwrap_or(1);
    let detail_column = RightColumn::plan(
        detail,
        StyleRole::Title,
        columns,
        fixed_w,
        fixed_w + label.width(),
        6,
        6,
    );

    let label_budget = left_column_budget(columns, fixed_w, detail_column.as_ref());
    let (visible_label, label_truncated) = truncate_to_columns(label, label_budget);
    let rendered_left =
        fixed_w + visible_label.width() + if label_truncated { ellipsis_w } else { 0 };
    push_label_spans(&mut spans, &visible_label, 0, label_truncated);

    if let Some(detail_column) = detail_column {
        detail_column.push(&mut spans, columns, rendered_left);
    }

    spans
}

fn styled_label(text: &str, columns: usize) -> Vec<StyledSpan> {
    if columns == 0 || text.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let (visible, truncated) = truncate_to_columns(text, columns);
    push_label_spans(&mut spans, &visible, 0, truncated);
    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::picker::model::sample_target;

    #[test]
    fn row_truncates_by_display_width_for_multibyte_and_wide_text() {
        let target = sample_target("πππ", "αβγ", "");
        // "πππ — αβγ" is 9 display columns (15 UTF-8 bytes) and must not truncate at 9.
        assert_eq!(target.row(9), "πππ — αβγ");
        assert_eq!(target.search_text(), "πππ — αβγ");

        let pi = sample_target("πππ", "", "");
        assert_eq!(pi.row(5), "πππ");
        assert_eq!(pi.row(2), "π…");
        assert_eq!(pi.row(1), "…");
        assert_eq!(pi.row(0), "");

        // Wide CJK characters (2 columns each) never overflow the column limit.
        let cjk = sample_target("你好世界", "测试标题", "blocked");
        for columns in 0..=20 {
            let rendered = cjk.row(columns);
            assert!(
                rendered.width() <= columns,
                "row {rendered:?} exceeded {columns} columns (width {})",
                rendered.width()
            );
        }
        assert_eq!(sample_target("你好世界", "", "").row(4), "你…");
    }

    #[test]
    fn styled_forwards_tab_and_port_rows_respect_column_bounds() {
        let entry = ForwardEntry {
            server: Some("local".to_owned()),
            session_id: "session:1".to_owned(),
            session_label: "work".to_owned(),
            block_id: "block:1".to_owned(),
            state: ForwardState::Active,
            flavor: crate::session::TunnelFlavor::Dial,
            ssh_agent: false,
            client: None,
            listen: Some("127.0.0.1:8080".to_owned()),
            connect: Some("localhost:3000".to_owned()),
            connections: 2,
            owned_locally: true,
        };
        for columns in 0..=60 {
            let spans = styled_forwards_tab_row(&entry, columns);
            let width: usize = spans.iter().map(|span| span.text.width()).sum();
            assert!(
                width <= columns,
                "forward row exceeded {columns} columns (width {width}): {spans:?}"
            );
        }
        let full_fwd: String = styled_forwards_tab_row(&entry, 80)
            .into_iter()
            .map(|span| span.text)
            .collect();
        assert!(full_fwd.contains("-L"), "{full_fwd}");
        assert!(full_fwd.contains("active · 2 conns · local"), "{full_fwd}");

        let port = ListeningPort {
            port: 3000,
            address: "127.0.0.1".to_owned(),
            protocol: "tcp".to_owned(),
            pid: Some(42),
            process_label: Some("测试服务".to_owned()),
        };
        for columns in 0..=60 {
            let spans = styled_port_row(&port, true, columns);
            let width: usize = spans.iter().map(|span| span.text.width()).sum();
            assert!(
                width <= columns,
                "port row exceeded {columns} columns (width {width}): {spans:?}"
            );
        }
        let full_port: String = styled_port_row(&port, true, 60)
            .into_iter()
            .map(|span| span.text)
            .collect();
        assert!(full_port.contains(":3000"), "{full_port}");
        assert!(full_port.contains("测试服务"), "{full_port}");
        assert!(full_port.ends_with("forwarded"), "{full_port}");
    }

    #[test]
    fn row_drops_trailing_parts_when_narrow_so_label_remains_visible() {
        let target = sample_target("[local] work", "vim README.md", "working claude");
        let rendered = target.row(5);
        assert_eq!(rendered, "[loc…");
        assert!(rendered.width() <= 5);
    }

    #[test]
    fn styled_row_assigns_semantic_roles_and_aligned_search_offsets() {
        let target = sample_target(
            "[office] work / 1 dev",
            "vim README.md",
            "blocked claude-code",
        );
        let search: Vec<char> = target.search_text().chars().collect();
        let spans = target.styled_row(100);
        assert_eq!(
            spans
                .iter()
                .map(|span| (span.role, span.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (StyleRole::Server, "[office]"),
                (StyleRole::Label, " work"),
                (StyleRole::Separator, " / "),
                (StyleRole::Label, "1 dev"),
                (StyleRole::Separator, " — "),
                (StyleRole::Title, "vim README.md"),
                (StyleRole::Separator, " · "),
                (
                    StyleRole::Status(ProgramState::Blocked),
                    "blocked claude-code"
                ),
            ]
        );
        for span in &spans {
            if let Some(offset) = span.search_offset {
                let actual: String = search[offset..offset + span.text.chars().count()]
                    .iter()
                    .collect();
                assert_eq!(actual, span.text);
            }
        }

        // Truncated spans keep valid offsets for prefix chars and None for synthetic ellipses.
        let truncated = target.styled_row(28);
        assert!(truncated.iter().any(|span| span.search_offset.is_none()));
        for span in &truncated {
            if let Some(offset) = span.search_offset {
                let actual: String = search[offset..offset + span.text.chars().count()]
                    .iter()
                    .collect();
                assert_eq!(actual, span.text);
            } else {
                assert_eq!(span.text, "…");
            }
        }
    }
}
