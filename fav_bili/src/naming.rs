use std::{fmt, path::PathBuf, str::FromStr};

use sanitize_filename::{Options as SanitizeOptions, sanitize_with_options};
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar as _;

use crate::{downloader::build_safe_filename, id_parse};

pub const MAX_FILENAME_BYTES: usize = crate::downloader::MAX_FILENAME_BYTES;
pub const MAX_UP_NAME_BYTES: usize = 48;
pub const MAX_DIR_COMPONENT_BYTES: usize = 120;

/// Built-in output filename preset (`filename_style` in `config.toml` / `--style` on CLI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FilenameStyle {
    #[default]
    Legacy,
    Readable,
    ByUp,
}

impl FilenameStyle {
    pub const ALL_NAMES: &'static [&'static str] = &["legacy", "readable", "by-up"];

    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Readable => "readable",
            Self::ByUp => "by-up",
        }
    }

    pub const fn has_subdirs(&self) -> bool {
        matches!(self, Self::ByUp)
    }
}

impl fmt::Display for FilenameStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for FilenameStyle {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "legacy" => Ok(Self::Legacy),
            "readable" => Ok(Self::Readable),
            "by-up" | "by_up" | "up-dir" | "up_dir" => Ok(Self::ByUp),
            other => Err(format!(
                "Invalid filename style '{other}' (expected one of: {})",
                Self::ALL_NAMES.join(", ")
            )),
        }
    }
}

impl clap::ValueEnum for FilenameStyle {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Legacy, Self::Readable, Self::ByUp]
    }

    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        use clap::builder::PossibleValue;
        Some(match self {
            Self::Legacy => PossibleValue::new("legacy"),
            Self::Readable => PossibleValue::new("readable"),
            Self::ByUp => PossibleValue::new("by-up")
                .alias("by_up")
                .alias("up-dir")
                .alias("up_dir"),
        })
    }
}

/// Metadata required to render an output media path under any [`FilenameStyle`].
#[derive(Debug, Clone)]
pub struct FilenameContext<'a> {
    pub aid: i64,
    pub bv_id: &'a str,
    pub up_name: Option<&'a str>,
    pub up_id: Option<i64>,
    pub title: &'a str,
    pub cid: Option<i64>,
    pub page: i64,
    pub total_pages: usize,
    pub part: &'a str,
    pub ext: &'a str,
}

impl FilenameContext<'_> {
    pub fn is_multipage(&self) -> bool {
        self.total_pages > 1 || self.page > 1
    }
}

/// Rendered relative output path and normalized DB `local_path` string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedMediaPath {
    /// OS-native relative path suitable for `output_dir.join(&rendered.rel_path)`.
    pub rel_path: PathBuf,
    /// Forward-slash normalized relative path stored in `media_page.local_path`.
    pub db_local_path: String,
    /// `true` when the rendered path includes a parent directory segment (e.g. `ByUp`).
    pub has_subdirs: bool,
}

/// Zero-padding width for multi-page `P{page_pad}` markers (`>= 2`).
pub fn page_pad_width(total_pages: usize, page: i64) -> usize {
    let max_page = i64::try_from(total_pages)
        .unwrap_or(i64::MAX)
        .max(page)
        .max(1);
    max_page.to_string().len().max(2)
}

/// Format a 1-based zero-padded page number (without the leading `'P'`).
pub fn format_page_pad(total_pages: usize, page: i64) -> String {
    let p = page.max(1);
    let width = page_pad_width(total_pages, p);
    format!("{p:0width$}")
}

/// Return the canonical bracketed ID payload (`BV1...` preserving exact base58 payload case,
/// computed offline via `aid_to_bvid` when DB stored empty/`av{aid}`, falling back to `av{aid}`).
pub fn canonical_id_tag(aid: i64, bv_id: &str) -> String {
    let trimmed = bv_id.trim();
    if id_parse::bvid_to_aid(trimmed).is_some() {
        let mut bytes = trimmed.as_bytes().to_vec();
        bytes[0] = b'B';
        bytes[1] = b'V';
        if let Ok(normalized) = String::from_utf8(bytes) {
            return normalized;
        }
    }
    if let Some(computed) = id_parse::aid_to_bvid(aid) {
        return computed;
    }
    format!("av{aid}")
}

/// Returns `true` when a sanitized multi-page `part` carries no information beyond `title` or
/// `P{page_pad}` (empty, case-insensitively equal to `clean_title`, or pure page-number label
/// `"{page}"` / `"P{page}"` / `"P{page_pad}"` / `"({page})"`).
pub fn is_redundant_part(clean_part: &str, clean_title: &str, page: i64, page_pad: &str) -> bool {
    let p = clean_part.trim();
    if p.is_empty() {
        return true;
    }
    let t = clean_title.trim();
    if !t.is_empty() && (p.eq_ignore_ascii_case(t) || p.to_lowercase() == t.to_lowercase()) {
        return true;
    }
    let p_num = page.max(1);
    let p_lower = p.to_ascii_lowercase();
    let pad_lower = page_pad.trim().to_ascii_lowercase();
    p == p_num.to_string()
        || p_lower == format!("p{p_num}")
        || (!pad_lower.is_empty() && p_lower == format!("p{pad_lower}"))
        || p == format!("({p_num})")
}

