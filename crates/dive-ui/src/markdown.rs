use crate::appearance::ThemePalette;
use crate::icons::{Icon, icon};
use crate::selectable_text::{FileIconKind, LinkSpan, TextSelectContext};
use gpui::{
    AnyElement, ClipboardItem, Context, FontStyle, FontWeight, HighlightStyle, Hsla, MouseButton,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, div, prelude::*, px, rgb, rgba,
};
use std::ops::Range;

/// Render a smooth left-to-right shimmer highlight wave across `text` (T3-style working glow).
pub fn shimmer_text(text: &str, elapsed_secs: f32, base_rgb: u32, peak_rgb: u32) -> StyledText {
    let chars: Vec<(usize, usize)> = text
        .char_indices()
        .map(|(i, c)| (i, i + c.len_utf8()))
        .collect();
    let n = chars.len();
    if n == 0 {
        return StyledText::new(SharedString::from(""));
    }
    let span = (n as f32 + 12.0).max(18.0);
    let center = ((elapsed_secs * 16.0) % span) - 6.0;
    let br = ((base_rgb >> 16) & 0xff) as f32;
    let bg = ((base_rgb >> 8) & 0xff) as f32;
    let bb = (base_rgb & 0xff) as f32;
    let pr = ((peak_rgb >> 16) & 0xff) as f32;
    let pg = ((peak_rgb >> 8) & 0xff) as f32;
    let pb = (peak_rgb & 0xff) as f32;

    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(n);
    for (idx, (start, end)) in chars.into_iter().enumerate() {
        let dist = (idx as f32 - center) / 3.2;
        let glow = (-dist * dist).exp().clamp(0.0, 1.0);
        let r = (br + (pr - br) * glow).round().clamp(0.0, 255.0) as u32;
        let g = (bg + (pg - bg) * glow).round().clamp(0.0, 255.0) as u32;
        let b = (bb + (pb - bb) * glow).round().clamp(0.0, 255.0) as u32;
        let col: Hsla = rgb((r << 16) | (g << 8) | b).into();
        highlights.push((
            start..end,
            HighlightStyle {
                color: Some(col),
                ..Default::default()
            },
        ));
    }
    StyledText::new(SharedString::from(text.to_string())).with_highlights(highlights)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MdBlock {
    Heading {
        level: u8,
        text: String,
    },
    CodeBlock {
        lang: String,
        code: String,
    },
    DisplayMath {
        expr: String,
    },
    Blockquote {
        text: String,
    },
    ListItem {
        indent: usize,
        marker: String,
        text: String,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Rule,
    Paragraph(String),
}

fn is_rule_line(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 3 {
        return false;
    }
    let ch = t.chars().next().unwrap();
    matches!(ch, '-' | '*' | '_')
        && t.chars().all(|c| c == ch || c == ' ')
        && t.chars().filter(|&c| c == ch).count() >= 3
}

fn parse_heading(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if rest.starts_with(' ') || rest.is_empty() {
            return Some((
                hashes as u8,
                rest.trim().trim_end_matches('#').trim().to_string(),
            ));
        }
    }
    None
}

fn parse_list_item(line: &str) -> Option<(usize, String, String)> {
    let spaces = line
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let rest = &line[spaces..];
    for prefix in ["- [x] ", "- [X] ", "- [ ] "] {
        if let Some(body) = rest.strip_prefix(prefix) {
            let mark = if prefix.contains('x') || prefix.contains('X') {
                "☑"
            } else {
                "☐"
            };
            return Some((spaces / 2, mark.into(), body.to_string()));
        }
    }
    for prefix in ["- ", "* ", "+ "] {
        if let Some(body) = rest.strip_prefix(prefix) {
            return Some((spaces / 2, "•".into(), body.to_string()));
        }
    }
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let after = &rest[digits..];
        if let Some(body) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            return Some((
                spaces / 2,
                format!("{}.", &rest[..digits]),
                body.to_string(),
            ));
        }
    }
    None
}

fn split_table_row(line: &str) -> Vec<String> {
    let t = line.trim().trim_start_matches('|').trim_end_matches('|');
    t.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_table_separator(line: &str) -> bool {
    let t = line.trim();
    if !t.contains('-') {
        return false;
    }
    let cells = split_table_row(t);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let s = c.trim();
            !s.is_empty() && s.chars().all(|ch| matches!(ch, '-' | ':' | ' ')) && s.contains('-')
        })
}

fn parse_blocks(src: &str) -> Vec<MdBlock> {
    let lines: Vec<&str> = src.lines().collect();
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Fenced code block (``` or ~~~) — streaming-safe even while unclosed.
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fence_char = trimmed.chars().next().unwrap();
            let fence_len = trimmed.chars().take_while(|&c| c == fence_char).count();
            let lang = trimmed[fence_len..]
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                let lt = lines[i].trim();
                if lt.chars().take_while(|&c| c == fence_char).count() >= fence_len
                    && lt.trim_matches(fence_char).trim().is_empty()
                {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(MdBlock::CodeBlock {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Display math block: $$ ... $$ or \[ ... \] (single-line or multi-line, streaming-safe).
        if let Some(after) = trimmed.strip_prefix("$$") {
            if let Some(inner) = after.strip_suffix("$$")
                && !after.is_empty()
                && inner.len() + 2 == after.len()
            {
                blocks.push(MdBlock::DisplayMath {
                    expr: inner.trim().to_string(),
                });
                i += 1;
                continue;
            }
            let mut math_lines = Vec::new();
            if !after.trim().is_empty() {
                math_lines.push(after.trim().to_string());
            }
            i += 1;
            while i < lines.len() {
                let lt = lines[i].trim();
                if let Some(before) = lt.strip_suffix("$$") {
                    if !before.trim().is_empty() {
                        math_lines.push(before.trim().to_string());
                    }
                    i += 1;
                    break;
                }
                math_lines.push(lines[i].to_string());
                i += 1;
            }
            blocks.push(MdBlock::DisplayMath {
                expr: math_lines.join("\n").trim().to_string(),
            });
            continue;
        }
        if let Some(after) = trimmed.strip_prefix(r"\[") {
            if let Some(inner) = after.strip_suffix(r"\]") {
                blocks.push(MdBlock::DisplayMath {
                    expr: inner.trim().to_string(),
                });
                i += 1;
                continue;
            }
            let mut math_lines = Vec::new();
            if !after.trim().is_empty() {
                math_lines.push(after.trim().to_string());
            }
            i += 1;
            while i < lines.len() {
                let lt = lines[i].trim();
                if let Some(before) = lt.strip_suffix(r"\]") {
                    if !before.trim().is_empty() {
                        math_lines.push(before.trim().to_string());
                    }
                    i += 1;
                    break;
                }
                math_lines.push(lines[i].to_string());
                i += 1;
            }
            blocks.push(MdBlock::DisplayMath {
                expr: math_lines.join("\n").trim().to_string(),
            });
            continue;
        }

        // Heading
        if let Some((level, text)) = parse_heading(line) {
            blocks.push(MdBlock::Heading { level, text });
            i += 1;
            continue;
        }

        // Horizontal rule
        if is_rule_line(line) {
            blocks.push(MdBlock::Rule);
            i += 1;
            continue;
        }

        // GFM Table
        if trimmed.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1]) {
            let headers = split_table_row(line);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let lt = lines[i].trim();
                if lt.is_empty() || !lt.contains('|') {
                    break;
                }
                rows.push(split_table_row(lines[i]));
                i += 1;
            }
            blocks.push(MdBlock::Table { headers, rows });
            continue;
        }

        // Blockquote
        if trimmed.starts_with('>') {
            let mut q_lines = Vec::new();
            while i < lines.len() && lines[i].trim_start().starts_with('>') {
                let rest = lines[i].trim_start().trim_start_matches('>');
                q_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
                i += 1;
            }
            blocks.push(MdBlock::Blockquote {
                text: q_lines.join("\n"),
            });
            continue;
        }

        // List item
        if let Some((indent, marker, text)) = parse_list_item(line) {
            blocks.push(MdBlock::ListItem {
                indent,
                marker,
                text,
            });
            i += 1;
            continue;
        }

        // Paragraph (group consecutive plain lines until next block starter)
        let mut p_lines = vec![line];
        i += 1;
        while i < lines.len() {
            let next = lines[i];
            let nt = next.trim();
            if nt.is_empty()
                || nt.starts_with("```")
                || nt.starts_with("~~~")
                || nt.starts_with("$$")
                || nt.starts_with(r"\[")
                || nt.starts_with('>')
                || parse_heading(next).is_some()
                || is_rule_line(next)
                || parse_list_item(next).is_some()
                || (nt.contains('|') && i + 1 < lines.len() && is_table_separator(lines[i + 1]))
            {
                break;
            }
            p_lines.push(next);
            i += 1;
        }
        blocks.push(MdBlock::Paragraph(p_lines.join("\n")));
    }

    blocks
}

