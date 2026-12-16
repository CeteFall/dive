use crate::appearance::ThemePalette;
use crate::icons::{Icon, icon};
use crate::selectable_text::{FileIconKind, LinkIcon, LinkSpan, TextSelectContext};
use gpui::{
    AnyElement, ClipboardItem, Context, FontStyle, FontWeight, HighlightStyle, Hsla, MouseButton,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, div, prelude::*, px, rgb, rgba,
};
use std::collections::HashMap;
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

/// Normalize a web URL for title cache lookup (trims whitespace and trailing slash).
pub fn normalize_url_key(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

/// Extract `(url -> title)` pairs from `web_search` / `web_fetch` tool output text so bare
/// URLs in assistant messages can automatically upgrade to clean `Title` hyperlinks.
pub fn extract_url_titles_from_text(text: &str, out: &mut HashMap<String, String>) {
    let lines: Vec<&str> = text.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        // Format 1 (`format_search_results_json`):
        //   1. Page Title
        //      URL: https://example.com/...
        if let Some(raw_url) = trimmed
            .strip_prefix("URL:")
            .or_else(|| trimmed.strip_prefix("url:"))
        {
            let url = raw_url.trim();
            if (url.starts_with("http://") || url.starts_with("https://")) && idx > 0 {
                let prev = lines[idx - 1].trim();
                let title = strip_leading_list_number(prev).trim();
                if !title.is_empty() && title != "(untitled)" && !looks_like_raw_url(title) {
                    out.entry(normalize_url_key(url))
                        .or_insert_with(|| title.to_string());
                }
            }
        }

        // Format 2 (Markdown links `[Title](https://...)` in search/tool output):
        let mut scan = trimmed;
        while let Some(open_br) = scan.find('[') {
            let candidate = &scan[open_br..];
            if let Some((label, url, _title, consumed)) = parse_markdown_link_at(candidate) {
                let u = url.trim();
                let lbl = strip_inline_markers(label.trim());
                if (u.starts_with("http://") || u.starts_with("https://"))
                    && !lbl.is_empty()
                    && !looks_like_raw_url(&lbl)
                {
                    out.entry(normalize_url_key(u)).or_insert(lbl);
                }
                scan = &candidate[consumed..];
            } else {
                scan = &candidate[1..];
            }
        }
    }
}

fn strip_leading_list_number(s: &str) -> &str {
    let digits = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0
        && let Some(rest) = s[digits..]
            .strip_prefix(". ")
            .or_else(|| s[digits..].strip_prefix(") "))
    {
        return rest;
    }
    s.strip_prefix("- ")
        .or_else(|| s.strip_prefix("* "))
        .unwrap_or(s)
}

fn looks_like_raw_url(s: &str) -> bool {
    let t = s.trim();
    t.starts_with("http://") || t.starts_with("https://") || t.starts_with("www.")
}

fn is_web_url(url: &str) -> bool {
    let t = url.trim();
    t.starts_with("http://") || t.starts_with("https://")
}

fn is_github_url(url: &str) -> bool {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))
        .unwrap_or("");
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.eq_ignore_ascii_case("github.com")
}

pub fn web_link_icon(url: &str) -> LinkIcon {
    if is_github_url(url) {
        LinkIcon::GitHub
    } else {
        LinkIcon::Web
    }
}

/// Derive a clean, human-readable display title for a bare web URL or URL-as-label link.
pub fn smart_title_from_url(url: &str) -> String {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let without_www = without_scheme
        .strip_prefix("www.")
        .unwrap_or(without_scheme);
    let no_frag = without_www.split('#').next().unwrap_or(without_www);
    let (host_and_path, query) = match no_frag.split_once('?') {
        Some((hp, q)) => (hp, Some(q)),
        None => (no_frag, None),
    };
    let clean_hp = host_and_path.trim_end_matches('/');

    // Smart GitHub shorthand: `owner/repo#42`, `owner/repo@abcdef1`, `owner/repo`
    let mut parts = clean_hp.split('/');
    if let Some(host) = parts.next()
        && host.eq_ignore_ascii_case("github.com")
        && let (Some(owner), Some(repo)) = (parts.next(), parts.next())
        && !owner.is_empty()
        && !repo.is_empty()
    {
        match (parts.next(), parts.next()) {
            (Some("pull" | "issues"), Some(num))
                if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) =>
            {
                return format!("{owner}/{repo}#{num}");
            }
            (Some("commit"), Some(sha)) if sha.len() >= 7 => {
                let short: String = sha.chars().take(7).collect();
                return format!("{owner}/{repo}@{short}");
            }
            (Some("releases"), Some("tag")) => {
                if let Some(tag) = parts.next()
                    && !tag.is_empty()
                {
                    return format!("{owner}/{repo} {tag}");
                }
            }
            (None, _) => {
                return format!("{owner}/{repo}");
            }
            _ => {}
        }
    }

    let mut display = clean_hp.to_string();
    if let Some(q) = query
        && !q.is_empty()
        && display.chars().count() + q.chars().count() < 46
    {
        display.push('?');
        display.push_str(q);
    }
    const MAX_LEN: usize = 54;
    if display.chars().count() > MAX_LEN {
        let mut clipped: String = display.chars().take(MAX_LEN - 1).collect();
        clipped.push('…');
        clipped
    } else if display.is_empty() {
        trimmed.to_string()
    } else {
        display
    }
}

