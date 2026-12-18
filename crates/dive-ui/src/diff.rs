use crate::appearance::ThemePalette;
use crate::icons::{Icon, icon};
use crate::selectable_text::TextSelectContext;
use gpui::{
    ClipboardItem, FontWeight, MouseButton, Rgba, SharedString, div, prelude::*, px, rgb, rgba,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    FileHeader,
    HunkHeader,
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct DiffView {
    pub title: Option<String>,
    pub lines: Vec<DiffLine>,
    pub added: usize,
    pub removed: usize,
}

/// Computes a clean line-level LCS diff between `old` and `new` with 3 lines of surrounding context
/// and `@@` hunk separators when unchanged runs are collapsed.
pub fn compute_line_diff(title: Option<String>, old: &str, new: &str) -> DiffView {
    let old_lines: Vec<&str> = split_diff_lines(old);
    let new_lines: Vec<&str> = split_diff_lines(new);

    // Build raw op sequence: (' ', old_i, new_i) | ('-', old_i, _) | ('+', _, new_i)
    let ops = diff_line_ops(&old_lines, &new_lines);

    let mut added = 0usize;
    let mut removed = 0usize;
    for &(kind, _, _) in &ops {
        match kind {
            DiffLineKind::Added => added += 1,
            DiffLineKind::Removed => removed += 1,
            _ => {}
        }
    }

    // Determine which ops to show (changed lines + 3 lines of context on each side).
    const CONTEXT: usize = 3;
    let n = ops.len();
    let mut keep = vec![false; n];
    for (i, &(kind, _, _)) in ops.iter().enumerate() {
        if kind != DiffLineKind::Context {
            let lo = i.saturating_sub(CONTEXT);
            let hi = (i + CONTEXT + 1).min(n);
            for flag in &mut keep[lo..hi] {
                *flag = true;
            }
        }
    }
    // If old == new (no changes), show up to 8 context lines so the card isn't empty.
    if added == 0 && removed == 0 {
        for flag in keep.iter_mut().take(8) {
            *flag = true;
        }
    }

    let mut out = Vec::new();
    let mut i = 0usize;
    while i < n {
        if !keep[i] {
            let skipped_start = i;
            while i < n && !keep[i] {
                i += 1;
            }
            let skipped = i - skipped_start;
            if !out.is_empty() && i < n {
                out.push(DiffLine {
                    kind: DiffLineKind::HunkHeader,
                    old_line: None,
                    new_line: None,
                    text: format!("@@ ... {skipped} unchanged lines ... @@"),
                });
            }
            continue;
        }
        let (kind, oi, ni) = ops[i];
        let text = match kind {
            DiffLineKind::Removed => old_lines[oi].to_string(),
            DiffLineKind::Added | DiffLineKind::Context => new_lines[ni].to_string(),
            _ => String::new(),
        };
        out.push(DiffLine {
            kind,
            old_line: (kind != DiffLineKind::Added).then_some(oi + 1),
            new_line: (kind != DiffLineKind::Removed).then_some(ni + 1),
            text,
        });
        i += 1;
    }

    DiffView {
        title,
        lines: out,
        added,
        removed,
    }
}

/// Builds an all-added diff view for newly written files (`write_file`).
pub fn compute_added_file_diff(title: Option<String>, content: &str) -> DiffView {
    let raw = split_diff_lines(content);
    let added = raw.len();
    let lines = raw
        .into_iter()
        .enumerate()
        .map(|(idx, line)| DiffLine {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(idx + 1),
            text: line.to_string(),
        })
        .collect();
    DiffView {
        title,
        lines,
        added,
        removed: 0,
    }
}

/// Heuristic detector for unified diff outputs (e.g. `git diff`, `git show`, `diff -u`).
pub fn looks_like_unified_diff(text: &str) -> bool {
    let mut saw_hunk = false;
    let mut saw_header = false;
    let mut saw_change = false;
    for line in text.lines().take(120) {
        if line.starts_with("diff --git ") || line.starts_with("--- ") || line.starts_with("+++ ") {
            saw_header = true;
        } else if line.starts_with("@@ ") && line.contains(" @@") {
            saw_hunk = true;
        } else if (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
        {
            saw_change = true;
        }
        if saw_hunk && (saw_header || saw_change) {
            return true;
        }
    }
    saw_header && saw_change
}

/// Parses a standard unified diff (`git diff`, `diff -u`, or markdown ```` ```diff ````)
/// into structured `DiffLine` rows with accurate old/new line numbers and `+/-` counts.
pub fn parse_unified_diff(title: Option<String>, text: &str) -> DiffView {
    let mut lines = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut old_ln: Option<usize> = None;
    let mut new_ln: Option<usize> = None;

    for raw in text.lines() {
        if raw.starts_with("diff --git ")
            || raw.starts_with("index ")
            || raw.starts_with("new file mode")
            || raw.starts_with("deleted file mode")
            || raw.starts_with("--- ")
            || raw.starts_with("+++ ")
        {
            lines.push(DiffLine {
                kind: DiffLineKind::FileHeader,
                old_line: None,
                new_line: None,
                text: raw.to_string(),
            });
        } else if raw.starts_with("@@") {
            if let Some((o, n)) = parse_hunk_starts(raw) {
                old_ln = Some(o);
                new_ln = Some(n);
            }
            lines.push(DiffLine {
                kind: DiffLineKind::HunkHeader,
                old_line: None,
                new_line: None,
                text: raw.to_string(),
            });
        } else if let Some(rest) = raw.strip_prefix('+') {
            added += 1;
            let nl = new_ln;
            if let Some(ref mut n) = new_ln {
                *n += 1;
            }
            lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: nl,
                text: rest.to_string(),
            });
        } else if let Some(rest) = raw.strip_prefix('-') {
            removed += 1;
            let ol = old_ln;
            if let Some(ref mut o) = old_ln {
                *o += 1;
            }
            lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_line: ol,
                new_line: None,
                text: rest.to_string(),
            });
        } else {
            let rest = raw.strip_prefix(' ').unwrap_or(raw);
            let ol = old_ln;
            let nl = new_ln;
            if let Some(ref mut o) = old_ln {
                *o += 1;
            }
            if let Some(ref mut n) = new_ln {
                *n += 1;
            }
            lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: ol,
                new_line: nl,
                text: rest.to_string(),
            });
        }
    }

    DiffView {
        title,
        lines,
        added,
        removed,
    }
}