// ---------------------------------------------------------------------------
// Inline Markdown + Inline LaTeX -> GPUI StyledText
// ---------------------------------------------------------------------------

/// Parse a Markdown link `[label](url)` as a local file reference and format it cleanly as
/// `filename.ext` or `filename.ext · L496–500` with its Material-style file icon kind.
/// Returns `None` for web URLs (`http://`, `https://`, `mailto:`) or non-file targets.
fn parse_file_link(label: &str, url: &str) -> Option<(String, FileIconKind)> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:")
        || trimmed.starts_with('#')
    {
        return None;
    }

    let is_explicit_file = trimmed.starts_with("file://")
        || trimmed.starts_with('/')
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with("~/");

    let without_scheme = trimmed.strip_prefix("file://").unwrap_or(trimmed);

    // Split optional `#L10` / `#L10-L20` fragment, then optional `:10` / `:10-20` suffix.
    let (path_no_frag, frag) = match without_scheme.split_once('#') {
        Some((p, f)) => (p, Some(f)),
        None => (without_scheme, None),
    };
    let (clean_path, colon_loc) = split_colon_line_suffix(path_no_frag);

    let basename = clean_path
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())?;

    // Require either an explicit path prefix or a recognized filename with extension.
    let has_ext = basename
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && (1..=8).contains(&ext.len()));
    if !is_explicit_file && !has_ext {
        return None;
    }

    // Extract line range from URL fragment (`#L496-L500`), URL `:496-500`, or label `:496-500`.
    let line_spec = frag
        .and_then(format_line_spec)
        .or_else(|| colon_loc.and_then(format_line_spec))
        .or_else(|| {
            let (_, lbl_loc) = split_colon_line_suffix(label.trim());
            lbl_loc.and_then(format_line_spec)
        });

    let display = match line_spec {
        Some(spec) => format!("{basename} · {spec}"),
        None => basename.to_string(),
    };
    Some((display, FileIconKind::from_filename(basename)))
}

fn split_colon_line_suffix(s: &str) -> (&str, Option<&str>) {
    let bytes = s.as_bytes();
    // Look for `:<digits>` near the end (e.g. `foo.rs:70`, `foo.rs:496-500`, `foo.rs:70:4`).
    for (idx, b) in bytes.iter().enumerate() {
        if *b == b':' && idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit() {
            let suffix = &s[idx + 1..];
            if suffix
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b'-' | b':' | b'L' | b'l'))
            {
                return (&s[..idx], Some(suffix));
            }
        }
    }
    (s, None)
}

fn format_line_spec(raw: &str) -> Option<String> {
    let s = raw.trim().trim_start_matches(['L', 'l']);
    if s.is_empty() {
        return None;
    }
    if let Some((start_raw, end_raw)) = s.split_once('-') {
        let start: u32 = start_raw
            .trim_start_matches(['L', 'l'])
            .split(':')
            .next()?
            .parse()
            .ok()?;
        let end: u32 = end_raw
            .trim_start_matches(['L', 'l'])
            .split(':')
            .next()?
            .parse()
            .ok()?;
        return if end > start {
            Some(format!("L{start}–{end}"))
        } else {
            Some(format!("L{start}"))
        };
    }
    let line: u32 = s.split(':').next()?.parse().ok()?;
    Some(format!("L{line}"))
}