fn strip_inline_markers(s: &str) -> String {
    let mut t = s.trim();
    loop {
        if let Some(inner) = t.strip_prefix("***").and_then(|x| x.strip_suffix("***")) {
            t = inner.trim();
        } else if let Some(inner) = t.strip_prefix("**").and_then(|x| x.strip_suffix("**")) {
            t = inner.trim();
        } else if let Some(inner) = t.strip_prefix("__").and_then(|x| x.strip_suffix("__")) {
            t = inner.trim();
        } else if let Some(inner) = t.strip_prefix('`').and_then(|x| x.strip_suffix('`')) {
            t = inner.trim();
        } else {
            break;
        }
    }
    t.to_string()
}

/// Parse a Markdown link `[label](url)` or `[label](url "title")` at the start of `s`,
/// supporting nested brackets in `label`, `<url>` destinations, and balanced parentheses in `url`.
fn parse_markdown_link_at(s: &str) -> Option<(&str, &str, Option<&str>, usize)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'[') {
        return None;
    }
    // Scan label with balanced `[` / `]`, skipping inline code and escapes.
    let mut i = 1usize;
    let mut bracket_depth = 1usize;
    let mut in_code = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if !in_code && i + 1 < bytes.len() => {
                i += 2;
                continue;
            }
            b'`' => {
                in_code = !in_code;
                i += 1;
            }
            b'[' if !in_code => {
                bracket_depth += 1;
                i += 1;
            }
            b']' if !in_code => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    break;
                }
                i += 1;
            }
            b'\n' => return None,
            _ => i += 1,
        }
    }
    if bracket_depth != 0 || i + 1 >= bytes.len() || bytes[i + 1] != b'(' {
        return None;
    }
    let label = &s[1..i];
    let dest_start = i + 2;
    // Scan destination + optional title with balanced `(` / `)`.
    let mut j = dest_start;
    let mut paren_depth = 1usize;
    let mut in_quote: Option<u8> = None;
    while j < bytes.len() {
        let b = bytes[j];
        if let Some(q) = in_quote {
            if b == b'\\' && j + 1 < bytes.len() {
                j += 2;
                continue;
            }
            if b == q {
                in_quote = None;
            }
            j += 1;
            continue;
        }
        match b {
            b'\\' if j + 1 < bytes.len() => {
                j += 2;
                continue;
            }
            b'"' | b'\'' if j > dest_start && bytes[j - 1].is_ascii_whitespace() => {
                in_quote = Some(b);
                j += 1;
            }
            b'(' => {
                paren_depth += 1;
                j += 1;
            }
            b')' => {
                paren_depth -= 1;
                if paren_depth == 0 {
                    break;
                }
                j += 1;
            }
            b'\n' => return None,
            _ => j += 1,
        }
    }
    if paren_depth != 0 {
        return None;
    }
    let raw_dest = s[dest_start..j].trim();
    let (url, md_title) = split_link_dest_and_title(raw_dest);
    Some((label, url, md_title, j + 1))
}

fn split_link_dest_and_title(raw: &str) -> (&str, Option<&str>) {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('<')
        && let Some(close) = rest.find('>')
    {
        let url = rest[..close].trim();
        let after = rest[close + 1..].trim();
        let title = strip_matching_quotes(after);
        return (url, title);
    }
    // Check for trailing `"title"` or `'title'` separated by whitespace.
    if let Some(ws) = t.find(|c: char| c.is_ascii_whitespace()) {
        let url = t[..ws].trim();
        let after = t[ws..].trim();
        if let Some(title) = strip_matching_quotes(after) {
            return (url, Some(title));
        }
    }
    (t, None)
}

