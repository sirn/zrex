use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

use super::super::style::StyledSpan;
use super::super::theme::Theme;

/// Turns a model row into a renderable line, splitting spans where the fuzzy
/// match hit so matched characters can be styled independently. `width` is the
/// content columns; an active row is padded to fill them so the selection reads
/// as one strip rather than stopping at the last glyph.
pub(super) fn line(
    spans: &[StyledSpan],
    matched: &[usize],
    active: bool,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let mut parts = Vec::new();
    for span in spans {
        let mut run = String::new();
        let mut run_matched = None;
        for (char_index, ch) in span.text.chars().enumerate() {
            let hit = !matched.is_empty()
                && span
                    .search_offset
                    .is_some_and(|base| matched.binary_search(&(base + char_index)).is_ok());
            if run_matched == Some(hit) {
                run.push(ch);
                continue;
            }
            if let Some(previous) = run_matched {
                parts.push(styled(&run, span, previous, active, theme));
                run.clear();
            }
            run.push(ch);
            run_matched = Some(hit);
        }
        if let Some(previous) = run_matched {
            parts.push(styled(&run, span, previous, active, theme));
        }
    }
    let mut line = Line::from(parts);
    if active {
        let style = theme.selected_row();
        if let Some(padding) = width.checked_sub(line.width()) {
            line.spans.push(Span::raw(" ".repeat(padding)));
        }
        line = line.style(style);
    }
    line
}

fn styled(
    text: &str,
    span: &StyledSpan,
    matched: bool,
    active: bool,
    theme: &Theme,
) -> Span<'static> {
    Span::styled(text.to_owned(), theme.role(span.role, matched, active))
}

pub(super) fn hint(text: &str, theme: &Theme) -> Line<'static> {
    Line::styled(text.to_owned(), theme.muted())
}

/// Dialogs hold their rows two columns off the box border; the list sits flush.
pub(super) fn inset(mut line: Line<'static>) -> Line<'static> {
    line.spans.insert(0, Span::raw("  "));
    line
}

/// `(key, description)` pairs joined into a single dim footer line. Items
/// that do not fit are dropped whole, because a hint cut mid-word reads as a
/// different key than it is.
pub(super) fn bindings(items: &[(&str, &str)], width: usize, theme: &Theme) -> Line<'static> {
    let mut parts = Vec::with_capacity(items.len() * 2);
    let mut used = 0;
    for (key, label) in items {
        let separator = if parts.is_empty() { 0 } else { 2 };
        let need = key.width() + 1 + label.width() + separator;
        if used + need > width {
            break;
        }
        if separator > 0 {
            parts.push(Span::styled("  ", theme.muted()));
        }
        parts.push(Span::styled((*key).to_owned(), theme.key()));
        parts.push(Span::raw(" "));
        parts.push(Span::styled((*label).to_owned(), theme.muted()));
        used += need;
    }
    Line::from(parts)
}