fn render_inline_styled(
    src: &str,
    base_color: u32,
    palette: ThemePalette,
) -> (StyledText, SharedString, Vec<LinkSpan>) {
    let mut out = String::with_capacity(src.len());
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut links: Vec<LinkSpan> = Vec::new();
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    let math_fg = if palette.is_dark { 0xd8b4fe } else { 0x6d28d9 };
    let math_bg = if palette.is_dark {
        0x1f2236aa
    } else {
        0xede9fecc
    };
    let code_bg = if palette.is_dark {
        0x262933cc
    } else {
        0xe8eaefcc
    };
    // Calm, low-fatigue link teal (avoids overly saturated accent blue).
    let link_fg = if palette.is_dark { 0x62a9bd } else { 0x2a6f82 };
    let mut link_underline_col: Hsla = rgb(link_fg).into();
    link_underline_col.a = if palette.is_dark { 0.45 } else { 0.42 };

    let push_styled = |out: &mut String,
                       highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
                       text: &str,
                       style: HighlightStyle| {
        if text.is_empty() {
            return;
        }
        let start = out.len();
        out.push_str(text);
        let end = out.len();
        highlights.push((start..end, style));
    };

    while i < len {
        let rest = &src[i..];

        // Escaped character
        if bytes[i] == b'\\' && i + 1 < len {
            // Inline LaTeX \( ... \)
            if let Some(after_open) = rest.strip_prefix(r"\(")
                && let Some(close) = after_open.find(r"\)")
            {
                let math = render_latex_inline(&after_open[..close]);
                push_styled(
                    &mut out,
                    &mut highlights,
                    &format!(" {math} "),
                    HighlightStyle {
                        color: Some(rgb(math_fg).into()),
                        font_style: Some(FontStyle::Italic),
                        background_color: Some(rgba(math_bg).into()),
                        ..Default::default()
                    },
                );
                i += 2 + close + 2;
                continue;
            }
            let next_ch = rest[1..].chars().next().unwrap();
            if matches!(next_ch, '*' | '_' | '`' | '[' | ']' | '$' | '\\' | '~') {
                out.push(next_ch);
                i += 1 + next_ch.len_utf8();
                continue;
            }
        }

        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end_rel) = rest[1..].find('`')
        {
            let code = &rest[1..1 + end_rel];
            push_styled(
                &mut out,
                &mut highlights,
                &format!(" {code} "),
                HighlightStyle {
                    color: Some(rgb(palette.text_secondary).into()),
                    background_color: Some(rgba(code_bg).into()),
                    ..Default::default()
                },
            );
            i += 1 + end_rel + 1;
            continue;
        }

        // Inline LaTeX: $...$ (avoid currency like "$100 " followed by space after opening $)
        if bytes[i] == b'$' && !rest.starts_with("$$") {
            let after_open = &rest[1..];
            if !after_open.starts_with(' ')
                && let Some(end_rel) = find_closing_dollar(after_open)
            {
                let raw_math = &after_open[..end_rel];
                if !raw_math.trim().is_empty() && !raw_math.ends_with(' ') {
                    let math = render_latex_inline(raw_math);
                    push_styled(
                        &mut out,
                        &mut highlights,
                        &format!(" {math} "),
                        HighlightStyle {
                            color: Some(rgb(math_fg).into()),
                            font_style: Some(FontStyle::Italic),
                            background_color: Some(rgba(math_bg).into()),
                            ..Default::default()
                        },
                    );
                    i += 1 + end_rel + 1;
                    continue;
                }
            }
        }

        // Bold + Italic: ***...***
        if let Some(after_open) = rest.strip_prefix("***")
            && let Some(end_rel) = after_open.find("***")
        {
            let inner = &after_open[..end_rel];
            push_styled(
                &mut out,
                &mut highlights,
                inner,
                HighlightStyle {
                    color: Some(rgb(palette.text).into()),
                    font_weight: Some(FontWeight::BOLD),
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
            );
            i += 3 + end_rel + 3;
            continue;
        }

        // Bold: **...** or __...__
        if rest.starts_with("**") || rest.starts_with("__") {
            let delim = &rest[..2];
            if let Some(end_rel) = rest[2..].find(delim) {
                let inner = &rest[2..2 + end_rel];
                if !inner.is_empty() {
                    push_styled(
                        &mut out,
                        &mut highlights,
                        inner,
                        HighlightStyle {
                            color: Some(rgb(palette.text).into()),
                            font_weight: Some(FontWeight::SEMIBOLD),
                            ..Default::default()
                        },
                    );
                    i += 2 + end_rel + 2;
                    continue;
                }
            }
        }

        // Strikethrough: ~~...~~
        if let Some(after_open) = rest.strip_prefix("~~")
            && let Some(end_rel) = after_open.find("~~")
        {
            let inner = &after_open[..end_rel];
            push_styled(
                &mut out,
                &mut highlights,
                inner,
                HighlightStyle {
                    color: Some(rgb(palette.text_muted).into()),
                    strikethrough: Some(StrikethroughStyle {
                        thickness: px(1.0),
                        color: Some(rgb(palette.text_muted).into()),
                    }),
                    ..Default::default()
                },
            );
            i += 2 + end_rel + 2;
            continue;
        }

        // Italic: *...*
        if bytes[i] == b'*'
            && !rest.starts_with("* ")
            && let Some(end_rel) = rest[1..].find('*')
        {
            let inner = &rest[1..1 + end_rel];
            if !inner.is_empty() && !inner.ends_with(' ') {
                push_styled(
                    &mut out,
                    &mut highlights,
                    inner,
                    HighlightStyle {
                        color: Some(rgb(base_color).into()),
                        font_style: Some(FontStyle::Italic),
                        ..Default::default()
                    },
                );
                i += 1 + end_rel + 1;
                continue;
            }
        }

        // Markdown link: [label](url)
        if bytes[i] == b'['
            && let Some(mid) = rest[1..].find("](")
        {
            let after_mid = &rest[1 + mid + 2..];
            if let Some(end_paren) = after_mid.find(')') {
                let label = &rest[1..1 + mid];
                let url = &after_mid[..end_paren];
                let start = out.len();
                if let Some((display, icon_kind)) = parse_file_link(label, url) {
                    // Reserve inline em+thin space slot for Material file icon; no harsh underline.
                    out.push_str("\u{2003}\u{2009}");
                    push_styled(
                        &mut out,
                        &mut highlights,
                        &display,
                        HighlightStyle {
                            color: Some(rgb(link_fg).into()),
                            ..Default::default()
                        },
                    );
                    links.push(LinkSpan {
                        byte_range: start..out.len(),
                        target: url.to_string(),
                        file_icon: Some(icon_kind),
                        badge: None,
                    });
                } else {
                    push_styled(
                        &mut out,
                        &mut highlights,
                        label,
                        HighlightStyle {
                            color: Some(rgb(link_fg).into()),
                            underline: Some(UnderlineStyle {
                                thickness: px(1.0),
                                color: Some(link_underline_col),
                                wavy: false,
                            }),
                            ..Default::default()
                        },
                    );
                    if !url.trim().is_empty() {
                        links.push(LinkSpan {
                            byte_range: start..out.len(),
                            target: url.to_string(),
                            file_icon: None,
                            badge: None,
                        });
                    }
                }
                i += 1 + mid + 2 + end_paren + 1;
                continue;
            }
        }

        let ch = rest.chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    let plain = SharedString::from(out);
    let styled = StyledText::new(plain.clone()).with_highlights(highlights);
    (styled, plain, links)
}

fn find_closing_dollar(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            return Some(i);
        }
        if bytes[i] == b'\n' {
            return None;
        }
        i += 1;
    }
    None
}

// ---------------------------------------------------------------------------
// LaTeX Math Parser & Renderer (Unicode inline + Structured GPUI display)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum MathNode {
    Text(String),
    Frac(Vec<MathNode>, Vec<MathNode>),
    Sqrt {
        index: Option<Vec<MathNode>>,
        body: Vec<MathNode>,
    },
    Script {
        base: Box<MathNode>,
        sub: Option<Vec<MathNode>>,
        sup: Option<Vec<MathNode>>,
    },
    BigOp {
        symbol: String,
        sub: Option<Vec<MathNode>>,
        sup: Option<Vec<MathNode>>,
    },
    Matrix {
        left: String,
        right: String,
        rows: Vec<Vec<Vec<MathNode>>>,
    },
    Group(Vec<MathNode>),
}

fn read_braced_arg(s: &str, pos: &mut usize) -> String {
    skip_ws(s, pos);
    if *pos >= s.len() {
        return String::new();
    }
    let bytes = s.as_bytes();
    if bytes[*pos] == b'{' {
        *pos += 1;
        let start = *pos;
        let mut depth = 1usize;
        while *pos < bytes.len() && depth > 0 {
            match bytes[*pos] {
                b'\\' => *pos = (*pos + 2).min(bytes.len()),
                b'{' => {
                    depth += 1;
                    *pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        let out = s[start..*pos].to_string();
                        *pos += 1;
                        return out;
                    }
                    *pos += 1;
                }
                _ => *pos += 1,
            }
        }
        s[start..*pos].to_string()
    } else if bytes[*pos] == b'\\' {
        let start = *pos;
        *pos += 1;
        while *pos < bytes.len() && bytes[*pos].is_ascii_alphabetic() {
            *pos += 1;
        }
        if *pos == start + 1 && *pos < bytes.len() {
            let ch = s[*pos..].chars().next().unwrap();
            *pos += ch.len_utf8();
        }
        s[start..*pos].to_string()
    } else {
        let ch = s[*pos..].chars().next().unwrap();
        *pos += ch.len_utf8();
        ch.to_string()
    }
}