fn strip_matching_quotes(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        let inner = t[1..t.len() - 1].trim();
        if !inner.is_empty() {
            return Some(inner);
        }
    }
    None
}

/// Parse an angle-bracket autolink `<https://...>` or `<http://...>` at the start of `s`.
fn parse_autolink_at(s: &str) -> Option<(&str, usize)> {
    let rest = s.strip_prefix('<')?;
    if !(rest.starts_with("http://") || rest.starts_with("https://")) {
        return None;
    }
    let close = rest.find('>')?;
    let url = &rest[..close];
    if url.is_empty() || url.chars().any(char::is_whitespace) || url.contains('<') {
        return None;
    }
    Some((url, 1 + close + 1))
}

/// Parse a bare `https://...` or `http://...` URL at the start of `s`, preserving balanced
/// parentheses and stripping trailing sentence punctuation.
fn parse_bare_url_at(s: &str) -> Option<(&str, usize)> {
    if !(s.starts_with("https://") || s.starts_with("http://")) {
        return None;
    }
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>'
                    | '"'
                    | '\''
                    | '`'
                    | '。'
                    | '，'
                    | '；'
                    | '：'
                    | '！'
                    | '？'
                    | '）'
                    | '】'
                    | '》'
                    | '、'
                    | '」'
                    | '”'
                    | '’'
            )
        {
            break;
        }
        end = idx + ch.len_utf8();
    }
    // Trim trailing punctuation while preserving balanced parentheses in URLs (e.g. Wikipedia).
    while end > 0 {
        let slice = &s[..end];
        let last = slice.chars().next_back().unwrap();
        let trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_' | '~' => true,
            ')' => {
                let opens = slice.bytes().filter(|&b| b == b'(').count();
                let closes = slice.bytes().filter(|&b| b == b')').count();
                closes > opens
            }
            ']' => {
                let opens = slice.bytes().filter(|&b| b == b'[').count();
                let closes = slice.bytes().filter(|&b| b == b']').count();
                closes > opens
            }
            _ => false,
        };
        if trim {
            end -= last.len_utf8();
        } else {
            break;
        }
    }
    let url = &s[..end];
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or("");
    if after_scheme.is_empty()
        || !after_scheme.contains('.') && !after_scheme.starts_with("localhost")
    {
        return None;
    }
    Some((url, end))
}

#[derive(Clone, Copy)]
struct InlineStyle {
    base_color: u32,
    bold: bool,
    italic: bool,
    strikethrough: bool,
    link_color: Option<u32>,
    link_underline: Option<Hsla>,
}

impl InlineStyle {
    fn highlight(self, palette: ThemePalette) -> HighlightStyle {
        let color = if let Some(lc) = self.link_color {
            Some(rgb(lc).into())
        } else if self.strikethrough {
            Some(rgb(palette.text_muted).into())
        } else if self.bold {
            Some(rgb(palette.text).into())
        } else {
            Some(rgb(self.base_color).into())
        };
        HighlightStyle {
            color,
            font_weight: if self.bold && self.italic {
                Some(FontWeight::BOLD)
            } else if self.bold {
                Some(FontWeight::SEMIBOLD)
            } else {
                None
            },
            font_style: if self.italic {
                Some(FontStyle::Italic)
            } else {
                None
            },
            strikethrough: self.strikethrough.then(|| StrikethroughStyle {
                thickness: px(1.0),
                color: Some(rgb(palette.text_muted).into()),
            }),
            underline: self.link_underline.map(|col| UnderlineStyle {
                thickness: px(1.0),
                color: Some(col),
                wavy: false,
            }),
            ..Default::default()
        }
    }

    fn has_active_style(self) -> bool {
        self.bold || self.italic || self.strikethrough || self.link_color.is_some()
    }
}

fn push_styled_run(
    out: &mut String,
    highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
    text: &str,
    style: HighlightStyle,
) {
    if text.is_empty() {
        return;
    }
    let start = out.len();
    out.push_str(text);
    let end = out.len();
    highlights.push((start..end, style));
}