/// Computes `(added, removed)` line counts for an `edit_file`, `multi_edit`, or `write_file` call
/// so collapsed tool rows can display crisp green `+N` / red `-M` badges at a glance.
pub fn summarize_tool_diff_stats(tool_name: &str, args_json: &str) -> Option<(usize, usize)> {
    let v: serde_json::Value = serde_json::from_str(args_json).ok()?;
    match tool_name {
        "edit_file" => {
            let old_s = v["old_string"].as_str()?;
            let new_s = v["new_string"].as_str()?;
            let diff = compute_line_diff(None, old_s, new_s);
            Some((diff.added, diff.removed))
        }
        "multi_edit" => {
            let edits = v["edits"].as_array()?;
            let mut total_add = 0usize;
            let mut total_rem = 0usize;
            for item in edits {
                if let (Some(old_s), Some(new_s)) =
                    (item["old_string"].as_str(), item["new_string"].as_str())
                {
                    let d = compute_line_diff(None, old_s, new_s);
                    total_add += d.added;
                    total_rem += d.removed;
                }
            }
            Some((total_add, total_rem))
        }
        "write_file" => {
            let content = v["content"].as_str()?;
            let lines = split_diff_lines(content).len();
            Some((lines, 0))
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct DiffPalette {
    add_bg: Rgba,
    add_gutter_bg: Rgba,
    add_fg: Rgba,
    rem_bg: Rgba,
    rem_gutter_bg: Rgba,
    rem_fg: Rgba,
    hunk_bg: Rgba,
    hunk_fg: Rgba,
    header_fg: Rgba,
    ctx_fg: Rgba,
    ln_fg: Rgba,
}

fn diff_palette(theme: ThemePalette) -> DiffPalette {
    if theme.is_dark {
        DiffPalette {
            add_bg: rgba(0x16a34a24),
            add_gutter_bg: rgba(0x22c55e36),
            add_fg: rgb(0x86efac),
            rem_bg: rgba(0xef444424),
            rem_gutter_bg: rgba(0xf8717136),
            rem_fg: rgb(0xfca5a5),
            hunk_bg: rgba(0x3b82f61c),
            hunk_fg: rgb(theme.accent),
            header_fg: rgb(theme.text_muted),
            ctx_fg: rgb(theme.text_secondary),
            ln_fg: rgb(theme.text_faint),
        }
    } else {
        DiffPalette {
            add_bg: rgba(0x16a34a1c),
            add_gutter_bg: rgba(0x16a34a30),
            add_fg: rgb(0x166534),
            rem_bg: rgba(0xdc26261a),
            rem_gutter_bg: rgba(0xdc26262e),
            rem_fg: rgb(0x991b1b),
            hunk_bg: rgba(0x2563eb14),
            hunk_fg: rgb(theme.accent),
            header_fg: rgb(theme.text_muted),
            ctx_fg: rgb(theme.text_secondary),
            ln_fg: rgb(theme.text_faint),
        }
    }
}

/// Renders a crisp red/green diff card (no inner vertical scroll trap — relies on outer document
/// scroll with optional `max_lines` preview cap).
#[allow(clippy::too_many_arguments)]
pub fn render_diff_card<V: 'static>(
    id_prefix: &str,
    diff: &DiffView,
    theme: ThemePalette,
    code_font: &str,
    code_size: f32,
    max_lines: Option<usize>,
    show_header: bool,
    select_ctx: Option<&TextSelectContext>,
    cx: &mut gpui::Context<V>,
) -> gpui::AnyElement {
    let dp = diff_palette(theme);
    let font_ss = SharedString::from(code_font.to_string());
    let has_line_nums = diff
        .lines
        .iter()
        .any(|l| l.old_line.is_some() || l.new_line.is_some());

    let shown_lines = match max_lines {
        Some(limit) => diff.lines.len().min(limit),
        None => diff.lines.len(),
    };
    let copy_raw = format_diff_as_plain_text(diff);

    let mut card = div()
        .w_full()
        .min_w_0()
        .rounded_lg()
        .overflow_hidden()
        .bg(rgb(theme.code_bg))
        .border_1()
        .border_color(rgb(theme.border_subtle))
        .flex()
        .flex_col();

    if show_header {
        let title = diff.title.clone().unwrap_or_else(|| "diff".to_string());
        card = card.child(
            div()
                .w_full()
                .px_2p5()
                .py_1()
                .bg(rgb(theme.code_header_bg))
                .border_b_1()
                .border_color(rgb(theme.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .min_w_0()
                        .gap_1p5()
                        .child(icon(Icon::FileDiff, 12.0, theme.text_muted))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.text_secondary))
                                .child(title),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_shrink_0()
                        .gap_1p5()
                        .when(diff.added > 0, |el| {
                            el.child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(dp.add_fg)
                                    .child(format!("+{}", diff.added)),
                            )
                        })
                        .when(diff.removed > 0, |el| {
                            el.child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(dp.rem_fg)
                                    .child(format!("-{}", diff.removed)),
                            )
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("{id_prefix}-diff-copy")))
                                .size(px(20.0))
                                .rounded_md()
                                .hover(move |s| s.bg(rgb(theme.row_hover)))
                                .cursor_pointer()
                                .flex()
                                .items_center()
                                .justify_center()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |_, _, _, cx| {
                                        cx.stop_propagation();
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_raw.clone(),
                                        ));
                                    }),
                                )
                                .child(icon(Icon::Copy, 11.5, theme.text_muted)),
                        ),
                ),
        );
    }

    let mut body = div()
        .id(SharedString::from(format!("{id_prefix}-diff-body")))
        .w_full()
        .min_w_0()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .py_1()
        .flex()
        .flex_col()
        .font_family(font_ss)
        .text_size(px(code_size))
        .line_height(px((code_size * 1.48).max(16.0)));

    for (idx, line) in diff.lines.iter().take(shown_lines).enumerate() {
        let (row_bg, gutter_bg, sign, fg) = match line.kind {
            DiffLineKind::Added => (dp.add_bg, dp.add_gutter_bg, "+", dp.add_fg),
            DiffLineKind::Removed => (dp.rem_bg, dp.rem_gutter_bg, "-", dp.rem_fg),
            DiffLineKind::HunkHeader => (dp.hunk_bg, dp.hunk_bg, "", dp.hunk_fg),
            DiffLineKind::FileHeader => (rgba(0x00000000), rgba(0x00000000), "", dp.header_fg),
            DiffLineKind::Context => (rgba(0x00000000), rgba(0x00000000), " ", dp.ctx_fg),
        };

        let mut row = div()
            .w_full()
            .min_w_0()
            .bg(row_bg)
            .flex()
            .flex_row()
            .items_start();

        if has_line_nums
            && !matches!(
                line.kind,
                DiffLineKind::HunkHeader | DiffLineKind::FileHeader
            )
        {
            let old_str = line
                .old_line
                .map(|n| format!("{n:>3}"))
                .unwrap_or_else(|| "   ".to_string());
            let new_str = line
                .new_line
                .map(|n| format!("{n:>3}"))
                .unwrap_or_else(|| "   ".to_string());
            row = row.child(
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .bg(gutter_bg)
                    .text_color(dp.ln_fg)
                    .whitespace_nowrap()
                    .child(format!("{old_str} {new_str}")),
            );
        }

        if !sign.is_empty() {
            row = row.child(
                div()
                    .flex_shrink_0()
                    .w(px(16.0))
                    .pl_1()
                    .bg(gutter_bg)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(fg)
                    .child(sign),
            );
        }

        let display_text = if line.text.is_empty() {
            " ".to_string()
        } else {
            line.text.clone()
        };
        let code_cell = div()
            .flex_1()
            .min_w_0()
            .px_2()
            .text_color(fg)
            .whitespace_nowrap();
        let code_cell = if let Some(ctx) = select_ctx {
            code_cell.child(ctx.wrap_plain(
                SharedString::from(format!("{id_prefix}-dl-{idx}")),
                display_text,
            ))
        } else {
            code_cell.child(display_text)
        };
        row = row.child(code_cell);
        body = body.child(row);
    }

    card = card.child(body);
    card.into_any_element()
}