fn read_bracket_arg(s: &str, pos: &mut usize) -> Option<String> {
    skip_ws(s, pos);
    if s.as_bytes().get(*pos) != Some(&b'[') {
        return None;
    }
    *pos += 1;
    let start = *pos;
    while *pos < s.len() && s.as_bytes()[*pos] != b']' {
        *pos += 1;
    }
    let out = s[start..*pos].to_string();
    if *pos < s.len() {
        *pos += 1;
    }
    Some(out)
}

fn skip_ws(s: &str, pos: &mut usize) {
    while *pos < s.len() && s.as_bytes()[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_math_nodes(src: &str) -> Vec<MathNode> {
    let mut nodes: Vec<MathNode> = Vec::new();
    let bytes = src.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let b = bytes[pos];
        if b.is_ascii_whitespace() {
            pos += 1;
            continue;
        }
        if b == b'{' {
            let inner = read_braced_arg(src, &mut pos);
            nodes.push(MathNode::Group(parse_math_nodes(&inner)));
            continue;
        }
        if b == b'_' || b == b'^' {
            let is_sup = b == b'^';
            pos += 1;
            let arg = parse_math_nodes(&read_braced_arg(src, &mut pos));
            match nodes.last_mut() {
                Some(MathNode::BigOp { sub, sup, .. }) => {
                    if is_sup {
                        *sup = Some(arg);
                    } else {
                        *sub = Some(arg);
                    }
                }
                Some(MathNode::Script { sub, sup, .. }) => {
                    if is_sup {
                        *sup = Some(arg);
                    } else {
                        *sub = Some(arg);
                    }
                }
                Some(_) => {
                    let base = Box::new(nodes.pop().unwrap());
                    nodes.push(MathNode::Script {
                        base,
                        sub: if !is_sup { Some(arg.clone()) } else { None },
                        sup: if is_sup { Some(arg) } else { None },
                    });
                }
                None => {
                    nodes.push(MathNode::Script {
                        base: Box::new(MathNode::Text(String::new())),
                        sub: if !is_sup { Some(arg.clone()) } else { None },
                        sup: if is_sup { Some(arg) } else { None },
                    });
                }
            }
            continue;
        }
        if b == b'\\' {
            pos += 1;
            if pos >= bytes.len() {
                break;
            }
            let cmd_start = pos;
            if bytes[pos].is_ascii_alphabetic() {
                while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
                    pos += 1;
                }
            } else {
                let ch = src[pos..].chars().next().unwrap();
                pos += ch.len_utf8();
            }
            let cmd = &src[cmd_start..pos];
            match cmd {
                "frac" | "dfrac" | "tfrac" => {
                    let num = parse_math_nodes(&read_braced_arg(src, &mut pos));
                    let den = parse_math_nodes(&read_braced_arg(src, &mut pos));
                    nodes.push(MathNode::Frac(num, den));
                }
                "sqrt" => {
                    let index = read_bracket_arg(src, &mut pos).map(|s| parse_math_nodes(&s));
                    let body = parse_math_nodes(&read_braced_arg(src, &mut pos));
                    nodes.push(MathNode::Sqrt { index, body });
                }
                "begin" => {
                    let env = read_braced_arg(src, &mut pos);
                    let end_tag = format!(r"\end{{{env}}}");
                    let body_end = src[pos..]
                        .find(&end_tag)
                        .map(|o| pos + o)
                        .unwrap_or(src.len());
                    let body = &src[pos..body_end];
                    pos = (body_end + end_tag.len()).min(src.len());
                    let (left, right) = match env.as_str() {
                        "pmatrix" => ("(", ")"),
                        "bmatrix" => ("[", "]"),
                        "Bmatrix" => ("{", "}"),
                        "vmatrix" => ("|", "|"),
                        "Vmatrix" => ("‖", "‖"),
                        "cases" => ("{", ""),
                        _ => ("", ""),
                    };
                    let rows: Vec<Vec<Vec<MathNode>>> = body
                        .split(r"\\")
                        .map(str::trim)
                        .filter(|r| !r.is_empty())
                        .map(|row| {
                            row.split('&')
                                .map(|cell| parse_math_nodes(cell.trim()))
                                .collect()
                        })
                        .collect();
                    nodes.push(MathNode::Matrix {
                        left: left.into(),
                        right: right.into(),
                        rows,
                    });
                }
                "sum" => nodes.push(MathNode::BigOp {
                    symbol: "∑".into(),
                    sub: None,
                    sup: None,
                }),
                "prod" => nodes.push(MathNode::BigOp {
                    symbol: "∏".into(),
                    sub: None,
                    sup: None,
                }),
                "int" => nodes.push(MathNode::BigOp {
                    symbol: "∫".into(),
                    sub: None,
                    sup: None,
                }),
                "iint" => nodes.push(MathNode::BigOp {
                    symbol: "∬".into(),
                    sub: None,
                    sup: None,
                }),
                "oint" => nodes.push(MathNode::BigOp {
                    symbol: "∮".into(),
                    sub: None,
                    sup: None,
                }),
                "lim" => nodes.push(MathNode::BigOp {
                    symbol: "lim".into(),
                    sub: None,
                    sup: None,
                }),
                "text" | "mathrm" | "operatorname" | "mathbf" | "boldsymbol" | "mathit" => {
                    let arg = read_braced_arg(src, &mut pos);
                    nodes.push(MathNode::Text(arg));
                }
                "mathbb" => {
                    let arg = read_braced_arg(src, &mut pos);
                    let mapped: String = arg.chars().map(blackboard_char).collect();
                    nodes.push(MathNode::Text(mapped));
                }
                "mathcal" => {
                    let arg = read_braced_arg(src, &mut pos);
                    let mapped: String = arg.chars().map(calligraphic_char).collect();
                    nodes.push(MathNode::Text(mapped));
                }
                "hat" => {
                    let a = nodes_to_unicode(&parse_math_nodes(&read_braced_arg(src, &mut pos)));
                    nodes.push(MathNode::Text(format!("{a}\u{0302}")));
                }
                "bar" | "overline" => {
                    let a = nodes_to_unicode(&parse_math_nodes(&read_braced_arg(src, &mut pos)));
                    nodes.push(MathNode::Text(format!("{a}\u{0304}")));
                }
                "vec" => {
                    let a = nodes_to_unicode(&parse_math_nodes(&read_braced_arg(src, &mut pos)));
                    nodes.push(MathNode::Text(format!("{a}\u{20D7}")));
                }
                "tilde" => {
                    let a = nodes_to_unicode(&parse_math_nodes(&read_braced_arg(src, &mut pos)));
                    nodes.push(MathNode::Text(format!("{a}\u{0303}")));
                }
                "left" | "right" | "big" | "Big" | "bigg" | "Bigg" => {
                    skip_ws(src, &mut pos);
                    if pos < bytes.len() {
                        if bytes[pos] == b'.' {
                            pos += 1;
                        } else if bytes[pos] == b'\\' {
                            let s = read_braced_arg(src, &mut pos);
                            let sym = latex_symbol(s.trim_start_matches('\\')).unwrap_or(&s);
                            nodes.push(MathNode::Text(sym.to_string()));
                        } else {
                            let ch = src[pos..].chars().next().unwrap();
                            pos += ch.len_utf8();
                            nodes.push(MathNode::Text(ch.to_string()));
                        }
                    }
                }
                "," | ";" | ":" | " " => nodes.push(MathNode::Text(" ".into())),
                "quad" => nodes.push(MathNode::Text("  ".into())),
                "qquad" => nodes.push(MathNode::Text("    ".into())),
                "!" => {}
                "{" | "}" | "%" | "$" | "#" | "&" | "_" => nodes.push(MathNode::Text(cmd.into())),
                other => {
                    if let Some(sym) = latex_symbol(other) {
                        nodes.push(MathNode::Text(sym.into()));
                    } else {
                        nodes.push(MathNode::Text(other.into()));
                    }
                }
            }
            continue;
        }

        let ch = src[pos..].chars().next().unwrap();
        pos += ch.len_utf8();
        let piece = match ch {
            '-' => " − ".to_string(),
            '+' => " + ".to_string(),
            '=' => " = ".to_string(),
            '<' => " < ".to_string(),
            '>' => " > ".to_string(),
            ',' => ", ".to_string(),
            _ => ch.to_string(),
        };
        nodes.push(MathNode::Text(piece));
    }

    nodes
}