fn push_text_with_inline_style(
    out: &mut String,
    highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
    text: &str,
    style: InlineStyle,
    palette: ThemePalette,
) {
    if text.is_empty() {
        return;
    }
    if style.has_active_style() {
        push_styled_run(out, highlights, text, style.highlight(palette));
    } else {
        out.push_str(text);
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_web_link(
    label: Option<&str>,
    md_title: Option<&str>,
    url: &str,
    style: InlineStyle,
    palette: ThemePalette,
    url_titles: &HashMap<String, String>,
    out: &mut String,
    highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
    links: &mut Vec<LinkSpan>,
    depth: u8,
) {
    let link_fg = if palette.is_dark { 0x62a9bd } else { 0x2a6f82 };
    let mut link_underline_col: Hsla = rgb(link_fg).into();
    link_underline_col.a = if palette.is_dark { 0.45 } else { 0.42 };
    let link_style = InlineStyle {
        link_color: Some(link_fg),
        link_underline: Some(link_underline_col),
        ..style
    };

    let trimmed_url = url.trim();
    let start = out.len();
    let web_icon = is_web_url(trimmed_url).then(|| web_link_icon(trimmed_url));
    if web_icon.is_some() {
        // Reserve inline em+thin space slot for crisp web/GitHub icon (stripped on Cmd+C copy).
        out.push_str("\u{2003}\u{2009}");
    }

    let raw_label = label.map(str::trim).unwrap_or("");
    let cleaned_plain_label = strip_inline_markers(raw_label);
    let is_url_label = raw_label.is_empty()
        || looks_like_raw_url(&cleaned_plain_label)
        || normalize_url_key(&cleaned_plain_label) == normalize_url_key(trimmed_url);

    if is_url_label && is_web_url(trimmed_url) {
        let resolved_title = md_title
            .map(str::trim)
            .filter(|s| !s.is_empty() && !looks_like_raw_url(s))
            .map(str::to_string)
            .or_else(|| url_titles.get(&normalize_url_key(trimmed_url)).cloned())
            .unwrap_or_else(|| smart_title_from_url(trimmed_url));
        push_styled_run(
            out,
            highlights,
            &resolved_title,
            link_style.highlight(palette),
        );
    } else if !raw_label.is_empty() && depth < 6 {
        parse_inline_into(
            raw_label,
            link_style,
            palette,
            url_titles,
            out,
            highlights,
            links,
            depth + 1,
            false,
        );
    } else {
        let fallback = if !raw_label.is_empty() {
            raw_label
        } else {
            trimmed_url
        };
        push_styled_run(out, highlights, fallback, link_style.highlight(palette));
    }

    if !trimmed_url.is_empty() && out.len() > start {
        links.push(LinkSpan {
            byte_range: start..out.len(),
            target: trimmed_url.to_string(),
            icon: web_icon,
            badge: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_inline_into(
    src: &str,
    style: InlineStyle,
    palette: ThemePalette,
    url_titles: &HashMap<String, String>,
    out: &mut String,
    highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
    links: &mut Vec<LinkSpan>,
    depth: u8,
    allow_links: bool,
) {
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
    let link_fg = if palette.is_dark { 0x62a9bd } else { 0x2a6f82 };

    while i < len {
        let rest = &src[i..];

        // Escaped character
        if bytes[i] == b'\\' && i + 1 < len {
            // Inline LaTeX \( ... \)
            if let Some(after_open) = rest.strip_prefix(r"\(")
                && let Some(close) = after_open.find(r"\)")
            {
                let math = render_latex_inline(&after_open[..close]);
                push_styled_run(
                    out,
                    highlights,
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
                let mut buf = [0u8; 4];
                push_text_with_inline_style(
                    out,
                    highlights,
                    next_ch.encode_utf8(&mut buf),
                    style,
                    palette,
                );
                i += 1 + next_ch.len_utf8();
                continue;
            }
        }

        // Inline code: `...`
        if bytes[i] == b'`'
            && let Some(end_rel) = rest[1..].find('`')
        {
            let code = &rest[1..1 + end_rel];
            let fg = style.link_color.unwrap_or(palette.text_secondary);
            push_styled_run(
                out,
                highlights,
                &format!(" {code} "),
                HighlightStyle {
                    color: Some(rgb(fg).into()),
                    background_color: Some(rgba(code_bg).into()),
                    underline: style.link_underline.map(|col| UnderlineStyle {
                        thickness: px(1.0),
                        color: Some(col),
                        wavy: false,
                    }),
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
                    push_styled_run(
                        out,
                        highlights,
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
        if depth < 6
            && let Some(after_open) = rest.strip_prefix("***")
            && let Some(end_rel) = after_open.find("***")
        {
            let inner = &after_open[..end_rel];
            if !inner.is_empty() {
                parse_inline_into(
                    inner,
                    InlineStyle {
                        bold: true,
                        italic: true,
                        ..style
                    },
                    palette,
                    url_titles,
                    out,
                    highlights,
                    links,
                    depth + 1,
                    allow_links,
                );
                i += 3 + end_rel + 3;
                continue;
            }
        }

        // Bold: **...** or __...__
        if depth < 6 && (rest.starts_with("**") || rest.starts_with("__")) {
            let delim = &rest[..2];
            if let Some(end_rel) = rest[2..].find(delim) {
                let inner = &rest[2..2 + end_rel];
                if !inner.is_empty() {
                    parse_inline_into(
                        inner,
                        InlineStyle {
                            bold: true,
                            ..style
                        },
                        palette,
                        url_titles,
                        out,
                        highlights,
                        links,
                        depth + 1,
                        allow_links,
                    );
                    i += 2 + end_rel + 2;
                    continue;
                }
            }
        }

        // Strikethrough: ~~...~~
        if depth < 6
            && let Some(after_open) = rest.strip_prefix("~~")
            && let Some(end_rel) = after_open.find("~~")
        {
            let inner = &after_open[..end_rel];
            if !inner.is_empty() {
                parse_inline_into(
                    inner,
                    InlineStyle {
                        strikethrough: true,
                        ..style
                    },
                    palette,
                    url_titles,
                    out,
                    highlights,
                    links,
                    depth + 1,
                    allow_links,
                );
                i += 2 + end_rel + 2;
                continue;
            }
        }

        // Italic: *...*
        if depth < 6
            && bytes[i] == b'*'
            && !rest.starts_with("* ")
            && let Some(end_rel) = rest[1..].find('*')
        {
            let inner = &rest[1..1 + end_rel];
            if !inner.is_empty() && !inner.ends_with(' ') {
                parse_inline_into(
                    inner,
                    InlineStyle {
                        italic: true,
                        ..style
                    },
                    palette,
                    url_titles,
                    out,
                    highlights,
                    links,
                    depth + 1,
                    allow_links,
                );
                i += 1 + end_rel + 1;
                continue;
            }
        }

        // Markdown link: [label](url) or [label](url "title")
        if allow_links
            && bytes[i] == b'['
            && let Some((label, url, md_title, consumed)) = parse_markdown_link_at(rest)
        {
            let clean_file_label = strip_inline_markers(label);
            if let Some((display, icon_kind)) = parse_file_link(&clean_file_label, url) {
                let start = out.len();
                // Reserve inline em+thin space slot for Material file icon; no harsh underline.
                out.push_str("\u{2003}\u{2009}");
                let file_style = InlineStyle {
                    link_color: Some(link_fg),
                    link_underline: None,
                    ..style
                };
                push_styled_run(out, highlights, &display, file_style.highlight(palette));
                links.push(LinkSpan {
                    byte_range: start..out.len(),
                    target: url.to_string(),
                    icon: Some(LinkIcon::File(icon_kind)),
                    badge: None,
                });
            } else {
                emit_web_link(
                    Some(label),
                    md_title,
                    url,
                    style,
                    palette,
                    url_titles,
                    out,
                    highlights,
                    links,
                    depth,
                );
            }
            i += consumed;
            continue;
        }

        // Angle-bracket autolink: <https://...>
        if allow_links
            && bytes[i] == b'<'
            && let Some((url, consumed)) = parse_autolink_at(rest)
        {
            emit_web_link(
                None, None, url, style, palette, url_titles, out, highlights, links, depth,
            );
            i += consumed;
            continue;
        }

        // Bare URL: https://... or http://...
        if allow_links
            && bytes[i] == b'h'
            && let Some((url, consumed)) = parse_bare_url_at(rest)
        {
            emit_web_link(
                None, None, url, style, palette, url_titles, out, highlights, links, depth,
            );
            i += consumed;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        let mut buf = [0u8; 4];
        push_text_with_inline_style(out, highlights, ch.encode_utf8(&mut buf), style, palette);
        i += ch.len_utf8();
    }
}

fn render_inline_styled(
    src: &str,
    base_color: u32,
    palette: ThemePalette,
    url_titles: &HashMap<String, String>,
) -> (StyledText, SharedString, Vec<LinkSpan>) {
    let mut out = String::with_capacity(src.len() + 16);
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut links: Vec<LinkSpan> = Vec::new();
    let base_style = InlineStyle {
        base_color,
        bold: false,
        italic: false,
        strikethrough: false,
        link_color: None,
        link_underline: None,
    };
    parse_inline_into(
        src,
        base_style,
        palette,
        url_titles,
        &mut out,
        &mut highlights,
        &mut links,
        0,
        true,
    );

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

pub fn lang_from_path(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(&lower);
    match filename {
        "makefile" | "gnumakefile" => return "makefile",
        "dockerfile" => return "dockerfile",
        "cargo.lock" => return "toml",
        _ => {}
    }
    match filename.rsplit_once('.').map(|(_, ext)| ext) {
        Some("rs") => "rust",
        Some("py" | "pyi") => "python",
        Some("sh" | "bash" | "zsh") => "bash",
        Some("js" | "mjs" | "cjs") => "js",
        Some("ts" | "mts" | "cts") => "ts",
        Some("tsx") => "tsx",
        Some("jsx") => "jsx",
        Some("c" | "h") => "c",
        Some("cc" | "cpp" | "cxx" | "hpp" | "hh") => "cpp",
        Some("go") => "go",
        Some("java") => "java",
        Some("kt" | "kts") => "kotlin",
        Some("swift") => "swift",
        Some("rb") => "ruby",
        Some("toml") => "toml",
        Some("yaml" | "yml") => "yaml",
        Some("json" | "jsonc") => "json",
        Some("md" | "markdown") => "markdown",
        Some("sql") => "sql",
        Some("html" | "htm") => "html",
        Some("css" | "scss") => "css",
        Some("xml" | "svg") => "xml",
        Some("s" | "asm") => "asm",
        Some("ld") => "ld",
        Some("diff" | "patch") => "diff",
        _ => "",
    }
}

pub fn highlight_code(code: &str, lang: &str, is_dark: bool) -> StyledText {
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

#[allow(clippy::too_many_arguments)]
pub fn render_code_card<V: 'static>(
    id_prefix: &str,
    lang: &str,
    header_label: Option<&str>,
    code: &str,
    palette: ThemePalette,
    code_font: &str,
    code_font_size: f32,
    select_ctx: &TextSelectContext,
    cx: &mut Context<V>,
) -> AnyElement {
    let copy_code = code.to_string();
    let label = header_label
        .map(ToOwned::to_owned)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if lang.is_empty() {
                "code".to_string()
            } else {
                lang.to_string()
            }
        });
    let code_plain = SharedString::from(code.to_string());
    let code_styled = highlight_code(code, lang, palette.is_dark);
    let code_font_ss = SharedString::from(code_font.to_string());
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
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.0))
                        .text_color(rgb(palette.text_muted))
                        .child(label),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("{id_prefix}-copy")))
                        .flex_shrink_0()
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
                                cx.write_to_clipboard(ClipboardItem::new_string(copy_code.clone()));
                            }),
                        )
                        .child(icon(Icon::Copy, 12.0, palette.text_muted)),
                ),
        )
        .child(
            div()
                .id(SharedString::from(format!("{id_prefix}-body")))
                .w_full()
                .min_w_0()
                .overflow_x_scroll()
                .restrict_scroll_to_axis()
                .px_3()
                .py_2()
                .font_family(code_font_ss)
                .text_size(px(code_font_size))
                .text_color(rgb(palette.code_fg))
                .child(select_ctx.wrap_styled(
                    SharedString::from(format!("{id_prefix}-txt")),
                    code_styled,
                    code_plain,
                )),
        )
        .into_any_element()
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
    render_markdown_inner(
        id_prefix,
        src,
        palette,
        code_font,
        code_font_size,
        false,
        select_ctx,
        cx,
    )
}

pub fn render_markdown_compact<V: 'static>(
    id_prefix: &str,
    src: &str,
    palette: ThemePalette,
    code_font: &str,
    code_font_size: f32,
    select_ctx: &TextSelectContext,
    cx: &mut Context<V>,
) -> AnyElement {
    render_markdown_inner(
        id_prefix,
        src,
        palette,
        code_font,
        code_font_size,
        true,
        select_ctx,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_inner<V: 'static>(
    id_prefix: &str,
    src: &str,
    palette: ThemePalette,
    code_font: &str,
    code_font_size: f32,
    compact: bool,
    select_ctx: &TextSelectContext,
    cx: &mut Context<V>,
) -> AnyElement {
    let blocks = parse_blocks(src);
    let mut root =
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(if compact { px(6.0) } else { px(8.0) });

    for (b_idx, block) in blocks.into_iter().enumerate() {
        let el: AnyElement =
            match block {
                MdBlock::Heading { level, text } => {
                    let (sz, wt, col, pt) = if compact {
                        match level {
                            1 => (14.0, FontWeight::BOLD, palette.text, 3.0),
                            2 => (13.2, FontWeight::SEMIBOLD, palette.text, 2.5),
                            3 => (12.6, FontWeight::SEMIBOLD, palette.text_secondary, 2.0),
                            _ => (12.0, FontWeight::MEDIUM, palette.text_secondary, 1.0),
                        }
                    } else {
                        match level {
                            1 => (17.5, FontWeight::BOLD, palette.text, 6.0),
                            2 => (15.5, FontWeight::SEMIBOLD, palette.text, 5.0),
                            3 => (14.2, FontWeight::SEMIBOLD, palette.text_secondary, 3.0),
                            _ => (13.5, FontWeight::MEDIUM, palette.text_secondary, 2.0),
                        }
                    };
                    let (styled, plain, links) =
                        render_inline_styled(&text, col, palette, &select_ctx.url_titles);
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
                    let (styled, plain, links) = render_inline_styled(
                        &text,
                        palette.text_secondary,
                        palette,
                        &select_ctx.url_titles,
                    );
                    let base = div()
                        .w_full()
                        .min_w_0()
                        .text_color(rgb(palette.text_secondary))
                        .child(select_ctx.wrap_styled_with_links(
                            SharedString::from(format!("{id_prefix}-p-{b_idx}")),
                            styled,
                            plain,
                            links,
                        ));
                    if compact {
                        base.text_xs().into_any_element()
                    } else {
                        base.text_sm().into_any_element()
                    }
                }
                MdBlock::CodeBlock { lang, code } => {
                    if crate::diff::is_diff_language(&lang) {
                        let parsed = crate::diff::parse_unified_diff(Some(lang.clone()), &code);
                        crate::diff::render_diff_card(
                            &format!("{id_prefix}-md-diff-{b_idx}"),
                            &parsed,
                            palette,
                            code_font,
                            code_font_size,
                            None,
                            true,
                            Some(select_ctx),
                            cx,
                        )
                    } else {
                        render_code_card(
                            &format!("{id_prefix}-code-{b_idx}"),
                            &lang,
                            None,
                            &code,
                            palette,
                            code_font,
                            code_font_size,
                            select_ctx,
                            cx,
                        )
                    }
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
                        .child(render_math_nodes(
                            &nodes,
                            if compact { 13.0 } else { 15.0 },
                            palette,
                        ))
                        .into_any_element()
                }
                MdBlock::Blockquote { text } => {
                    let (styled, plain, links) = render_inline_styled(
                        &text,
                        palette.text_muted,
                        palette,
                        &select_ctx.url_titles,
                    );
                    let base = div()
                        .w_full()
                        .min_w_0()
                        .pl_3()
                        .py_0p5()
                        .border_l_2()
                        .border_color(rgb(palette.accent))
                        .text_color(rgb(palette.text_muted))
                        .child(select_ctx.wrap_styled_with_links(
                            SharedString::from(format!("{id_prefix}-q-{b_idx}")),
                            styled,
                            plain,
                            links,
                        ));
                    if compact {
                        base.text_xs().into_any_element()
                    } else {
                        base.text_sm().into_any_element()
                    }
                }
                MdBlock::ListItem {
                    indent,
                    marker,
                    text,
                } => {
                    let (styled, plain, links) = render_inline_styled(
                        &text,
                        palette.text_secondary,
                        palette,
                        &select_ctx.url_titles,
                    );
                    let base =
                        div()
                            .w_full()
                            .min_w_0()
                            .pl(px((indent as f32) * 14.0))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_2()
                            .text_color(rgb(palette.text_secondary))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .min_w(px(14.0))
                                    .text_color(rgb(palette.text_muted))
                                    .child(marker),
                            )
                            .child(div().flex_1().min_w_0().child(
                                select_ctx.wrap_styled_with_links(
                                    SharedString::from(format!("{id_prefix}-li-{b_idx}")),
                                    styled,
                                    plain,
                                    links,
                                ),
                            ));
                    if compact {
                        base.text_xs().into_any_element()
                    } else {
                        base.text_sm().into_any_element()
                    }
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
                        let (styled, plain, links) =
                            render_inline_styled(&h, palette.text, palette, &select_ctx.url_titles);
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
                            let (styled, plain, links) = render_inline_styled(
                                &cell,
                                palette.text_secondary,
                                palette,
                                &select_ctx.url_titles,
                            );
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

    #[test]
    fn parses_nested_and_bare_web_links_with_titles_and_icons() {
        let palette =
            crate::appearance::ThemePreset::Dive.palette(crate::appearance::ThemeMode::Dark);
        let mut titles = HashMap::new();
        extract_url_titles_from_text(
            "1. DeepSeek API Docs\n   URL: https://api-docs.deepseek.com/\n\n- [Dive Repo](https://github.com/CeteFall/dive)",
            &mut titles,
        );
        assert_eq!(
            titles
                .get("https://api-docs.deepseek.com")
                .map(String::as_str),
            Some("DeepSeek API Docs")
        );
        assert_eq!(
            titles
                .get("https://github.com/CeteFall/dive")
                .map(String::as_str),
            Some("Dive Repo")
        );

        // Bold-wrapped link, bare URL upgraded via title cache, GitHub PR shorthand, Wikipedia parens
        let src = "**[Rust Book](https://doc.rust-lang.org/book/)** and https://api-docs.deepseek.com/ plus https://github.com/CeteFall/dive/pull/42. Also [Wiki](https://en.wikipedia.org/wiki/Rust_(programming_language) \"Rust Wiki\")";
        let (_styled, plain, links) =
            render_inline_styled(src, palette.text_secondary, palette, &titles);
        let plain_str = plain.as_ref();
        assert!(plain_str.contains("Rust Book"));
        assert!(!plain_str.contains("[Rust Book]"));
        assert!(plain_str.contains("DeepSeek API Docs"));
        assert!(plain_str.contains("CeteFall/dive#42"));
        assert!(plain_str.contains("Wiki"));
        assert_eq!(links.len(), 4);
        assert_eq!(links[0].target, "https://doc.rust-lang.org/book/");
        assert_eq!(links[0].icon, Some(LinkIcon::Web));
        assert_eq!(links[1].target, "https://api-docs.deepseek.com/");
        assert_eq!(links[2].target, "https://github.com/CeteFall/dive/pull/42");
        assert_eq!(links[2].icon, Some(LinkIcon::GitHub));
        assert_eq!(
            links[3].target,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
    }

    #[test]
    fn formats_smart_titles_for_github_and_general_urls() {
        assert_eq!(
            smart_title_from_url("https://github.com/CeteFall/dive/pull/12"),
            "CeteFall/dive#12"
        );
        assert_eq!(
            smart_title_from_url("https://github.com/CeteFall/dive/issues/7"),
            "CeteFall/dive#7"
        );
        assert_eq!(
            smart_title_from_url("https://github.com/CeteFall/dive"),
            "CeteFall/dive"
        );
        assert_eq!(
            smart_title_from_url("https://www.docs.rs/gpui/0.3.0/gpui/"),
            "docs.rs/gpui/0.3.0/gpui"
        );
    }

    #[test]
    fn infers_languages_from_paths_and_closes_truncated_fences_in_work_markdown() {
        assert_eq!(lang_from_path("crates/dive-ui/src/main.rs"), "rust");
        assert_eq!(lang_from_path("scripts/raw_tcp_test.py"), "python");
        assert_eq!(lang_from_path("scripts/run.sh"), "bash");
        assert_eq!(lang_from_path("Cargo.toml"), "toml");
        assert_eq!(lang_from_path("Dockerfile"), "dockerfile");

        let truncated = "Check kernel code:\n```rust\nfn main() {\n    let x = 1;";
        let stabilized = stabilize_streaming_markdown(truncated);
        let blocks = parse_blocks(&stabilized);
        assert!(matches!(blocks[0], MdBlock::Paragraph(_)));
        assert!(matches!(
            blocks[1],
            MdBlock::CodeBlock { ref lang, ref code } if lang == "rust" && code.contains("let x = 1;")
        ));
    }
}