/// Renders raw unified diff lines for the side-panel Git Changes pane (compact, no outer card border).
pub fn render_panel_diff_lines(
    diff: &DiffView,
    theme: ThemePalette,
    code_font: &str,
    code_size: f32,
    max_lines: usize,
) -> gpui::AnyElement {
    let dp = diff_palette(theme);
    let mut col = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .font_family(SharedString::from(code_font.to_string()))
        .text_size(px(code_size))
        .line_height(px((code_size * 1.48).max(15.0)));

    for line in diff.lines.iter().take(max_lines) {
        let (row_bg, gutter_bg, sign, fg) = match line.kind {
            DiffLineKind::Added => (dp.add_bg, dp.add_gutter_bg, "+", dp.add_fg),
            DiffLineKind::Removed => (dp.rem_bg, dp.rem_gutter_bg, "-", dp.rem_fg),
            DiffLineKind::HunkHeader => (dp.hunk_bg, dp.hunk_bg, "", dp.hunk_fg),
            DiffLineKind::FileHeader => (rgba(0x00000000), rgba(0x00000000), "", dp.header_fg),
            DiffLineKind::Context => (rgba(0x00000000), rgba(0x00000000), " ", dp.ctx_fg),
        };

        let mut row = div()
            .w_full()
            .min_w_0()
            .bg(row_bg)
            .flex()
            .flex_row()
            .items_start();

        if !matches!(
            line.kind,
            DiffLineKind::HunkHeader | DiffLineKind::FileHeader
        ) {
            let ln = line
                .new_line
                .or(line.old_line)
                .map(|n| format!("{n:>4}"))
                .unwrap_or_else(|| "    ".to_string());
            row = row
                .child(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .bg(gutter_bg)
                        .text_color(dp.ln_fg)
                        .whitespace_nowrap()
                        .child(ln),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(14.0))
                        .pl_0p5()
                        .bg(gutter_bg)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(fg)
                        .child(sign),
                );
        }

        row = row.child(
            div()
                .flex_1()
                .min_w_0()
                .px_1p5()
                .text_color(fg)
                .whitespace_nowrap()
                .child(if line.text.is_empty() {
                    " ".to_string()
                } else {
                    line.text.clone()
                }),
        );
        col = col.child(row);
    }

    col.into_any_element()
}