fn latex_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "varphi" => "ϕ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Operators & relations
        "times" => " × ",
        "cdot" => " · ",
        "div" => " ÷ ",
        "pm" => " ± ",
        "mp" => " ∓ ",
        "circ" => " ∘ ",
        "oplus" => " ⊕ ",
        "otimes" => " ⊗ ",
        "star" => " ⋆ ",
        "le" | "leq" => " ≤ ",
        "ge" | "geq" => " ≥ ",
        "ne" | "neq" => " ≠ ",
        "approx" => " ≈ ",
        "equiv" => " ≡ ",
        "sim" => " ∼ ",
        "simeq" => " ≃ ",
        "cong" => " ≅ ",
        "propto" => " ∝ ",
        "ll" => " ≪ ",
        "gg" => " ≫ ",
        "perp" => " ⊥ ",
        "parallel" => " ∥ ",
        "in" => " ∈ ",
        "notin" => " ∉ ",
        "ni" => " ∋ ",
        "subset" => " ⊂ ",
        "subseteq" => " ⊆ ",
        "supset" => " ⊃ ",
        "supseteq" => " ⊇ ",
        "cup" => " ∪ ",
        "cap" => " ∩ ",
        "setminus" => " ∖ ",
        // Logic & arrows
        "forall" => "∀",
        "exists" => "∃",
        "neg" | "lnot" => "¬",
        "land" => " ∧ ",
        "lor" => " ∨ ",
        "to" | "rightarrow" => " → ",
        "leftarrow" => " ← ",
        "leftrightarrow" => " ↔ ",
        "Rightarrow" | "implies" => " ⇒ ",
        "Leftarrow" => " ⇐ ",
        "Leftrightarrow" | "iff" => " ⇔ ",
        "mapsto" => " ↦ ",
        "uparrow" => "↑",
        "downarrow" => "↓",
        // Calculus / constants / misc
        "infty" => "∞",
        "partial" => "∂",
        "nabla" => "∇",
        "emptyset" | "varnothing" => "∅",
        "dots" | "ldots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "Vert" | "lVert" | "rVert" => "‖",
        "vert" | "lvert" | "rvert" => "|",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "max" => "max",
        "min" => "min",
        "arg" => "arg",
        "det" => "det",
        "dim" => "dim",
        "sup" => "sup",
        "inf" => "inf",
        "Pr" => "Pr",
        "softmax" => "softmax",
        _ => return None,
    })
}

fn blackboard_char(c: char) -> char {
    match c {
        'R' => 'ℝ',
        'N' => 'ℕ',
        'Z' => 'ℤ',
        'Q' => 'ℚ',
        'C' => 'ℂ',
        'E' => '𝔼',
        'P' => 'ℙ',
        _ => c,
    }
}

fn calligraphic_char(c: char) -> char {
    match c {
        'O' => '𝒪',
        'L' => 'ℒ',
        'F' => 'ℱ',
        'N' => '𝒩',
        'H' => 'ℋ',
        'D' => '𝒟',
        'X' => '𝒳',
        _ => c,
    }
}