fn is_stripped_zero_width_or_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{200B}'
            | '\u{200C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn is_variation_selector(c: char) -> bool {
    matches!(c, '\u{FE00}'..='\u{FE0F}' | '\u{E0100}'..='\u{E01EF}')
}

fn is_skin_tone_modifier(c: char) -> bool {
    matches!(c, '\u{1F3FB}'..='\u{1F3FF}')
}

fn is_regional_indicator(c: char) -> bool {
    matches!(c, '\u{1F1E6}'..='\u{1F1FF}')
}

fn is_tag_char(c: char) -> bool {
    matches!(c, '\u{E0020}'..='\u{E007F}')
}

fn collapse_ascii_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for c in s.chars() {
        if c == ' ' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(c);
            prev_space = false;
        }
    }
    out
}

/// Sanitize a single metadata field (`up_name`, `title`, `part`) for `readable` / `by-up`:
/// - Strips zero-width & bidi override characters (preserving ZWJ only inside non-ASCII emoji sequences)
/// - Normalizes Unicode whitespace (`\t`, `\r`, `\n`, NBSP, line/paragraph separators) to single ASCII `' '`
/// - Replaces cross-OS illegal filename characters (`< > : " / \ | ? *` and C0/C1 controls) with `'_'`
///   without destroying Windows device tokens (`CON`, `NUL`, `CON.studio`) mid-filename — whole-component
///   reserved names are safely prefixed with `'_'` by [`guard_path_component`]
/// - Drops pure-dot / pure-space fields and trims trailing `['.', ' ']`
pub fn sanitize_component_v2(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut cleaned = String::with_capacity(raw.len());
    for (i, &c) in chars.iter().enumerate() {
        if is_stripped_zero_width_or_bidi(c) {
            continue;
        }
        if c == '\u{200D}' {
            // Preserve ZWJ only when joining two non-ASCII code points (e.g. emoji sequences).
            let prev_non_ascii = i > 0 && !chars[i - 1].is_ascii();
            let next_non_ascii = i + 1 < chars.len() && !chars[i + 1].is_ascii();
            if prev_non_ascii && next_non_ascii {
                cleaned.push(c);
            }
            continue;
        }
        if c.is_whitespace() || matches!(c, '\u{2028}' | '\u{2029}') {
            cleaned.push(' ');
        } else if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || c.is_control()
        {
            cleaned.push('_');
        } else {
            cleaned.push(c);
        }
    }

    let collapsed = collapse_ascii_spaces(&cleaned);
    let final_str = collapsed.trim().trim_end_matches(['.', ' ']);
    if final_str.is_empty() || final_str.chars().all(|c| c == '.' || c == ' ') {
        return String::new();
    }
    final_str.to_owned()
}