fn format_diff_as_plain_text(diff: &DiffView) -> String {
    let mut out = String::new();
    for line in &diff.lines {
        match line.kind {
            DiffLineKind::Added => {
                out.push('+');
                out.push_str(&line.text);
            }
            DiffLineKind::Removed => {
                out.push('-');
                out.push_str(&line.text);
            }
            DiffLineKind::Context => {
                out.push(' ');
                out.push_str(&line.text);
            }
            DiffLineKind::HunkHeader | DiffLineKind::FileHeader => {
                out.push_str(&line.text);
            }
        }
        out.push('\n');
    }
    out
}

fn split_diff_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    s.lines().collect()
}

fn parse_hunk_starts(header: &str) -> Option<(usize, usize)> {
    // Format: @@ -old_start[,old_count] +new_start[,new_count] @@ ...
    let inner = header.strip_prefix("@@")?.split("@@").next()?.trim();
    let mut parts = inner.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

fn diff_line_ops(old: &[&str], new: &[&str]) -> Vec<(DiffLineKind, usize, usize)> {
    // Strip common prefix & suffix first so even large files with localized edits stay tiny for LCS.
    let mut prefix = 0usize;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(old.len() + new.len());
    for i in 0..prefix {
        ops.push((DiffLineKind::Context, i, i));
    }

    let mid_old = &old[prefix..old.len() - suffix];
    let mid_new = &new[prefix..new.len() - suffix];
    let m = mid_old.len();
    let n = mid_new.len();

    if m == 0 {
        for j in 0..n {
            ops.push((DiffLineKind::Added, 0, prefix + j));
        }
    } else if n == 0 {
        for i in 0..m {
            ops.push((DiffLineKind::Removed, prefix + i, 0));
        }
    } else if m * n <= 250_000 {
        // Exact LCS DP on the differing middle slice.
        let cols = n + 1;
        let mut dp = vec![0u32; (m + 1) * cols];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * cols + j] = if mid_old[i] == mid_new[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < m && j < n {
            if mid_old[i] == mid_new[j] {
                ops.push((DiffLineKind::Context, prefix + i, prefix + j));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                ops.push((DiffLineKind::Removed, prefix + i, 0));
                i += 1;
            } else {
                ops.push((DiffLineKind::Added, 0, prefix + j));
                j += 1;
            }
        }
        while i < m {
            ops.push((DiffLineKind::Removed, prefix + i, 0));
            i += 1;
        }
        while j < n {
            ops.push((DiffLineKind::Added, 0, prefix + j));
            j += 1;
        }
    } else {
        // Linear fallback for massive edits so frame time stays sub-millisecond.
        for i in 0..m {
            ops.push((DiffLineKind::Removed, prefix + i, 0));
        }
        for j in 0..n {
            ops.push((DiffLineKind::Added, 0, prefix + j));
        }
    }

    let old_tail_start = old.len() - suffix;
    let new_tail_start = new.len() - suffix;
    for k in 0..suffix {
        ops.push((
            DiffLineKind::Context,
            old_tail_start + k,
            new_tail_start + k,
        ));
    }

    ops
}

/// Helper used by markdown code blocks to detect diff/patch languages.
pub fn is_diff_language(lang: &str) -> bool {
    matches!(lang.trim().to_ascii_lowercase().as_str(), "diff" | "patch")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_line_level_lcs_diff_with_counts_and_context() {
        let old = "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"{}\", a + b);\n}\n";
        let new = "fn main() {\n    let a = 1;\n    let b = 20;\n    let c = 3;\n    println!(\"{}\", a + b + c);\n}\n";
        let d = compute_line_diff(Some("src/main.rs".into()), old, new);
        assert_eq!(d.removed, 2);
        assert_eq!(d.added, 3);
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == DiffLineKind::Removed && l.text.contains("b = 2;"))
        );
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == DiffLineKind::Added && l.text.contains("b = 20;"))
        );
        assert!(
            d.lines
                .iter()
                .any(|l| l.kind == DiffLineKind::Context && l.text.contains("let a = 1;"))
        );
    }

    #[test]
    fn parses_unified_diff_line_numbers_and_detects_format() {
        let raw = "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -10,3 +10,4 @@\n ctx\n-old\n+new1\n+new2\n";
        assert!(looks_like_unified_diff(raw));
        let d = parse_unified_diff(None, raw);
        assert_eq!(d.removed, 1);
        assert_eq!(d.added, 2);
        let added_lines: Vec<_> = d
            .lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Added)
            .collect();
        assert_eq!(added_lines[0].new_line, Some(11));
        assert_eq!(added_lines[1].new_line, Some(12));
    }
}