fn to_superscript(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.chars() {
        let mapped = match c {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' | '−' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'n' => 'ⁿ',
            'i' => 'ⁱ',
            'T' => 'ᵀ',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn to_subscript(s: &str) -> Option<String> {
    let mut out = String::new();
    for c in s.chars() {
        let mapped = match c {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' | '−' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'i' => 'ᵢ',
            'j' => 'ⱼ',
            'k' => 'ₖ',
            'n' => 'ₙ',
            'm' => 'ₘ',
            'x' => 'ₓ',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'o' => 'ₒ',
            't' => 'ₜ',
            ' ' => continue,
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn nodes_to_unicode(nodes: &[MathNode]) -> String {
    let mut out = String::new();
    for n in nodes {
        match n {
            MathNode::Text(t) => out.push_str(t),
            MathNode::Group(inner) => out.push_str(&nodes_to_unicode(inner)),
            MathNode::Frac(num, den) => {
                let ns = nodes_to_unicode(num);
                let ds = nodes_to_unicode(den);
                let n_wrap = if ns.trim().contains(' ') {
                    format!("({})", ns.trim())
                } else {
                    ns.trim().to_string()
                };
                let d_wrap = if ds.trim().contains(' ') {
                    format!("({})", ds.trim())
                } else {
                    ds.trim().to_string()
                };
                out.push_str(&format!("{n_wrap}/{d_wrap}"));
            }
            MathNode::Sqrt { index, body } => {
                let bs = nodes_to_unicode(body);
                if let Some(idx) = index {
                    let is = nodes_to_unicode(idx);
                    out.push_str(&format!(
                        "{}√({})",
                        to_superscript(&is).unwrap_or(is),
                        bs.trim()
                    ));
                } else {
                    out.push_str(&format!("√({})", bs.trim()));
                }
            }
            MathNode::Script { base, sub, sup } => {
                out.push_str(&nodes_to_unicode(std::slice::from_ref(base.as_ref())));
                if let Some(sb) = sub {
                    let s = nodes_to_unicode(sb);
                    out.push_str(&to_subscript(&s).unwrap_or_else(|| format!("_{{{}}}", s.trim())));
                }
                if let Some(sp) = sup {
                    let s = nodes_to_unicode(sp);
                    out.push_str(
                        &to_superscript(&s).unwrap_or_else(|| format!("^{{{}}}", s.trim())),
                    );
                }
            }
            MathNode::BigOp { symbol, sub, sup } => {
                out.push_str(symbol);
                if let Some(sb) = sub {
                    let s = nodes_to_unicode(sb);
                    out.push_str(&to_subscript(&s).unwrap_or_else(|| format!("_{{{}}}", s.trim())));
                }
                if let Some(sp) = sup {
                    let s = nodes_to_unicode(sp);
                    out.push_str(
                        &to_superscript(&s).unwrap_or_else(|| format!("^{{{}}}", s.trim())),
                    );
                }
                out.push(' ');
            }
            MathNode::Matrix { left, right, rows } => {
                out.push_str(left);
                let rs: Vec<String> = rows
                    .iter()
                    .map(|r| {
                        r.iter()
                            .map(|c| nodes_to_unicode(c).trim().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .collect();
                out.push_str(&rs.join("; "));
                out.push_str(right);
            }
        }
    }
    out
}

pub fn render_latex_inline(raw: &str) -> String {
    let nodes = parse_math_nodes(raw);
    nodes_to_unicode(&nodes).trim().to_string()
}

/// Render parsed math AST into crisp structured GPUI elements (stacked fractions, limits, roots, matrices).
fn render_math_nodes(nodes: &[MathNode], size_px: f32, palette: ThemePalette) -> AnyElement {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(1.5));
    for node in nodes {
        row = row.child(render_math_node(node, size_px, palette));
    }
    row.into_any_element()
}

fn render_math_node(node: &MathNode, size_px: f32, palette: ThemePalette) -> AnyElement {
    let sub_px = (size_px * 0.72).max(10.0);
    let math_text = if palette.is_dark { 0xe9d5ff } else { 0x4c1d95 };
    let math_op = if palette.is_dark { 0xc4b5fd } else { 0x6d28d9 };
    let math_bar = if palette.is_dark { 0xa78bfa } else { 0x7c3aed };
    match node {
        MathNode::Text(t) => div()
            .text_size(px(size_px))
            .text_color(rgb(math_text))
            .child(t.clone())
            .into_any_element(),
        MathNode::Group(inner) => render_math_nodes(inner, size_px, palette),
        MathNode::Frac(num, den) => div()
            .px_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .child(div().pb(px(1.5)).child(render_math_nodes(
                num,
                (size_px * 0.88).max(11.0),
                palette,
            )))
            .child(div().w_full().min_w(px(14.0)).h(px(1.0)).bg(rgb(math_bar)))
            .child(div().pt(px(1.5)).child(render_math_nodes(
                den,
                (size_px * 0.88).max(11.0),
                palette,
            )))
            .into_any_element(),
        MathNode::Sqrt { index, body } => div()
            .flex()
            .flex_row()
            .items_center()
            .when_some(index.as_ref(), |el, idx| {
                el.child(
                    div()
                        .pb(px(6.0))
                        .pr(px(1.0))
                        .child(render_math_nodes(idx, sub_px, palette)),
                )
            })
            .child(
                div()
                    .text_size(px(size_px * 1.15))
                    .text_color(rgb(math_op))
                    .child("√"),
            )
            .child(
                div()
                    .pt(px(1.0))
                    .px_1()
                    .border_t_1()
                    .border_color(rgb(math_bar))
                    .child(render_math_nodes(body, size_px, palette)),
            )
            .into_any_element(),
        MathNode::Script { base, sub, sup } => {
            let mut scripts = div().flex().flex_col().justify_between();
            if let Some(sp) = sup {
                scripts = scripts.child(
                    div()
                        .pb(px(2.0))
                        .child(render_math_nodes(sp, sub_px, palette)),
                );
            }
            if let Some(sb) = sub {
                scripts = scripts.child(
                    div()
                        .pt(px(2.0))
                        .child(render_math_nodes(sb, sub_px, palette)),
                );
            }
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(render_math_node(base, size_px, palette))
                .child(scripts)
                .into_any_element()
        }
        MathNode::BigOp { symbol, sub, sup } => div()
            .px_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .when_some(sup.as_ref(), |el, sp| {
                el.child(render_math_nodes(sp, sub_px, palette))
            })
            .child(
                div()
                    .text_size(px(if symbol == "lim" {
                        size_px
                    } else {
                        size_px * 1.45
                    }))
                    .text_color(rgb(math_op))
                    .child(symbol.clone()),
            )
            .when_some(sub.as_ref(), |el, sb| {
                el.child(render_math_nodes(sb, sub_px, palette))
            })
            .into_any_element(),
        MathNode::Matrix { left, right, rows } => {
            let mut grid = div().flex().flex_col().gap_1().px_1p5();
            for r in rows {
                let mut r_el = div().flex().flex_row().items_center().gap_3();
                for cell in r {
                    r_el = r_el.child(render_math_nodes(cell, (size_px * 0.92).max(11.0), palette));
                }
                grid = grid.child(r_el);
            }
            let delim_h = (rows.len().max(1) as f32) * (size_px * 1.35);
            div()
                .flex()
                .flex_row()
                .items_center()
                .when(!left.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(delim_h.min(34.0)))
                            .text_color(rgb(palette.text_muted))
                            .child(left.clone()),
                    )
                })
                .child(grid)
                .when(!right.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(delim_h.min(34.0)))
                            .text_color(rgb(palette.text_muted))
                            .child(right.clone()),
                    )
                })
                .into_any_element()
        }
    }
}

// ---------------------------------------------------------------------------
// Lightweight Code Block Syntax Highlighting -> GPUI StyledText
// ---------------------------------------------------------------------------

fn highlight_code(code: &str, lang: &str, is_dark: bool) -> StyledText {
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let (comment_col, string_col, kw_col, num_col) = if is_dark {
        (0x6b7280, 0x86efac, 0xc084fc, 0xfbbf24)
    } else {
        (0x6b7280, 0x15803d, 0x7c3aed, 0xb45309)
    };
    let is_hash_comment = matches!(
        lang,
        "py" | "python" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml"
    );
    let keywords: &[&str] = &[
        "fn",
        "let",
        "mut",
        "pub",
        "struct",
        "enum",
        "impl",
        "trait",
        "for",
        "while",
        "loop",
        "if",
        "else",
        "match",
        "return",
        "use",
        "mod",
        "async",
        "await",
        "const",
        "type",
        "where",
        "def",
        "class",
        "import",
        "from",
        "with",
        "as",
        "try",
        "except",
        "None",
        "True",
        "False",
        "function",
        "export",
        "interface",
        "true",
        "false",
        "null",
        "self",
        "Self",
        "Ok",
        "Err",
        "Some",
    ];

    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &code[i..];
        // Line comment
        if rest.starts_with("//") || (is_hash_comment && bytes[i] == b'#') {
            let end = rest.find('\n').map(|o| i + o).unwrap_or(bytes.len());
            highlights.push((
                i..end,
                HighlightStyle {
                    color: Some(rgb(comment_col).into()),
                    font_style: Some(FontStyle::Italic),
                    ..Default::default()
                },
            ));
            i = end;
            continue;
        }
        // String literal
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q || bytes[i] == b'\n' {
                    if bytes[i] == q {
                        i += 1;
                    }
                    break;
                }
                i += 1;
            }
            highlights.push((
                start..i,
                HighlightStyle {
                    color: Some(rgb(string_col).into()),
                    ..Default::default()
                },
            ));
            continue;
        }
        // Identifier / keyword
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &code[start..i];
            if keywords.contains(&word) {
                highlights.push((
                    start..i,
                    HighlightStyle {
                        color: Some(rgb(kw_col).into()),
                        ..Default::default()
                    },
                ));
            }
            continue;
        }
        // Number
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'.' || bytes[i] == b'_')
            {
                i += 1;
            }
            highlights.push((
                start..i,
                HighlightStyle {
                    color: Some(rgb(num_col).into()),
                    ..Default::default()
                },
            ));
            continue;
        }
        let ch = rest.chars().next().unwrap();
        i += ch.len_utf8();
    }

    StyledText::new(SharedString::from(code.to_string())).with_highlights(highlights)
}

// ---------------------------------------------------------------------------
// Public Markdown + LaTeX Element Builder
// ---------------------------------------------------------------------------