fn sanitize_ext(ext: &str) -> String {
    let opts = SanitizeOptions {
        windows: true,
        truncate: false,
        replacement: "_",
    };
    let cleaned = sanitize_with_options(ext, opts);
    let cleaned = cleaned.trim_matches(|c: char| c == '.' || c == ' ');
    if cleaned.is_empty() {
        "mp4".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Returns `true` if `comp`'s first dot-delimited segment (trimmed of trailing spaces) matches a
/// Windows reserved device name (`CON`, `PRN`, `AUX`, `NUL`, `COM0`..=`COM9`, `LPT0`..=`LPT9`,
/// plus superscript variants `COM¹`/`COM²`/`COM³`/`LPT¹`/`LPT²`/`LPT³`).
pub fn is_windows_reserved_component(comp: &str) -> bool {
    let first_seg = comp.split('.').next().unwrap_or("").trim_end_matches(' ');
    if first_seg.is_empty() {
        return false;
    }
    let upper = first_seg.to_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    if let Some(rest) = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
    {
        let mut chars = rest.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return ch.is_ascii_digit() || matches!(ch, '\u{00B9}' | '\u{00B2}' | '\u{00B3}');
        }
    }
    false
}

/// Guard a finalized path component (directory name OR filename stem) across Unix, macOS, and
/// Windows:
/// - Trims trailing `['.', ' ']`
/// - Prefixes `'_'` if the component starts with `'.'` (Unix hidden / dot-dir) or `'-'` (CLI flag)
/// - Prefixes `'_'` if the first-`.` prefix is a Windows reserved device name
pub fn guard_path_component(comp: &str) -> String {
    let trimmed = comp.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('.')
        || trimmed.starts_with('-')
        || is_windows_reserved_component(trimmed)
    {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes without splitting combining marks, ZWJ emoji
/// sequences, variation selectors, Fitzpatrick skin-tone modifiers, tag sequences, or regional
/// indicator flag pairs.
pub fn truncate_utf8_bytes_safe(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s.trim_end_matches(['.', ' ']);
    }
    if max_bytes == 0 {
        return "";
    }

    let mut last_safe_end = 0usize;
    let mut prev_was_zwj = false;
    let mut ri_run_len = 0usize;
    let mut has_started = false;

    for (idx, c) in s.char_indices() {
        let is_ri = is_regional_indicator(c);
        let continues_cluster = has_started
            && (prev_was_zwj
                || c == '\u{200D}'
                || is_variation_selector(c)
                || is_skin_tone_modifier(c)
                || is_tag_char(c)
                || c.width() == Some(0)
                || (is_ri && ri_run_len % 2 == 1));

        if has_started && !continues_cluster {
            if idx <= max_bytes {
                last_safe_end = idx;
            } else {
                break;
            }
        }

        has_started = true;
        prev_was_zwj = c == '\u{200D}';
        if is_ri {
            if continues_cluster {
                ri_run_len += 1;
            } else {
                ri_run_len = 1;
            }
        } else {
            ri_run_len = 0;
        }
    }

    if s.len() <= max_bytes {
        last_safe_end = s.len();
    }

    s[..last_safe_end].trim_end_matches(['.', ' '])
}

/// Build an output media path for `style` and `ctx` strictly obeying per-component byte budgets.
pub fn build_media_path(style: FilenameStyle, ctx: &FilenameContext<'_>) -> RenderedMediaPath {
    build_media_path_inner(style, ctx, None)
}

/// Build an output media path with a conflict suffix ` ({suffix_n})` immediately before `.{ext}`,
/// shrinking variable fields as needed so `[BV...]` / `P{page_pad}` / `({page})` are never lost.
pub fn build_media_path_with_suffix(
    style: FilenameStyle,
    ctx: &FilenameContext<'_>,
    suffix_n: u32,
) -> RenderedMediaPath {
    build_media_path_inner(style, ctx, Some(suffix_n))
}

fn build_media_path_inner(
    style: FilenameStyle,
    ctx: &FilenameContext<'_>,
    suffix_n: Option<u32>,
) -> RenderedMediaPath {
    match style {
        FilenameStyle::Legacy => {
            let file_name = match suffix_n {
                None => build_safe_filename(
                    ctx.aid,
                    ctx.title,
                    ctx.page,
                    ctx.part,
                    !ctx.is_multipage(),
                    ctx.ext,
                ),
                Some(n) => build_legacy_filename_with_suffix(ctx, n),
            };
            RenderedMediaPath {
                rel_path: PathBuf::from(&file_name),
                db_local_path: file_name,
                has_subdirs: false,
            }
        }
        FilenameStyle::Readable => {
            let clean_up = sanitize_component_v2(ctx.up_name.unwrap_or(""));
            let file_name = build_readable_filename(&clean_up, ctx, suffix_n);
            RenderedMediaPath {
                rel_path: PathBuf::from(&file_name),
                db_local_path: file_name,
                has_subdirs: false,
            }
        }
        FilenameStyle::ByUp => {
            let clean_up = sanitize_component_v2(ctx.up_name.unwrap_or(""));
            let dir_name = build_up_dir_component(&clean_up);
            let file_name = build_readable_filename("", ctx, suffix_n);
            if dir_name.is_empty() {
                RenderedMediaPath {
                    rel_path: PathBuf::from(&file_name),
                    db_local_path: file_name,
                    has_subdirs: false,
                }
            } else {
                RenderedMediaPath {
                    rel_path: PathBuf::from(&dir_name).join(&file_name),
                    db_local_path: format!("{dir_name}/{file_name}"),
                    has_subdirs: true,
                }
            }
        }
    }
}

fn build_up_dir_component(clean_up: &str) -> String {
    if clean_up.is_empty() {
        return String::new();
    }
    let truncated = truncate_utf8_bytes_safe(clean_up, MAX_DIR_COMPONENT_BYTES);
    let guarded = guard_path_component(truncated);
    if guarded.len() <= MAX_DIR_COMPONENT_BYTES {
        return guarded;
    }
    let shrunk = truncate_utf8_bytes_safe(clean_up, MAX_DIR_COMPONENT_BYTES.saturating_sub(1));
    guard_path_component(shrunk)
}

fn build_readable_filename(
    clean_up: &str,
    ctx: &FilenameContext<'_>,
    suffix_n: Option<u32>,
) -> String {
    let clean_ext = sanitize_ext(ctx.ext);
    let id_tag = canonical_id_tag(ctx.aid, ctx.bv_id);
    let is_multipage = ctx.is_multipage();
    let page_pad = format_page_pad(ctx.total_pages, ctx.page);

    let clean_title = sanitize_component_v2(ctx.title);
    let raw_clean_part = if is_multipage {
        sanitize_component_v2(ctx.part)
    } else {
        String::new()
    };
    let clean_part =
        if is_multipage && !is_redundant_part(&raw_clean_part, &clean_title, ctx.page, &page_pad) {
            raw_clean_part
        } else {
            String::new()
        };

    let attempt = assemble_readable_filename(
        clean_up,
        &clean_title,
        &clean_part,
        is_multipage,
        &page_pad,
        &id_tag,
        &clean_ext,
        suffix_n,
        MAX_FILENAME_BYTES,
    );
    if attempt.len() <= MAX_FILENAME_BYTES {
        return attempt;
    }
    // `guard_path_component` added a 1-byte `_` prefix right at the 240-byte ceiling; re-assemble
    // with 1 byte reserved so total length is strictly `<= MAX_FILENAME_BYTES`.
    assemble_readable_filename(
        clean_up,
        &clean_title,
        &clean_part,
        is_multipage,
        &page_pad,
        &id_tag,
        &clean_ext,
        suffix_n,
        MAX_FILENAME_BYTES.saturating_sub(1),
    )
}

#[allow(clippy::too_many_arguments)]
fn assemble_readable_filename(
    clean_up: &str,
    clean_title: &str,
    clean_part: &str,
    is_multipage: bool,
    page_pad: &str,
    id_tag: &str,
    clean_ext: &str,
    suffix_n: Option<u32>,
    max_bytes: usize,
) -> String {
    let ext_tail = match suffix_n {
        Some(n) => format!(" ({n}).{clean_ext}"),
        None => format!(".{clean_ext}"),
    };
    let id_bracket = format!("[{id_tag}]");

    let has_up = !clean_up.is_empty();
    let has_title = !clean_title.is_empty();
    let has_head = has_up || has_title;
    let has_part = is_multipage && !clean_part.is_empty();

    let up_title_sep_len = if has_up && has_title { 3 } else { 0 }; // " - "
    let page_marker_len = if is_multipage {
        if has_head {
            4 + page_pad.len() // " - P{pad}"
        } else {
            1 + page_pad.len() // "P{pad}"
        }
    } else {
        0
    };
    let part_sep_len = if has_part { 1 } else { 0 }; // " "
    let id_sep_len = if has_head || is_multipage { 1 } else { 0 }; // " "

    let fixed_len = up_title_sep_len
        + page_marker_len
        + part_sep_len
        + id_sep_len
        + id_bracket.len()
        + ext_tail.len();
    let budget = max_bytes.saturating_sub(fixed_len);

    let (up_budget, title_budget, part_budget) =
        if clean_up.len() + clean_title.len() + clean_part.len() <= budget {
            (clean_up.len(), clean_title.len(), clean_part.len())
        } else {
            let up_b = if has_up {
                clean_up.len().min(MAX_UP_NAME_BYTES).min(budget / 4)
            } else {
                0
            };
            let tp_budget = budget.saturating_sub(up_b);
            if !has_part {
                (up_b, tp_budget, 0)
            } else if clean_title.len() + clean_part.len() <= tp_budget {
                (up_b, clean_title.len(), clean_part.len())
            } else {
                let title_share = (tp_budget * 3) / 5;
                let part_share = tp_budget.saturating_sub(title_share);
                if clean_title.len() <= title_share {
                    (
                        up_b,
                        clean_title.len(),
                        tp_budget.saturating_sub(clean_title.len()),
                    )
                } else if clean_part.len() <= part_share {
                    (
                        up_b,
                        tp_budget.saturating_sub(clean_part.len()),
                        clean_part.len(),
                    )
                } else {
                    (up_b, title_share, part_share)
                }
            }
        };

    let t_up = truncate_utf8_bytes_safe(clean_up, up_budget);
    let t_title = truncate_utf8_bytes_safe(clean_title, title_budget);
    let t_part = if has_part {
        truncate_utf8_bytes_safe(clean_part, part_budget)
    } else {
        ""
    };

    let head = match (t_up.is_empty(), t_title.is_empty()) {
        (false, false) => format!("{t_up} - {t_title}"),
        (false, true) => t_up.to_owned(),
        (true, false) => t_title.to_owned(),
        (true, true) => String::new(),
    };

    let body = if is_multipage {
        let page_seg = if t_part.is_empty() {
            format!("P{page_pad}")
        } else {
            format!("P{page_pad} {t_part}")
        };
        if head.is_empty() {
            page_seg
        } else {
            format!("{head} - {page_seg}")
        }
    } else {
        head
    };

    let raw_stem = if body.is_empty() {
        id_bracket
    } else {
        format!("{body} {id_bracket}")
    };
    let guarded_stem = guard_path_component(&raw_stem);
    format!("{guarded_stem}{ext_tail}")
}

fn build_legacy_filename_with_suffix(ctx: &FilenameContext<'_>, suffix_n: u32) -> String {
    let sanitize_opts = SanitizeOptions {
        windows: true,
        truncate: false,
        replacement: "_",
    };
    let clean_ext = sanitize_ext(ctx.ext);
    let clean_title = sanitize_with_options(ctx.title.trim(), sanitize_opts.clone())
        .trim()
        .trim_end_matches(['.', ' '])
        .to_owned();
    let clean_part = sanitize_with_options(ctx.part.trim(), sanitize_opts)
        .trim()
        .trim_end_matches(['.', ' '])
        .to_owned();

    let prefix = format!("{}-", ctx.aid);
    let suffix = format!(" ({suffix_n}).{clean_ext}");

    if !ctx.is_multipage() {
        let fixed_len = prefix.len() + suffix.len();
        let budget = MAX_FILENAME_BYTES.saturating_sub(fixed_len);
        let trunc_title = truncate_utf8_bytes_safe(&clean_title, budget);
        let stem = if trunc_title.is_empty() {
            format!("{}", ctx.aid)
        } else {
            format!("{prefix}{trunc_title}")
        };
        let stem = stem.trim_end_matches(['.', ' ']);
        return format!("{stem}{suffix}");
    }

    let page_marker = format!("({})", ctx.page);
    if clean_part.is_empty() {
        let fixed_len = prefix.len() + page_marker.len() + suffix.len();
        let budget = MAX_FILENAME_BYTES.saturating_sub(fixed_len);
        let trunc_title = truncate_utf8_bytes_safe(&clean_title, budget);
        let stem = format!("{prefix}{trunc_title}{page_marker}");
        let stem = stem.trim_end_matches(['.', ' ']);
        return format!("{stem}{suffix}");
    }

    let fixed_len = prefix.len() + page_marker.len() + 1 + suffix.len();
    let budget = MAX_FILENAME_BYTES.saturating_sub(fixed_len);
    let (title_budget, part_budget) = if clean_title.len() + clean_part.len() <= budget {
        (clean_title.len(), clean_part.len())
    } else {
        let half = budget / 2;
        if clean_title.len() <= half {
            (clean_title.len(), budget.saturating_sub(clean_title.len()))
        } else if clean_part.len() <= half {
            (budget.saturating_sub(clean_part.len()), clean_part.len())
        } else {
            (half, budget.saturating_sub(half))
        }
    };

    let trunc_title = truncate_utf8_bytes_safe(&clean_title, title_budget);
    let trunc_part = truncate_utf8_bytes_safe(&clean_part, part_budget);
    let stem = if trunc_part.is_empty() {
        format!("{prefix}{trunc_title}{page_marker}")
    } else {
        format!("{prefix}{trunc_title}{page_marker}-{trunc_part}")
    };
    let stem = stem.trim_end_matches(['.', ' ']);
    format!("{stem}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn sample_ctx<'a>(
        aid: i64,
        bv_id: &'a str,
        up_name: Option<&'a str>,
        title: &'a str,
        page: i64,
        total_pages: usize,
        part: &'a str,
        ext: &'a str,
    ) -> FilenameContext<'a> {
        FilenameContext {
            aid,
            bv_id,
            up_name,
            up_id: up_name.map(|_| 42),
            title,
            cid: Some(279_786),
            page,
            total_pages,
            part,
            ext,
        }
    }

    #[test]
    fn filename_style_parsing_and_display_roundtrip() {
        assert_eq!(FilenameStyle::default(), FilenameStyle::Legacy);
        for (raw, expected) in [
            ("legacy", FilenameStyle::Legacy),
            ("LEGACY", FilenameStyle::Legacy),
            ("readable", FilenameStyle::Readable),
            ("Readable", FilenameStyle::Readable),
            ("by-up", FilenameStyle::ByUp),
            ("by_up", FilenameStyle::ByUp),
            ("up-dir", FilenameStyle::ByUp),
            ("UP_DIR", FilenameStyle::ByUp),
        ] {
            assert_eq!(FilenameStyle::from_str(raw).unwrap(), expected);
        }
        assert_eq!(FilenameStyle::Legacy.to_string(), "legacy");
        assert_eq!(FilenameStyle::Readable.to_string(), "readable");
        assert_eq!(FilenameStyle::ByUp.to_string(), "by-up");
        assert!(!FilenameStyle::Legacy.has_subdirs());
        assert!(!FilenameStyle::Readable.has_subdirs());
        assert!(FilenameStyle::ByUp.has_subdirs());
        assert!(FilenameStyle::from_str("custom").is_err());
    }

    #[test]
    fn page_pad_width_scales_with_total_pages_and_current_page() {
        assert_eq!(page_pad_width(1, 1), 2);
        assert_eq!(page_pad_width(9, 1), 2);
        assert_eq!(page_pad_width(99, 1), 2);
        assert_eq!(page_pad_width(100, 1), 3);
        assert_eq!(page_pad_width(999, 5), 3);
        assert_eq!(page_pad_width(1000, 1), 4);
        // Defensive: page > total_pages
        assert_eq!(page_pad_width(1, 120), 3);
        assert_eq!(format_page_pad(12, 3), "03");
        assert_eq!(format_page_pad(120, 3), "003");
    }

    #[test]
    fn canonical_id_tag_normalizes_prefix_preserves_case_and_heals_placeholder() {
        assert_eq!(canonical_id_tag(170_001, "BV17x411w7KC"), "BV17x411w7KC");
        assert_eq!(canonical_id_tag(170_001, "bv17x411w7KC"), "BV17x411w7KC");
        // Placeholder av{aid} or empty bv_id healed via offline aid_to_bvid!
        assert_eq!(canonical_id_tag(170_001, "av170001"), "BV17x411w7KC");
        assert_eq!(canonical_id_tag(170_001, ""), "BV17x411w7KC");
        // Out-of-range AID falls back to av{aid}
        assert_eq!(canonical_id_tag(0, ""), "av0");
    }

    #[test]
    fn is_redundant_part_matches_empty_title_and_pure_page_labels() {
        assert!(is_redundant_part("", "Title", 1, "01"));
        assert!(is_redundant_part("   ", "Title", 1, "01"));
        assert!(is_redundant_part("Title", "Title", 1, "01"));
        assert!(is_redundant_part("title", "TITLE", 1, "01"));
        assert!(is_redundant_part("1", "Title", 1, "01"));
        assert!(is_redundant_part("P1", "Title", 1, "01"));
        assert!(is_redundant_part("p1", "Title", 1, "01"));
        assert!(is_redundant_part("P01", "Title", 1, "01"));
        assert!(is_redundant_part("p01", "Title", 1, "01"));
        assert!(is_redundant_part("(1)", "Title", 1, "01"));
        // Distinct semantic parts are preserved
        assert!(!is_redundant_part("P01 导论", "Title", 1, "01"));
        assert!(!is_redundant_part("第1集", "Title", 1, "01"));
        assert!(!is_redundant_part("P2", "Title", 1, "01"));
        assert!(!is_redundant_part("曝光三要素", "摄影教程", 1, "01"));
    }

    #[test]
    fn readable_and_by_up_formatting_single_multi_dedup_and_missing_up() {
        // Single-page with UP
        let single = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("影视飓风"),
            "为什么画质越来越差",
            1,
            1,
            "为什么画质越来越差",
            "mp4",
        );
        let r = build_media_path(FilenameStyle::Readable, &single);
        assert_eq!(
            r.db_local_path,
            "影视飓风 - 为什么画质越来越差 [BV17x411w7KC].mp4"
        );
        assert!(!r.has_subdirs);

        let b = build_media_path(FilenameStyle::ByUp, &single);
        assert_eq!(
            b.db_local_path,
            "影视飓风/为什么画质越来越差 [BV17x411w7KC].mp4"
        );
        assert_eq!(
            b.rel_path,
            PathBuf::from("影视飓风").join("为什么画质越来越差 [BV17x411w7KC].mp4")
        );
        assert!(b.has_subdirs);

        // Multi-page with distinct part (12 pages -> P01)
        let multi = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("影视飓风"),
            "摄影教程",
            1,
            12,
            "曝光三要素",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &multi).db_local_path,
            "影视飓风 - 摄影教程 - P01 曝光三要素 [BV17x411w7KC].mp4"
        );
        assert_eq!(
            build_media_path(FilenameStyle::ByUp, &multi).db_local_path,
            "影视飓风/摄影教程 - P01 曝光三要素 [BV17x411w7KC].mp4"
        );

        // Multi-page with 120 pages -> P001, and redundant part == title or "P1"
        let multi_dedup = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("影视飓风"),
            "摄影教程",
            1,
            120,
            "摄影教程",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &multi_dedup).db_local_path,
            "影视飓风 - 摄影教程 - P001 [BV17x411w7KC].mp4"
        );
        let multi_p1 = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("影视飓风"),
            "摄影教程",
            1,
            5,
            "P1",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &multi_p1).db_local_path,
            "影视飓风 - 摄影教程 - P01 [BV17x411w7KC].mp4"
        );

        // Missing UP fallback
        let no_up = sample_ctx(170_001, "BV17x411w7KC", None, "无UP标题", 1, 1, "", "m4a");
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &no_up).db_local_path,
            "无UP标题 [BV17x411w7KC].m4a"
        );
        let by_up_no_up = build_media_path(FilenameStyle::ByUp, &no_up);
        assert_eq!(by_up_no_up.db_local_path, "无UP标题 [BV17x411w7KC].m4a");
        assert!(!by_up_no_up.has_subdirs);

        // Pathological empty UP and pure-dot title -> `[BV...].mp4`
        let empty = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("..."),
            " . . ",
            1,
            1,
            "",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &empty).db_local_path,
            "[BV17x411w7KC].mp4"
        );
        let empty_multi = sample_ctx(170_001, "BV17x411w7KC", None, "...", 2, 5, "", "mp4");
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &empty_multi).db_local_path,
            "P02 [BV17x411w7KC].mp4"
        );
    }

    #[test]
    fn legacy_mode_matches_build_safe_filename_byte_for_byte() {
        for (title, part, page, total, ext) in [
            ("普通标题", "", 1, 1, "mp4"),
            ("A/B:C*D?\"<E>|... ", "", 1, 1, "m4a"),
            ("-50℃极限挑战", "-P1", 1, 3, "mp4"),
            ("Multi", "Part Name", 2, 3, "mp4"),
            ("Multi", "", 2, 3, "mp4"),
        ] {
            let ctx = sample_ctx(
                170_001,
                "BV17x411w7KC",
                Some("UP"),
                title,
                page,
                total,
                part,
                ext,
            );
            let rendered = build_media_path(FilenameStyle::Legacy, &ctx);
            let expected =
                build_safe_filename(170_001, title, page, part, total <= 1 && page <= 1, ext);
            assert_eq!(rendered.db_local_path, expected);
            assert!(!rendered.has_subdirs);
        }
    }

    #[test]
    fn edge_case_sanitization_leading_dot_dash_bidi_and_windows_reserved() {
        // Leading `.` and `-` guarded in both Readable filenames and ByUp directories
        let dot_up = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some(".NET官方"),
            "教程",
            1,
            1,
            "",
            "mp4",
        );
        let r_dot = build_media_path(FilenameStyle::Readable, &dot_up);
        assert_eq!(r_dot.db_local_path, "_.NET官方 - 教程 [BV17x411w7KC].mp4");
        let b_dot = build_media_path(FilenameStyle::ByUp, &dot_up);
        assert_eq!(b_dot.db_local_path, "_.NET官方/教程 [BV17x411w7KC].mp4");
        assert!(!b_dot.db_local_path.starts_with('.'));

        let dash_up = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("-LKs-"),
            "-50℃挑战",
            1,
            1,
            "",
            "mp4",
        );
        let r_dash = build_media_path(FilenameStyle::Readable, &dash_up);
        assert_eq!(r_dash.db_local_path, "_-LKs- - -50℃挑战 [BV17x411w7KC].mp4");
        let b_dash = build_media_path(FilenameStyle::ByUp, &dash_up);
        assert_eq!(b_dash.db_local_path, "_-LKs-/_-50℃挑战 [BV17x411w7KC].mp4");

        // Zero-width & bidi override characters stripped; whitespace collapsed
        let dirty = "  hello\t\n\u{00A0}world\u{200B}\u{202E}test  ... ";
        assert_eq!(sanitize_component_v2(dirty), "hello worldtest");

        // Direct guard_path_component checks on Windows reserved names (including first-dot prefix & superscripts)
        for reserved in [
            "CON",
            "con",
            "PRN",
            "AUX",
            "NUL",
            "COM0",
            "COM1",
            "COM9",
            "LPT0",
            "LPT9",
            "COM\u{00B9}",
            "LPT\u{00B2}",
            "CON.studio - Title [BV17x411w7KC]",
            "NUL   .foo [BV17x411w7KC]",
            ".hidden",
            "-flag",
        ] {
            let guarded = guard_path_component(reserved);
            assert!(
                guarded.starts_with('_'),
                "expected '_' guard for '{reserved}', got '{guarded}'"
            );
        }
        assert_eq!(
            guard_path_component("CON - Title [BV17x411w7KC]"),
            "CON - Title [BV17x411w7KC]"
        );
        assert_eq!(guard_path_component("Normal... "), "Normal");

        // End-to-end `build_media_path` for Windows-reserved field values (`CON`, `CON.studio`, `NUL`):
        // field tokens are preserved intact, and whole-component reserved names get `_` prefix!
        let con_up = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("CON"),
            "Title",
            1,
            1,
            "",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &con_up).db_local_path,
            "CON - Title [BV17x411w7KC].mp4"
        );
        assert_eq!(
            build_media_path(FilenameStyle::ByUp, &con_up).db_local_path,
            "_CON/Title [BV17x411w7KC].mp4"
        );

        let con_dot_up = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("CON.studio"),
            "Title",
            1,
            1,
            "",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &con_dot_up).db_local_path,
            "_CON.studio - Title [BV17x411w7KC].mp4"
        );
        assert_eq!(
            build_media_path(FilenameStyle::ByUp, &con_dot_up).db_local_path,
            "_CON.studio/Title [BV17x411w7KC].mp4"
        );

        let nul_part = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some("Alice"),
            "Series",
            1,
            3,
            "NUL",
            "mp4",
        );
        assert_eq!(
            build_media_path(FilenameStyle::Readable, &nul_part).db_local_path,
            "Alice - Series - P01 NUL [BV17x411w7KC].mp4"
        );
        assert_eq!(
            build_media_path(FilenameStyle::ByUp, &nul_part).db_local_path,
            "Alice/Series - P01 NUL [BV17x411w7KC].mp4"
        );

        // Illegal chars & C0/C1 control chars are still replaced with `_` in sanitize_component_v2
        assert_eq!(
            sanitize_component_v2("A/B\\C:D*E?F\"G<H>I|J\x01\u{0085}K... "),
            "A_B_C_D_E_F_G_H_I_J_ K"
        );
    }

    #[test]
    fn grapheme_safe_utf8_truncation_preserves_combining_zwj_modifiers_and_flags() {
        // Combining acute accent (`e` + U+0301 = 3 bytes)
        assert_eq!(truncate_utf8_bytes_safe("xe\u{0301}y", 2), "x");
        assert_eq!(truncate_utf8_bytes_safe("xe\u{0301}y", 4), "xe\u{0301}");

        // Variation selector (`❤️` = U+2764 3B + U+FE0F 3B = 6B)
        let heart = "a\u{2764}\u{FE0F}b";
        assert_eq!(truncate_utf8_bytes_safe(heart, 5), "a");
        assert_eq!(truncate_utf8_bytes_safe(heart, 7), "a\u{2764}\u{FE0F}");

        // Fitzpatrick skin-tone modifier (`👍🏽` = 4B + 4B = 8B)
        let thumb = "a\u{1F44D}\u{1F3FD}b";
        assert_eq!(truncate_utf8_bytes_safe(thumb, 5), "a");
        assert_eq!(truncate_utf8_bytes_safe(thumb, 9), "a\u{1F44D}\u{1F3FD}");

        // ZWJ family emoji (`👨‍👩‍👧‍👦` = 25B)
        let family = "a\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}b";
        assert_eq!(truncate_utf8_bytes_safe(family, 12), "a");
        assert_eq!(
            truncate_utf8_bytes_safe(family, 26),
            "a\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}"
        );
        // sanitize_component_v2 preserves ZWJ emoji sequence intact
        assert_eq!(sanitize_component_v2(family), family);

        // Regional indicator flag pairs (`🇨🇳` = 8B, `🇯🇵` = 8B)
        let flags = "\u{1F1E8}\u{1F1F3}\u{1F1EF}\u{1F1F5}";
        assert_eq!(truncate_utf8_bytes_safe(flags, 12), "\u{1F1E8}\u{1F1F3}");
        assert_eq!(truncate_utf8_bytes_safe(flags, 4), "");
    }

    #[test]
    fn byte_budgets_and_suffix_preserve_bvid_and_page_under_240_bytes() {
        let long_up = "-超长用户名测试字节截断不会挤占视频标题空间".repeat(4);
        let long_title = "这是一个非常非常长的中文视频标题用来测试文件名字节长度截断".repeat(5);
        let long_part = "分集名称也非常长包含各种说明文字和课程章节信息".repeat(5);

        let p1 = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some(&long_up),
            &long_title,
            1,
            120,
            &long_part,
            "mp4",
        );
        let p2 = sample_ctx(
            170_001,
            "BV17x411w7KC",
            Some(&long_up),
            &long_title,
            2,
            120,
            &long_part,
            "mp4",
        );

        let r1 = build_media_path(FilenameStyle::Readable, &p1);
        let r2 = build_media_path(FilenameStyle::Readable, &p2);
        assert!(r1.db_local_path.len() <= MAX_FILENAME_BYTES);
        assert!(r2.db_local_path.len() <= MAX_FILENAME_BYTES);
        assert!(r1.db_local_path.contains(" - P001 "));
        assert!(r2.db_local_path.contains(" - P002 "));
        assert!(r1.db_local_path.ends_with(" [BV17x411w7KC].mp4"));
        assert!(!r1.db_local_path.starts_with('-'));
        assert_ne!(r1.db_local_path, r2.db_local_path);

        // ByUp directory component capped <= MAX_DIR_COMPONENT_BYTES even with leading `-` -> `_` guard
        let by_up = build_media_path(FilenameStyle::ByUp, &p1);
        assert!(by_up.has_subdirs);
        let (dir, file) = by_up.db_local_path.split_once('/').unwrap();
        assert!(
            dir.len() <= MAX_DIR_COMPONENT_BYTES,
            "dir len: {}",
            dir.len()
        );
        assert!(file.len() <= MAX_FILENAME_BYTES, "file len: {}", file.len());
        assert!(!dir.starts_with('-'));
        assert!(file.ends_with(" [BV17x411w7KC].mp4"));

        // Suffix variant preserves [BV...], P001, and stays <= 240 bytes
        let r1_s2 = build_media_path_with_suffix(FilenameStyle::Readable, &p1, 2);
        assert!(r1_s2.db_local_path.len() <= MAX_FILENAME_BYTES);
        assert!(r1_s2.db_local_path.contains(" - P001 "));
        assert!(r1_s2.db_local_path.ends_with(" [BV17x411w7KC] (2).mp4"));

        let legacy_s2 = build_media_path_with_suffix(FilenameStyle::Legacy, &p1, 2);
        assert!(legacy_s2.db_local_path.len() <= MAX_FILENAME_BYTES);
        assert!(legacy_s2.db_local_path.starts_with("170001-"));
        assert!(legacy_s2.db_local_path.contains("(1)"));
        assert!(legacy_s2.db_local_path.ends_with(" (2).mp4"));
    }
}