/// Stabilizes an in-flight streaming Markdown string so half-typed inline syntax
/// (`**bold`, `` `code ``, `***both`, `~~strike`, `[link](url`) renders in its target
/// style immediately instead of flashing raw markers and re-wrapping when closing delimiters arrive.
pub fn stabilize_streaming_markdown(src: &str) -> String {
    if src.is_empty() {
        return String::new();
    }

    // Do not alter content inside an unclosed fenced code block or display math block.
    let mut fence: Option<(char, usize)> = None;
    let mut in_display_math = false;
    for line in src.lines() {
        let t = line.trim();
        if let Some((fc, flen)) = fence {
            if t.chars().take_while(|&c| c == fc).count() >= flen
                && t.trim_matches(fc).trim().is_empty()
            {
                fence = None;
            }
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            let fc = t.chars().next().unwrap();
            let flen = t.chars().take_while(|&c| c == fc).count();
            fence = Some((fc, flen));
            continue;
        }
        if let Some(after) = t.strip_prefix("$$") {
            if in_display_math {
                in_display_math = false;
            } else if after.strip_suffix("$$").is_none() || after.is_empty() {
                in_display_math = true;
            }
        } else if in_display_math && t.ends_with("$$") {
            in_display_math = false;
        }
    }
    if fence.is_some() || in_display_math {
        return src.to_string();
    }

    let (prefix, tail) = match src.rfind('\n') {
        Some(idx) => (&src[..=idx], &src[idx + 1..]),
        None => ("", src),
    };

    let bytes = tail.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_code: Option<usize> = None;
    let mut in_bold_italic: Option<usize> = None;
    let mut in_bold: Option<usize> = None;
    let mut in_strike: Option<usize> = None;
    let mut in_link_url = false;

    while i < len {
        let rest = &tail[i..];
        if in_code.is_none() && bytes[i] == b'\\' && i + 1 < len {
            let next_ch = rest[1..].chars().next().unwrap();
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if bytes[i] == b'`' {
            in_code = if in_code.is_some() { None } else { Some(i) };
            i += 1;
            continue;
        }
        if in_code.is_some() {
            let ch = rest.chars().next().unwrap();
            i += ch.len_utf8();
            continue;
        }
        if rest.starts_with("***") {
            in_bold_italic = if in_bold_italic.is_some() {
                None
            } else {
                Some(i)
            };
            i += 3;
            continue;
        }
        if rest.starts_with("**") {
            in_bold = if in_bold.is_some() { None } else { Some(i) };
            i += 2;
            continue;
        }
        if rest.starts_with("~~") {
            in_strike = if in_strike.is_some() { None } else { Some(i) };
            i += 2;
            continue;
        }
        if bytes[i] == b'['
            && let Some(mid) = rest[1..].find("](")
        {
            let after_mid = &rest[1 + mid + 2..];
            if let Some(end_paren) = after_mid.find(')') {
                i += 1 + mid + 2 + end_paren + 1;
                continue;
            } else {
                in_link_url = true;
                break;
            }
        }
        let ch = rest.chars().next().unwrap();
        i += ch.len_utf8();
    }

    let mut out = String::with_capacity(src.len() + 6);
    out.push_str(prefix);

    if let Some(pos) = in_code {
        if pos + 1 == len {
            out.push_str(&tail[..pos]);
        } else {
            out.push_str(tail);
            out.push('`');
        }
    } else if let Some(pos) = in_bold_italic {
        if pos + 3 == len {
            out.push_str(&tail[..pos]);
        } else {
            out.push_str(tail);
            out.push_str("***");
        }
    } else if let Some(pos) = in_bold {
        if pos + 2 == len {
            out.push_str(&tail[..pos]);
        } else if tail.ends_with('*') {
            out.push_str(tail);
            out.push('*');
        } else {
            out.push_str(tail);
            out.push_str("**");
        }
    } else if let Some(pos) = in_strike {
        if pos + 2 == len {
            out.push_str(&tail[..pos]);
        } else if tail.ends_with('~') {
            out.push_str(tail);
            out.push('~');
        } else {
            out.push_str(tail);
            out.push_str("~~");
        }
    } else if in_link_url {
        out.push_str(tail);
        out.push(')');
    } else if tail.ends_with('*') && !tail.ends_with("\\*") {
        // Hide a lone trailing `*` (likely the first char of `**` or `*italic*`) until the next char arrives.
        out.push_str(&tail[..len - 1]);
    } else {
        out.push_str(tail);
    }

    out
}

pub fn render_markdown<V: 'static>(
    id_prefix: &str,
    src: &str,
    palette: ThemePalette,
    code_font: &str,
    code_font_size: f32,
    select_ctx: &TextSelectContext,
    cx: &mut Context<V>,
) -> AnyElement {
    let blocks = parse_blocks(src);
    let mut root = div().w_full().min_w_0().flex().flex_col().gap_2();
    let code_font_ss = SharedString::from(code_font.to_string());

    for (b_idx, block) in blocks.into_iter().enumerate() {
        let el: AnyElement = match block {
            MdBlock::Heading { level, text } => {
                let (sz, wt, col, pt) = match level {
                    1 => (17.5, FontWeight::BOLD, palette.text, 6.0),
                    2 => (15.5, FontWeight::SEMIBOLD, palette.text, 5.0),
                    3 => (14.2, FontWeight::SEMIBOLD, palette.text_secondary, 3.0),
                    _ => (13.5, FontWeight::MEDIUM, palette.text_secondary, 2.0),
                };
                let (styled, plain, links) = render_inline_styled(&text, col, palette);
                div()
                    .w_full()
                    .min_w_0()
                    .pt(px(pt))
                    .text_size(px(sz))
                    .font_weight(wt)
                    .text_color(rgb(col))
                    .child(select_ctx.wrap_styled_with_links(
                        SharedString::from(format!("{id_prefix}-h-{b_idx}")),
                        styled,
                        plain,
                        links,
                    ))
                    .into_any_element()
            }
            MdBlock::Paragraph(text) => {
                let (styled, plain, links) =
                    render_inline_styled(&text, palette.text_secondary, palette);
                div()
                    .w_full()
                    .min_w_0()
                    .text_sm()
                    .text_color(rgb(palette.text_secondary))
                    .child(select_ctx.wrap_styled_with_links(
                        SharedString::from(format!("{id_prefix}-p-{b_idx}")),
                        styled,
                        plain,
                        links,
                    ))
                    .into_any_element()
            }
            MdBlock::CodeBlock { lang, code } => {
                let copy_code = code.clone();
                let header_label = if lang.is_empty() {
                    "code".to_string()
                } else {
                    lang.clone()
                };
                let code_plain = SharedString::from(code.clone());
                let code_styled = highlight_code(&code, &lang, palette.is_dark);
                div()
                    .w_full()
                    .min_w_0()
                    .rounded_lg()
                    .overflow_hidden()
                    .bg(rgb(palette.code_bg))
                    .border_1()
                    .border_color(rgb(palette.border))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .px_3()
                            .py_1()
                            .bg(rgb(palette.code_header_bg))
                            .border_b_1()
                            .border_color(rgb(palette.border_subtle))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(palette.text_muted))
                                    .child(header_label),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "{id_prefix}-code-copy-{b_idx}"
                                    )))
                                    .size(px(22.0))
                                    .rounded_md()
                                    .hover(move |s| s.bg(rgb(palette.row_hover)))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |_, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_code.clone(),
                                            ));
                                        }),
                                    )
                                    .child(icon(Icon::Copy, 12.0, palette.text_muted)),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("{id_prefix}-code-body-{b_idx}")))
                            .w_full()
                            .min_w_0()
                            .overflow_x_scroll()
                            .restrict_scroll_to_axis()
                            .px_3()
                            .py_2p5()
                            .font_family(code_font_ss.clone())
                            .text_size(px(code_font_size))
                            .text_color(rgb(palette.code_fg))
                            .child(select_ctx.wrap_styled(
                                SharedString::from(format!("{id_prefix}-code-txt-{b_idx}")),
                                code_styled,
                                code_plain,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::DisplayMath { expr } => {
                let nodes = parse_math_nodes(&expr);
                div()
                    .w_full()
                    .min_w_0()
                    .px_4()
                    .py_3()
                    .rounded_lg()
                    .bg(rgb(palette.surface))
                    .border_1()
                    .border_color(rgb(palette.border))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .child(render_math_nodes(&nodes, 15.0, palette))
                    .into_any_element()
            }
            MdBlock::Blockquote { text } => {
                let (styled, plain, links) =
                    render_inline_styled(&text, palette.text_muted, palette);
                div()
                    .w_full()
                    .min_w_0()
                    .pl_3()
                    .py_0p5()
                    .border_l_2()
                    .border_color(rgb(palette.accent))
                    .text_sm()
                    .text_color(rgb(palette.text_muted))
                    .child(select_ctx.wrap_styled_with_links(
                        SharedString::from(format!("{id_prefix}-q-{b_idx}")),
                        styled,
                        plain,
                        links,
                    ))
                    .into_any_element()
            }
            MdBlock::ListItem {
                indent,
                marker,
                text,
            } => {
                let (styled, plain, links) =
                    render_inline_styled(&text, palette.text_secondary, palette);
                div()
                    .w_full()
                    .min_w_0()
                    .pl(px((indent as f32) * 14.0))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_2()
                    .text_sm()
                    .text_color(rgb(palette.text_secondary))
                    .child(
                        div()
                            .flex_shrink_0()
                            .min_w(px(14.0))
                            .text_color(rgb(palette.text_muted))
                            .child(marker),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(select_ctx.wrap_styled_with_links(
                                SharedString::from(format!("{id_prefix}-li-{b_idx}")),
                                styled,
                                plain,
                                links,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::Table { headers, rows } => {
                let mut tbl = div()
                    .w_full()
                    .min_w_0()
                    .rounded_lg()
                    .overflow_hidden()
                    .border_1()
                    .border_color(rgb(palette.border))
                    .flex()
                    .flex_col();
                let mut hdr = div()
                    .w_full()
                    .bg(rgb(palette.surface_raised))
                    .border_b_1()
                    .border_color(rgb(palette.border))
                    .flex()
                    .flex_row();
                for (c_idx, h) in headers.into_iter().enumerate() {
                    let (styled, plain, links) = render_inline_styled(&h, palette.text, palette);
                    hdr = hdr.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_3()
                            .py_1p5()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette.text))
                            .child(select_ctx.wrap_styled_with_links(
                                SharedString::from(format!("{id_prefix}-th-{b_idx}-{c_idx}")),
                                styled,
                                plain,
                                links,
                            )),
                    );
                }
                tbl = tbl.child(hdr);
                for (r_idx, r) in rows.into_iter().enumerate() {
                    let mut r_el = div()
                        .w_full()
                        .when(r_idx > 0, |el| {
                            el.border_t_1().border_color(rgb(palette.border_subtle))
                        })
                        .bg(if r_idx % 2 == 1 {
                            rgb(palette.surface)
                        } else {
                            rgb(palette.canvas)
                        })
                        .flex()
                        .flex_row();
                    for (c_idx, cell) in r.into_iter().enumerate() {
                        let (styled, plain, links) =
                            render_inline_styled(&cell, palette.text_secondary, palette);
                        r_el = r_el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px_3()
                                .py_1p5()
                                .text_xs()
                                .text_color(rgb(palette.text_secondary))
                                .child(select_ctx.wrap_styled_with_links(
                                    SharedString::from(format!(
                                        "{id_prefix}-td-{b_idx}-{r_idx}-{c_idx}"
                                    )),
                                    styled,
                                    plain,
                                    links,
                                )),
                        );
                    }
                    tbl = tbl.child(r_el);
                }
                tbl.into_any_element()
            }
            MdBlock::Rule => div()
                .w_full()
                .h(px(1.0))
                .my_1()
                .bg(rgb(palette.border))
                .into_any_element(),
        };
        root = root.child(el);
    }

    root.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_streaming_markdown_and_latex_blocks_without_panicking() {
        let md = "# Title\n\nHere is **bold**, `code`, and inline $\\alpha^2 + \\beta_1$.\n\n$$\n\\frac{a+b}{c} = \\sum_{i=1}^{n} x_i\n$$\n\n```rust\nlet x = 42;\n";
        let blocks = parse_blocks(md);
        assert!(matches!(blocks[0], MdBlock::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], MdBlock::Paragraph(_)));
        assert!(matches!(blocks[2], MdBlock::DisplayMath { .. }));
        assert!(matches!(blocks[3], MdBlock::CodeBlock { ref lang, .. } if lang == "rust"));
        assert!(render_latex_inline(r"\alpha^2 + \frac{1}{2}").contains("α²"));
    }

    #[test]
    fn stabilizes_partial_streaming_inline_markdown() {
        assert_eq!(stabilize_streaming_markdown("而*"), "而");
        assert_eq!(stabilize_streaming_markdown("而**"), "而");
        assert_eq!(stabilize_streaming_markdown("而**跨 t"), "而**跨 t**");
        assert_eq!(
            stabilize_streaming_markdown("而**跨 turn*"),
            "而**跨 turn**"
        );
        assert_eq!(stabilize_streaming_markdown("调用 `foo_b"), "调用 `foo_b`");
        assert_eq!(stabilize_streaming_markdown("调用 `"), "调用 ");
        assert_eq!(
            stabilize_streaming_markdown("查看 [文档](https://ex"),
            "查看 [文档](https://ex)"
        );
        // Unclosed fenced code block must remain untouched.
        let code = "```rust\nlet x = **a";
        assert_eq!(stabilize_streaming_markdown(code), code);
    }

    #[test]
    fn parses_file_links_with_line_ranges_and_material_icons() {
        assert_eq!(
            parse_file_link(
                "actions.rs",
                "file:///repo/crates/dive-ui/src/app/actions.rs#L496-L500"
            ),
            Some(("actions.rs · L496–500".into(), FileIconKind::Rust))
        );
        assert_eq!(
            parse_file_link("mod.rs:70", "/repo/crates/dive-ui/src/app/mod.rs:70"),
            Some(("mod.rs · L70".into(), FileIconKind::Rust))
        );
        assert_eq!(
            parse_file_link("Cargo.toml", "Cargo.toml"),
            Some(("Cargo.toml".into(), FileIconKind::Toml))
        );
        assert_eq!(
            parse_file_link("GitHub", "https://github.com/CeteFall/dive"),
            None
        );
    }
}
