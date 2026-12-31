use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use futures::StreamExt as _;
use serde::Serialize;

use crate::{
    db::{Db, media_up::real_up_name},
    downloader::{metadata_size_and_inode, parse_comment_tag, try_resolve_recorded_path},
    entity::{media, media_page},
    id_parse::{aid_to_bvid, bvid_to_aid},
    muxer::Muxer,
    naming::{format_page_pad, guard_path_component, is_redundant_part, sanitize_component_v2},
    state::{MediaPageState, MediaState},
};

/// Media container class derived from a file's extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaClass {
    Video,
    Audio,
    NonMedia,
}

/// Classify a file path by container extension. Sidecars (`.jpg`, `.nfo`, `.ass`, `.xml`, `.json`),
/// temporary/partial files (`.part`, `.tmp`), and extensionless files are [`MediaClass::NonMedia`].
pub fn classify_media_extension(path: &Path) -> MediaClass {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return MediaClass::NonMedia;
    };
    match ext.to_ascii_lowercase().as_str() {
        "mp4" | "mkv" | "webm" | "mov" | "flv" | "m4v" | "ts" | "avi" | "wmv" => MediaClass::Video,
        "m4a" | "mp3" | "flac" | "opus" | "ogg" | "aac" | "wav" | "wma" | "alac" => {
            MediaClass::Audio
        }
        _ => MediaClass::NonMedia,
    }
}

/// Confidence tier that produced a reconciliation match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchConfidence {
    ExactPath,
    ContainerTag,
    SameDiskInode,
    CanonicalFilename,
    SecondaryFilename,
}

/// Reason why reconciliation refused to auto-link an ambiguous page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AmbiguityReason {
    /// Two or more completed `media_page` rows point to the same canonical on-disk file.
    DuplicateRecordedPath,
    /// Two or more unclaimed files tied at the best confidence tier for this page.
    MultipleMatchingFiles,
    /// Two or more unresolved pages tied at the best confidence tier for the same file.
    CompetingPages,
    /// Multi-page media has a markerless file with no container tag and no single-page provenance.
    UnverifiedMarkerlessMultipage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelocatedPage {
    pub media_id: i64,
    pub cid: i64,
    pub page: i32,
    pub old_local_path: Option<String>,
    pub new_local_path: String,
    /// Exact native filesystem path on disk (avoids lossy separator round-tripping on Unix).
    #[serde(skip)]
    pub new_full_path: PathBuf,
    pub file_size: Option<i64>,
    pub file_inode: Option<i64>,
    pub confidence: MatchConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AmbiguousPage {
    pub media_id: i64,
    pub cid: i64,
    pub page: i32,
    pub old_local_path: Option<String>,
    pub candidates: Vec<String>,
    pub reason: AmbiguityReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct MissingPage {
    pub media_id: i64,
    pub cid: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchedLegacyMedia {
    pub media_id: i64,
    /// Forward-slash normalized relative paths under `output_dir` for all matched files.
    pub paths: Vec<String>,
    /// Exact native filesystem paths corresponding 1-to-1 with `paths`.
    #[serde(skip)]
    pub full_paths: Vec<PathBuf>,
    pub confidence: MatchConfidence,
}

/// Configuration controlling reconciliation depth, scope, and tag-probe bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileOptions {
    /// Verify only Layer 1 exact `local_path` entries and skip `DiskIndex::scan` / Layers 2–4
    /// (used by `fav rename --no-recheck`).
    pub layer1_only: bool,
    /// Also reconcile `Completed` pages belonging to `Pending`/`Failed`/`Downloading`
    /// partially-downloaded medias (without resurrecting `Failed` medias back to `Pending`).
    pub include_partial_media_pages: bool,
    /// Remove the Layer 4 container-tag probe budget cap.
    pub deep: bool,
    /// Unclaimed eligible media pool size below which Layer 4 probes all unclaimed files
    /// regardless of `file_size` delta (default: 64).
    pub full_probe_threshold: usize,
    /// Maximum Layer 4 tag probes when the unclaimed pool exceeds `full_probe_threshold` and
    /// `deep == false` (default: 128).
    pub max_tag_probes: usize,
    /// Hint that audio-only mode is active (prefer `Audio` over `Video` when a 0-page legacy
    /// media has both video and audio files on disk).
    pub sound_only_hint: bool,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        Self {
            layer1_only: false,
            include_partial_media_pages: false,
            deep: false,
            full_probe_threshold: 64,
            max_tag_probes: 128,
            sound_only_hint: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ReconcileReport {
    pub total_checked_pages: usize,
    pub verified_pages: usize,
    pub total_checked_legacy: usize,
    pub verified_legacy: usize,
    /// Layer 1 exact-verified paths `(media_id, cid) -> full PathBuf` (for `fav rename`).
    pub verified_page_paths: HashMap<(i64, i64), PathBuf>,
    pub relocated: Vec<RelocatedPage>,
    pub ambiguous_pages: Vec<AmbiguousPage>,
    pub ambiguous_legacy_ids: Vec<(i64, Vec<String>)>,
    pub missing_pages: Vec<MissingPage>,
    pub missing_legacy_ids: Vec<i64>,
    /// Unresolved pages whose verification was cut short by the container-tag probe budget cap.
    /// `apply_reconciliation` NEVER resets or wipes metadata for these pages so a follow-up
    /// `--deep` run can still inspect and recover them.
    pub unverified_pages: Vec<MissingPage>,
    /// Unresolved 0-page legacy medias left unverified when the probe budget cap was reached.
    pub unverified_legacy_ids: Vec<i64>,
    pub matched_legacy: Vec<MatchedLegacyMedia>,
    /// Media IDs in this report whose DB state was `Pending`/`Failed`/`Downloading` (partial
    /// media), so `apply_reconciliation` resets only missing pages without overwriting `media.state`.
    pub partial_media_ids: BTreeSet<i64>,
    pub tag_probes_performed: usize,
    pub tag_probe_budget_exceeded: bool,
}

impl ReconcileReport {
    pub fn total_checked(&self) -> usize {
        self.total_checked_pages + self.total_checked_legacy
    }

    pub fn total_verified(&self) -> usize {
        self.verified_pages + self.verified_legacy
    }

    pub fn total_missing_items(&self) -> usize {
        self.missing_pages.len() + self.missing_legacy_ids.len()
    }

    pub fn total_ambiguous_items(&self) -> usize {
        self.ambiguous_pages.len() + self.ambiguous_legacy_ids.len()
    }

    pub fn total_unverified_items(&self) -> usize {
        self.unverified_pages.len() + self.unverified_legacy_ids.len()
    }

    /// Return the set of `Completed` media IDs that have at least one missing page or are a
    /// missing legacy media (excludes partial `Pending`/`Failed` medias and unverified items so
    /// `apply_reconciliation` never resurrects `Failed` medias or destroys unverified metadata).
    pub fn affected_missing_media_ids(&self) -> BTreeSet<i64> {
        let mut ids: BTreeSet<i64> = self
            .missing_pages
            .iter()
            .map(|m| m.media_id)
            .filter(|id| !self.partial_media_ids.contains(id))
            .collect();
        ids.extend(self.missing_legacy_ids.iter().copied());
        ids
    }

    pub fn has_drift(&self) -> bool {
        !self.relocated.is_empty()
            || !self.ambiguous_pages.is_empty()
            || !self.ambiguous_legacy_ids.is_empty()
            || !self.missing_pages.is_empty()
            || !self.missing_legacy_ids.is_empty()
            || !self.unverified_pages.is_empty()
            || !self.unverified_legacy_ids.is_empty()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScopedReconcileReport {
    pub active: ReconcileReport,
    pub inactive: ReconcileReport,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileApplied {
    pub relinked_pages: usize,
    pub reset_pages: u64,
    pub reset_medias: usize,
}

/// Result of evaluating a filename's page marker against a target `(page_num, part)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageMatchResult {
    /// Canonical marker corroborated by `part` text (exact/prefix) or canonical no-part end marker
    /// when `part` is empty/redundant (`naming::is_redundant_part`).
    StrongMatch,
    /// Canonical structural marker matches `page_num` (e.g., edited part name).
    CanonicalMatch,
    /// Only a loose/delimited marker exists (no canonical marker) and matches `page_num`.
    WeakMatch,
    /// No page marker found in filename (normal for single-page files).
    NoMarker,
    /// Filename carries an explicit canonical (or unique multi-page delimited) marker for a
    /// different page `other != page_num`.
    Contradiction(i32),
}

/// Canonical page number extracted from a filename without requiring a target page number
/// (used for 0-page legacy multi-page partitioning and `fav rename` legacy idempotency).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtractedPageMarker {
    pub page: i32,
    pub is_canonical: bool,
    /// Byte offset inside `core_stem` where trailing part text starts, if any.
    pub part_start: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AidPrefixRisk {
    /// Standard legacy AID prefix (`>= 10_000` and not date-shaped).
    Normal,
    /// Strict `YYYY-MM-DD` prefix (high collision risk with dated recordings).
    DateYyyyMmDd,
    /// `YYYYMMDD-`, `YYYY-` (`1990..=2099`), or small numeric prefix `< 10_000`.
    DateOrSmall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrimaryIdentity {
    Bvid(String),
    Aid(i64),
}

#[derive(Debug, Clone, Default)]
struct FileIdentityTokens {
    /// Trailing bracketed `[BV1...]` at end of stem (after stripping optional ` (\d+)` suffix).
    trailing_bracket_bvid: Option<String>,
    /// Trailing bracketed `[av{aid}]` at end of stem (when no trailing `[BV1...]`).
    trailing_bracket_aid: Option<i64>,
    /// Non-trailing `[BV1...]` or `(BV1...)` exact-case validated tokens.
    delimited_bvids: Vec<String>,
    /// Bare token-bounded exact-case validated `BV1...` tokens.
    bare_bvids: Vec<String>,
    /// Strict legacy leading `{aid}-` or `{aid}` prefix (never leading zero, never `(`).
    aid_prefix: Option<(i64, AidPrefixRisk)>,
    /// Non-trailing bracketed `[av{aid}]` tokens.
    bracket_aids: Vec<i64>,
    /// Bare token-bounded `av{aid}` tokens.
    bare_aids: Vec<i64>,
    /// End byte index in `stem` after stripping trailing `[BV1...]`/`[av...]` (+ optional ` (\d+)`).
    core_stem_end: usize,
}

impl FileIdentityTokens {
    fn primary_identity(&self) -> Option<PrimaryIdentity> {
        if let Some(ref bv) = self.trailing_bracket_bvid {
            return Some(PrimaryIdentity::Bvid(bv.clone()));
        }
        if let Some(aid) = self.trailing_bracket_aid {
            return Some(PrimaryIdentity::Aid(aid));
        }
        if let Some((aid, AidPrefixRisk::Normal)) = self.aid_prefix {
            return Some(PrimaryIdentity::Aid(aid));
        }
        None
    }

    fn contradicts_media(&self, media_id: i64, target_bvids: &[String]) -> bool {
        match self.primary_identity() {
            Some(PrimaryIdentity::Bvid(ref file_bv)) => {
                !target_bvids.iter().any(|b| b == file_bv) && bvid_to_aid(file_bv) != Some(media_id)
            }
            Some(PrimaryIdentity::Aid(file_aid)) => {
                file_aid != media_id
                    && aid_to_bvid(file_aid)
                        .is_none_or(|file_bv| !target_bvids.iter().any(|b| b == &file_bv))
            }
            None => false,
        }
    }
}

#[derive(Debug, Clone)]
struct DiskEntry {
    path: PathBuf,
    stem: String,
    ext_lower: String,
    media_class: MediaClass,
    size: u64,
    #[cfg_attr(not(unix), allow(dead_code))]
    inode: Option<u64>,
    #[cfg_attr(not(unix), allow(dead_code))]
    dev: Option<u64>,
    ident: FileIdentityTokens,
}

impl DiskEntry {
    fn core_stem(&self) -> &str {
        self.stem[..self.ident.core_stem_end.min(self.stem.len())].trim_end()
    }
}

#[derive(Debug, Default)]
struct DiskIndex {
    entries: Vec<DiskEntry>,
    #[cfg_attr(not(unix), allow(dead_code))]
    by_inode: HashMap<u64, Vec<usize>>,
    by_primary_bvid: HashMap<String, Vec<usize>>,
    by_secondary_bvid: HashMap<String, Vec<usize>>,
    by_aid_prefix: HashMap<i64, Vec<usize>>,
    by_bracket_aid: HashMap<i64, Vec<usize>>,
    by_bare_aid: HashMap<i64, Vec<usize>>,
    by_size: HashMap<u64, Vec<usize>>,
}

impl DiskIndex {
    fn scan(output_dir: &Path) -> Self {
        let mut entries = Vec::new();
        if !output_dir.is_dir() {
            return Self::default();
        }

        let mut stack = vec![output_dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(read_dir) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in read_dir.flatten() {
                let file_name = entry.file_name();
                let name = file_name.to_string_lossy();
                if name == ".fav" || name == ".fav-tmp" {
                    continue;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let path = entry.path();
                if ft.is_dir() {
                    if !name.starts_with('.') {
                        stack.push(path);
                    }
                    continue;
                }

                // Skip hidden dotfiles (macOS AppleDouble `._*`, `.DS_Store`, `.fav-mux-*.part`),
                // EXCEPT `.fav-ren-*` crash-recovery staging files with a valid media extension.
                if name.starts_with('.') && !name.starts_with(".fav-ren-") {
                    continue;
                }

                let media_class = classify_media_extension(&path);
                if media_class == MediaClass::NonMedia {
                    continue;
                }

                let Ok(meta) = std::fs::metadata(&path) else {
                    continue;
                };
                if !meta.is_file() || meta.len() == 0 {
                    continue;
                }

                let (size, inode, dev) = metadata_size_inode_dev(&meta);
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let ext_lower = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let ident = parse_file_identity(&stem);

                entries.push(DiskEntry {
                    path,
                    stem,
                    ext_lower,
                    media_class,
                    size,
                    inode,
                    dev,
                    ident,
                });
            }
        }

        // Deterministic traversal order across platforms/filesystems.
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Self::from_sorted_entries(entries)
    }

    fn from_sorted_entries(entries: Vec<DiskEntry>) -> Self {
        let mut index = Self {
            entries,
            ..Default::default()
        };
        for (idx, entry) in index.entries.iter().enumerate() {
            if let Some(ino) = entry.inode {
                index.by_inode.entry(ino).or_default().push(idx);
            }
            if let Some(ref bv) = entry.ident.trailing_bracket_bvid {
                index
                    .by_primary_bvid
                    .entry(bv.clone())
                    .or_default()
                    .push(idx);
            }
            for bv in entry
                .ident
                .delimited_bvids
                .iter()
                .chain(entry.ident.bare_bvids.iter())
            {
                let list = index.by_secondary_bvid.entry(bv.clone()).or_default();
                if list.last().copied() != Some(idx) {
                    list.push(idx);
                }
            }
            if let Some((aid, _)) = entry.ident.aid_prefix {
                index.by_aid_prefix.entry(aid).or_default().push(idx);
            }
            if let Some(aid) = entry.ident.trailing_bracket_aid {
                index.by_bracket_aid.entry(aid).or_default().push(idx);
            }
            for &aid in &entry.ident.bracket_aids {
                let list = index.by_bracket_aid.entry(aid).or_default();
                if list.last().copied() != Some(idx) {
                    list.push(idx);
                }
            }
            for &aid in &entry.ident.bare_aids {
                let list = index.by_bare_aid.entry(aid).or_default();
                if list.last().copied() != Some(idx) {
                    list.push(idx);
                }
            }
            index.by_size.entry(entry.size).or_default().push(idx);
        }
        index
    }
}

fn metadata_size_inode_dev(meta: &std::fs::Metadata) -> (u64, Option<u64>, Option<u64>) {
    let (size, inode) = metadata_size_and_inode(meta);
    #[cfg(unix)]
    let dev = {
        use std::os::unix::fs::MetadataExt as _;
        Some(meta.dev())
    };
    #[cfg(not(unix))]
    let dev = None;
    (size, inode, dev)
}

fn normalize_valid_bvid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() != 12 || !trimmed.is_ascii() {
        return None;
    }
    bvid_to_aid(trimmed)?;
    let mut bytes = trimmed.as_bytes().to_vec();
    bytes[0] = b'B';
    bytes[1] = b'V';
    String::from_utf8(bytes).ok()
}

fn target_bvids_for_media(media_id: i64, media_bvid: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(2);
    if let Some(norm) = normalize_valid_bvid(media_bvid) {
        out.push(norm);
    }
    if let Some(computed) = aid_to_bvid(media_id)
        && !out.iter().any(|b| b == &computed)
    {
        out.push(computed);
    }
    out
}

/// Strip an optional trailing conflict suffix ` (\d+)` ONLY when it immediately follows `']'`
/// (such as `UP - Title [BV17x411w7KC] (2)`). Returns the end byte index right after `']'`.
fn strip_trailing_bracket_conflict_suffix(trimmed_stem: &str) -> usize {
    let bytes = trimmed_stem.as_bytes();
    if !bytes.ends_with(b")") {
        return trimmed_stem.len();
    }
    let mut j = bytes.len() - 1;
    let digit_end = j;
    while j > 0 && bytes[j - 1].is_ascii_digit() {
        j -= 1;
    }
    let digit_len = digit_end - j;
    if digit_len == 0 || digit_len > 4 || bytes[j] == b'0' {
        return trimmed_stem.len();
    }
    if j >= 3 && bytes[j - 1] == b'(' && bytes[j - 2] == b' ' && bytes[j - 3] == b']' {
        j - 2
    } else {
        trimmed_stem.len()
    }
}

/// Strip an optional trailing conflict suffix ` (N)` (`N >= 2`) when it immediately follows a
/// tight legacy `({k})` page marker on a legacy `{aid}-...` filename (such as
/// `170001-Demo(1) (2)` generated by `naming::build_media_path_with_suffix(Legacy, ...)`).
fn strip_trailing_legacy_page_conflict_suffix(trimmed_stem: &str) -> usize {
    let bytes = trimmed_stem.as_bytes();
    if !bytes.ends_with(b")") || extract_aid_prefix_strict(trimmed_stem).is_none() {
        return trimmed_stem.len();
    }
    let mut j = bytes.len() - 1;
    let digit_end = j;
    while j > 0 && bytes[j - 1].is_ascii_digit() {
        j -= 1;
    }
    let digit_len = digit_end - j;
    if digit_len == 0 || digit_len > 4 || bytes[j] == b'0' {
        return trimmed_stem.len();
    }
    let Ok(suffix_n) = trimmed_stem[j..digit_end].parse::<u32>() else {
        return trimmed_stem.len();
    };
    if suffix_n < 2 {
        return trimmed_stem.len();
    }
    if j < 5 || bytes[j - 1] != b'(' || bytes[j - 2] != b' ' || bytes[j - 3] != b')' {
        return trimmed_stem.len();
    }
    // Verify `bytes[..j - 2]` ends with a tight non-zero legacy `({k})` marker (`!preceded_by_space`).
    let mut k = j - 3;
    let k_digit_end = k;
    while k > 0 && bytes[k - 1].is_ascii_digit() {
        k -= 1;
    }
    let k_digit_len = k_digit_end - k;
    if !(1..=5).contains(&k_digit_len) || bytes[k] == b'0' {
        return trimmed_stem.len();
    }
    if k >= 2 && bytes[k - 1] == b'(' && bytes[k - 2] != b' ' {
        j - 2
    } else {
        trimmed_stem.len()
    }
}

fn extract_aid_prefix_strict(stem: &str) -> Option<(i64, AidPrefixRisk)> {
    let bytes = stem.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || bytes[0] == b'0' {
        return None;
    }
    if i < bytes.len() && bytes[i] != b'-' {
        return None;
    }
    let aid = stem[..i].parse::<i64>().ok()?;
    if aid <= 0 || aid_to_bvid(aid).is_none() {
        return None;
    }

    // Check strict YYYY-MM-DD prefix (`2024-05-01-...`)
    let is_yyyy_mm_dd = i == 4
        && (1990..=2099).contains(&aid)
        && bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[5].is_ascii_digit()
        && bytes[6].is_ascii_digit()
        && bytes[7] == b'-'
        && bytes[8].is_ascii_digit()
        && bytes[9].is_ascii_digit()
        && (bytes.len() == 10 || !bytes[10].is_ascii_digit())
        && stem[5..7]
            .parse::<u32>()
            .is_ok_and(|m| (1..=12).contains(&m))
        && stem[8..10]
            .parse::<u32>()
            .is_ok_and(|d| (1..=31).contains(&d));

    if is_yyyy_mm_dd {
        return Some((aid, AidPrefixRisk::DateYyyyMmDd));
    }

    // Check YYYYMMDD- (`20260101-...`), YYYY- (`2024-...`), or small AID (`< 10_000`)
    let is_yyyymmdd = i == 8
        && (1990..=2099).contains(&(aid / 10_000))
        && (1..=12).contains(&((aid / 100) % 100))
        && (1..=31).contains(&(aid % 100));
    let is_year_dash = i == 4 && (1990..=2099).contains(&aid) && i < bytes.len();
    let is_small = aid < 10_000;

    let risk = if is_yyyymmdd || is_year_dash || is_small {
        AidPrefixRisk::DateOrSmall
    } else {
        AidPrefixRisk::Normal
    };
    Some((aid, risk))
}

fn parse_file_identity(stem: &str) -> FileIdentityTokens {
    let trimmed = stem.trim_end();
    let effective_end = strip_trailing_bracket_conflict_suffix(trimmed);
    let bytes = stem.as_bytes();

    let mut tokens = FileIdentityTokens {
        aid_prefix: extract_aid_prefix_strict(trimmed),
        core_stem_end: trimmed.len(),
        ..Default::default()
    };

    // 1. Scan exact-case validated BV1... tokens with non-alphanumeric boundaries.
    let mut i = 0usize;
    while i + 12 <= bytes.len() {
        if matches!(bytes[i], b'B' | b'b')
            && matches!(bytes[i + 1], b'V' | b'v')
            && bytes[i + 2] == b'1'
        {
            let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            let right_ok = i + 12 == bytes.len() || !bytes[i + 12].is_ascii_alphanumeric();
            if left_ok
                && right_ok
                && bytes[i..i + 12].is_ascii()
                && let Some(norm) = normalize_valid_bvid(&stem[i..i + 12])
            {
                let in_brackets =
                    i > 0 && bytes[i - 1] == b'[' && i + 12 < bytes.len() && bytes[i + 12] == b']';
                let in_parens =
                    i > 0 && bytes[i - 1] == b'(' && i + 12 < bytes.len() && bytes[i + 12] == b')';

                if in_brackets && i + 13 == effective_end {
                    tokens.trailing_bracket_bvid = Some(norm);
                    tokens.core_stem_end = stem[..i - 1].trim_end().len();
                } else if in_brackets || in_parens {
                    if !tokens.delimited_bvids.contains(&norm) {
                        tokens.delimited_bvids.push(norm);
                    }
                } else if !tokens.bare_bvids.contains(&norm) {
                    tokens.bare_bvids.push(norm);
                }
                i += 12;
                continue;
            }
        }
        i += 1;
    }

    // 2. Scan explicit `av{aid}` tokens with non-alphanumeric boundaries (no leading zero).
    let mut j = 0usize;
    while j + 3 <= bytes.len() {
        if matches!(bytes[j], b'a' | b'A')
            && matches!(bytes[j + 1], b'v' | b'V')
            && bytes[j + 2].is_ascii_digit()
            && bytes[j + 2] != b'0'
        {
            let left_ok = j == 0 || !bytes[j - 1].is_ascii_alphanumeric();
            if left_ok {
                let mut k = j + 2;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                let right_ok = k == bytes.len() || !bytes[k].is_ascii_alphanumeric();
                if right_ok
                    && let Ok(aid) = stem[j + 2..k].parse::<i64>()
                    && aid > 0
                    && aid_to_bvid(aid).is_some()
                {
                    let in_brackets =
                        j > 0 && bytes[j - 1] == b'[' && k < bytes.len() && bytes[k] == b']';
                    if in_brackets
                        && k + 1 == effective_end
                        && tokens.trailing_bracket_bvid.is_none()
                    {
                        tokens.trailing_bracket_aid = Some(aid);
                        tokens.core_stem_end = stem[..j - 1].trim_end().len();
                    } else if in_brackets {
                        if !tokens.bracket_aids.contains(&aid) {
                            tokens.bracket_aids.push(aid);
                        }
                    } else if !tokens.bare_aids.contains(&aid) {
                        tokens.bare_aids.push(aid);
                    }
                    j = k;
                    continue;
                }
            }
        }
        j += 1;
    }

    if tokens.trailing_bracket_bvid.is_none() && tokens.trailing_bracket_aid.is_none() {
        tokens.core_stem_end = strip_trailing_legacy_page_conflict_suffix(trimmed);
    }

    tokens
}

/// Normalize a path relative to `output_dir` using POSIX `/` separators on all platforms.
/// Absolute paths outside `output_dir` are preserved verbatim.
pub(crate) fn relative_local_path(output_dir: &Path, full_path: &Path) -> String {
    match full_path.strip_prefix(output_dir) {
        Ok(rel) => rel
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => full_path.to_string_lossy().into_owned(),
    }
}

fn make_relocated(
    page: &media_page::Model,
    output_dir: &Path,
    new_full_path: &Path,
    confidence: MatchConfidence,
) -> RelocatedPage {
    let (size, inode) = std::fs::metadata(new_full_path)
        .map(|m| {
            let (sz, ino) = metadata_size_and_inode(&m);
            (
                i64::try_from(sz).ok(),
                ino.and_then(|v| i64::try_from(v).ok()),
            )
        })
        .unwrap_or((page.file_size, page.file_inode));
    RelocatedPage {
        media_id: page.media_id,
        cid: page.cid,
        page: page.page,
        old_local_path: page.local_path.clone(),
        new_local_path: relative_local_path(output_dir, new_full_path),
        new_full_path: new_full_path.to_path_buf(),
        file_size: size,
        file_inode: inode,
        confidence,
    }
}

fn sanitize_legacy_component(raw: &str) -> String {
    let opts = sanitize_filename::Options {
        windows: true,
        truncate: false,
        replacement: "_",
    };
    sanitize_filename::sanitize_with_options(raw.trim(), opts)
        .trim()
        .trim_end_matches(['.', ' '])
        .to_string()
}

fn sanitized_variants(raw: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(2);
    let v2 = sanitize_component_v2(raw);
    if !v2.is_empty() {
        out.push(v2);
    }
    let leg = sanitize_legacy_component(raw);
    if !leg.is_empty() && !out.iter().any(|s| s == &leg) {
        out.push(leg);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PageMarkerKind {
    CanonicalP,
    CanonicalLegacyParen,
    DelimitedP,
    LooseParen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageMarkerSpan {
    num: i32,
    kind: PageMarkerKind,
    start_byte: usize,
    end_byte: usize,
    digits_start: usize,
    digits_end: usize,
    preceded_by_space: bool,
    part_start_byte: Option<usize>,
    in_masked_region: bool,
}

fn is_ascii_p_left_delim(b: u8) -> bool {
    matches!(b, b' ' | b'-' | b'_' | b'[' | b'(' | b'.')
}

fn is_ascii_p_right_delim(b: u8) -> bool {
    matches!(b, b' ' | b'-' | b'_' | b']' | b')' | b'.')
}

fn find_longest_common_prefix_len(a: &str, b: &str) -> usize {
    let mut last = 0usize;
    for ((ia, ca), (_, cb)) in a.char_indices().zip(b.char_indices()) {
        if ca != cb {
            break;
        }
        last = ia + ca.len_utf8();
    }
    last
}

/// Compute byte ranges inside `core_stem` belonging to `up_name` and `media_title` so `P{k}` / `({k})`
/// tokens inside creator names (e.g. `"P2"`, `"Studio - P2"`) or video titles (e.g. `"P5 评测"`,
/// `"Clip (2)"`) are masked with **inclusive bounds** (`span.start >= r.start && span.end <= r.end`).
fn compute_masked_ranges(
    core_stem: &str,
    media_title: &str,
    up_name: Option<&str>,
) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut earliest_title_start: Option<usize> = None;

    let title_variants = sanitized_variants(media_title);
    let mut up_variants: Vec<String> = Vec::new();
    if let Some(up) = up_name {
        for v in sanitized_variants(up) {
            let guarded = guard_path_component(&v);
            if !up_variants.contains(&v) {
                up_variants.push(v);
            }
            if !guarded.is_empty() && !up_variants.contains(&guarded) {
                up_variants.push(guarded);
            }
        }
    }

    // 1. Mask UP name prefix at start of `core_stem` (exact or truncated up to MAX_UP_NAME_BYTES).
    for uv in &up_variants {
        if let Some(rest) = core_stem.strip_prefix(uv.as_str())
            && (rest.is_empty() || rest.starts_with(" - "))
        {
            ranges.push((0, uv.len()));
            continue;
        }
        // Truncated UP name before `" - "`
        if let Some(sep_pos) = core_stem.find(" - ") {
            let prefix = &core_stem[..sep_pos];
            if prefix.chars().count() >= 4 && uv.starts_with(prefix) {
                ranges.push((0, sep_pos));
            }
        }
    }

    // 2. Mask `media_title` (full or truncated prefix at structural positions).
    let aid_prefix_end = extract_aid_prefix_strict(core_stem).and_then(|(aid, _)| {
        let pfx = format!("{aid}-");
        core_stem.starts_with(&pfx).then_some(pfx.len())
    });

    for tv in &title_variants {
        let mut matched_full = false;
        let mut search_from = 0usize;
        while let Some(rel) = core_stem[search_from..].find(tv.as_str()) {
            let start = search_from + rel;
            let end = start + tv.len();
            // Avoid accidentally matching a 1-char title inside an unrelated ASCII word/marker.
            let boundary_ok = if tv.len() <= 2 && tv.is_ascii() {
                (start == 0 || Some(start) == aid_prefix_end || core_stem[..start].ends_with(" - "))
                    && (end == core_stem.len()
                        || core_stem[end..].starts_with(" - ")
                        || core_stem[end..].starts_with('('))
            } else {
                true
            };
            if boundary_ok {
                matched_full = true;
                ranges.push((start, end));
                earliest_title_start = Some(match earliest_title_start {
                    Some(prev) => prev.min(start),
                    None => start,
                });
            }
            search_from = start + tv.chars().next().map_or(1, char::len_utf8);
            if search_from >= core_stem.len() {
                break;
            }
        }

        // Guarded title at start of stem (e.g. `_P5 评测` or `_-50℃` when `guard_path_component` added `_`)
        let guarded_tv = guard_path_component(tv);
        if !matched_full && guarded_tv != *tv && core_stem.starts_with(&guarded_tv) {
            let end = guarded_tv.len();
            matched_full = true;
            ranges.push((0, end));
            earliest_title_start = Some(0);
        }

        // Truncated long title at expected structural starts: `0`, `{aid}-`, or right after `" - "`.
        if !matched_full && tv.chars().count() >= 6 {
            let mut candidate_starts = vec![0usize];
            if let Some(a_end) = aid_prefix_end {
                candidate_starts.push(a_end);
            }
            let mut sep_from = 0usize;
            while let Some(rel) = core_stem[sep_from..].find(" - ") {
                let ts = sep_from + rel + 3;
                if ts < core_stem.len() {
                    candidate_starts.push(ts);
                }
                sep_from = ts;
            }
            for ts in candidate_starts {
                if ts >= core_stem.len() {
                    continue;
                }
                let lcp = find_longest_common_prefix_len(&core_stem[ts..], tv);
                if lcp > 0 && core_stem[ts..ts + lcp].chars().count() >= 6 {
                    ranges.push((ts, ts + lcp));
                    earliest_title_start = Some(match earliest_title_start {
                        Some(prev) => prev.min(ts),
                        None => ts,
                    });
                    break;
                }
            }
        }
    }

    // 3. Structural UP prefix masking (`#9` item 4): if `media_title` matched after `" - "`
    //    (e.g. `Studio - P2 - Vlog`), everything before `" - {title}"` is the UP segment!
    if let Some(ts) = earliest_title_start
        && core_stem[..ts].ends_with(" - ")
    {
        ranges.push((0, ts - 3));
    }

    ranges
}

fn is_in_masked_ranges(start: usize, end: usize, ranges: &[(usize, usize)]) -> bool {
    ranges
        .iter()
        .any(|&(r_start, r_end)| start >= r_start && end <= r_end)
}

fn parse_all_page_markers(
    core_stem: &str,
    masked_ranges: &[(usize, usize)],
) -> Vec<PageMarkerSpan> {
    let bytes = core_stem.as_bytes();
    let mut spans = Vec::new();

    // 1. Scan P-markers (`P01`, `P001`, `P1`, `[P01]`, `(P01)`, `_P01_`, etc.) with strict ASCII
    //    delimiter boundaries so `1080P`, `720p60`, `MP4`, `P2P`, `P5R`, `华为P60评测`, `Part 2`
    //    are NEVER matched.
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], b'P' | b'p') {
            // `)-P{k}` is always the `-{part}` portion of a legacy `({x})-{part}` filename,
            // never a `P`-style page marker.
            let preceded_by_paren_dash = i >= 2 && bytes[i - 2] == b')' && bytes[i - 1] == b'-';
            let left_ok =
                !preceded_by_paren_dash && (i == 0 || is_ascii_p_left_delim(bytes[i - 1]));
            if left_ok && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
                let d_start = i + 1;
                let mut d_end = d_start;
                while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
                    d_end += 1;
                }
                let digit_len = d_end - d_start;
                let right_ok = d_end == bytes.len() || is_ascii_p_right_delim(bytes[d_end]);
                if (1..=5).contains(&digit_len)
                    && right_ok
                    && let Ok(num) = core_stem[d_start..d_end].parse::<i32>()
                    && num > 0
                {
                    let bracketed = i > 0
                        && bytes[i - 1] == b'['
                        && d_end < bytes.len()
                        && bytes[d_end] == b']';
                    let paren_wrapped = i > 0
                        && bytes[i - 1] == b'('
                        && d_end < bytes.len()
                        && bytes[d_end] == b')';

                    // Reject mismatched brackets like `[P01 foo]` or `(P01 foo)`.
                    let mismatched_open = (i > 0 && bytes[i - 1] == b'[' && !bracketed)
                        || (i > 0 && bytes[i - 1] == b'(' && !paren_wrapped);
                    if !mismatched_open {
                        let (span_start, span_end) = if bracketed || paren_wrapped {
                            (i - 1, d_end + 1)
                        } else {
                            (i, d_end)
                        };
                        let in_masked = is_in_masked_ranges(span_start, span_end, masked_ranges);

                        let preceded_by_dash_sep = core_stem[..span_start].ends_with(" - ");
                        let at_start = span_start == 0;
                        let at_end = span_end == bytes.len();
                        let right_is_space_or_dash =
                            !at_end && matches!(bytes[span_end], b' ' | b'-');

                        let is_canonical_p = !in_masked
                            && bytes[i] == b'P'
                            && (preceded_by_dash_sep
                                || at_start
                                || ((bracketed || paren_wrapped) && at_end))
                            && (at_end || right_is_space_or_dash);

                        let part_start_byte = if at_end {
                            None
                        } else if core_stem[span_end..].starts_with(" - ") {
                            Some(span_end + 3)
                        } else if matches!(bytes[span_end], b' ' | b'-' | b'_') {
                            Some(span_end + 1)
                        } else {
                            None
                        };

                        spans.push(PageMarkerSpan {
                            num,
                            kind: if is_canonical_p {
                                PageMarkerKind::CanonicalP
                            } else {
                                PageMarkerKind::DelimitedP
                            },
                            start_byte: span_start,
                            end_byte: span_end,
                            digits_start: d_start,
                            digits_end: d_end,
                            preceded_by_space: span_start > 0 && bytes[span_start - 1] == b' ',
                            part_start_byte,
                            in_masked_region: in_masked,
                        });
                        i = span_end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    // 2. Scan legacy `({k})` markers (never leading zero, 1..=5 digits, > 0).
    let mut j = 0usize;
    while j < bytes.len() {
        if bytes[j] == b'(' {
            let d_start = j + 1;
            let mut d_end = d_start;
            while d_end < bytes.len() && bytes[d_end].is_ascii_digit() {
                d_end += 1;
            }
            let digit_len = d_end - d_start;
            if (1..=5).contains(&digit_len)
                && d_end < bytes.len()
                && bytes[d_end] == b')'
                && bytes[d_start] != b'0'
                && let Ok(num) = core_stem[d_start..d_end].parse::<i32>()
                && num > 0
            {
                let span_start = j;
                let span_end = d_end + 1;
                let in_masked = is_in_masked_ranges(span_start, span_end, masked_ranges);
                let preceded_by_space = span_start > 0 && bytes[span_start - 1] == b' ';
                let followed_by_dash = bytes.get(span_end) == Some(&b'-');
                let at_end = span_end == bytes.len();

                let is_canonical_legacy =
                    !in_masked && (followed_by_dash || (at_end && !preceded_by_space));
                let part_start_byte = followed_by_dash.then_some(span_end + 1);

                spans.push(PageMarkerSpan {
                    num,
                    kind: if is_canonical_legacy {
                        PageMarkerKind::CanonicalLegacyParen
                    } else {
                        PageMarkerKind::LooseParen
                    },
                    start_byte: span_start,
                    end_byte: span_end,
                    digits_start: d_start,
                    digits_end: d_end,
                    preceded_by_space,
                    part_start_byte,
                    in_masked_region: in_masked,
                });
                j = span_end;
                continue;
            }
        }
        j += 1;
    }

    spans.sort_by_key(|s| (s.start_byte, s.end_byte));
    spans
}

fn pick_winning_canonical_span<'a>(
    canonical_spans: &[&'a PageMarkerSpan],
    is_legacy_style: bool,
    prefer_dash_only: bool,
) -> Option<&'a PageMarkerSpan> {
    if canonical_spans.is_empty() {
        return None;
    }

    let p_spans: Vec<&PageMarkerSpan> = canonical_spans
        .iter()
        .copied()
        .filter(|s| s.kind == PageMarkerKind::CanonicalP)
        .collect();
    let leg_spans: Vec<&PageMarkerSpan> = canonical_spans
        .iter()
        .copied()
        .filter(|s| s.kind == PageMarkerKind::CanonicalLegacyParen)
        .collect();

    let preferred = if !p_spans.is_empty() && !leg_spans.is_empty() {
        if is_legacy_style {
            &leg_spans
        } else {
            &p_spans
        }
    } else if !p_spans.is_empty() {
        &p_spans
    } else {
        &leg_spans
    };

    if preferred[0].kind == PageMarkerKind::CanonicalLegacyParen {
        let dash_spans: Vec<&PageMarkerSpan> = preferred
            .iter()
            .copied()
            .filter(|s| s.part_start_byte.is_some())
            .collect();
        if !dash_spans.is_empty() {
            return dash_spans
                .iter()
                .rev()
                .find(|s| !s.preceded_by_space)
                .copied()
                .or_else(|| Some(dash_spans[0]));
        }
        if prefer_dash_only {
            // Trailing tight `({k})` when no `({k})-` exists
            return preferred
                .iter()
                .rev()
                .find(|s| !s.preceded_by_space)
                .copied();
        }
        return preferred
            .iter()
            .rev()
            .find(|s| !s.preceded_by_space)
            .copied()
            .or_else(|| preferred.last().copied());
    }

    // Readable/by-up `CanonicalP`: rightmost canonical marker wins.
    preferred.last().copied()
}

/// Extract a canonical page marker from `path` without knowing a target page number in advance.
/// Supports both legacy `({page})[-{part}]` and readable/by-up ` - P{page_pad}[ {part}] [BV...]`
/// formats while masking creator names and video titles.
pub fn extract_canonical_page_marker(
    path: &Path,
    media_title: &str,
    up_name: Option<&str>,
) -> Option<ExtractedPageMarker> {
    let stem = path.file_stem()?.to_str()?;
    let ident = parse_file_identity(stem);
    let core_stem = stem[..ident.core_stem_end.min(stem.len())].trim_end();
    let is_legacy_style = ident.aid_prefix.is_some() && ident.trailing_bracket_bvid.is_none();

    let masked = compute_masked_ranges(core_stem, media_title, up_name);
    let spans = parse_all_page_markers(core_stem, &masked);
    let canonical: Vec<&PageMarkerSpan> = spans
        .iter()
        .filter(|s| {
            matches!(
                s.kind,
                PageMarkerKind::CanonicalP | PageMarkerKind::CanonicalLegacyParen
            )
        })
        .collect();

    pick_winning_canonical_span(&canonical, is_legacy_style, false).map(|s| ExtractedPageMarker {
        page: s.num,
        is_canonical: true,
        part_start: s.part_start_byte,
    })
}

/// Extract `(page, part)` from a canonical page marker on `path`, stripping trailing `[BV...]` /
/// `[av...]` / ` (N)` conflict suffix from the returned part text.
pub fn extract_canonical_page_and_part(
    path: &Path,
    media_title: &str,
    up_name: Option<&str>,
) -> Option<(i32, String)> {
    let stem = path.file_stem()?.to_str()?;
    let ident = parse_file_identity(stem);
    let core_stem = stem[..ident.core_stem_end.min(stem.len())].trim_end();
    let marker = extract_canonical_page_marker(path, media_title, up_name)?;
    let part = marker
        .part_start
        .and_then(|start| core_stem.get(start..))
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    Some((marker.page, part))
}

/// Evaluate how well `path`'s filename matches `(page_num, part)` for a video with
/// `(media_title, up_name)`, returning a 5-valued [`PageMatchResult`] with strict contradiction
/// propagation (no unbounded substring fallback).
pub fn evaluate_page_marker(
    path: &Path,
    page_num: i32,
    part: &str,
    media_title: &str,
    up_name: Option<&str>,
    is_multipage: bool,
) -> PageMatchResult {
    if page_num <= 0 {
        return PageMatchResult::Contradiction(0);
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return PageMatchResult::NoMarker;
    };
    let ident = parse_file_identity(stem);
    evaluate_page_marker_parsed(
        stem,
        &ident,
        page_num,
        part,
        media_title,
        up_name,
        is_multipage,
    )
}

fn evaluate_page_marker_parsed(
    stem: &str,
    ident: &FileIdentityTokens,
    page_num: i32,
    part: &str,
    media_title: &str,
    up_name: Option<&str>,
    is_multipage: bool,
) -> PageMatchResult {
    if page_num <= 0 {
        return PageMatchResult::Contradiction(0);
    }
    let core_stem = stem[..ident.core_stem_end.min(stem.len())].trim_end();
    let is_legacy_style = ident.aid_prefix.is_some() && ident.trailing_bracket_bvid.is_none();

    let masked = compute_masked_ranges(core_stem, media_title, up_name);
    let spans = parse_all_page_markers(core_stem, &masked);

    let canonical: Vec<&PageMarkerSpan> = spans
        .iter()
        .filter(|s| {
            matches!(
                s.kind,
                PageMarkerKind::CanonicalP | PageMarkerKind::CanonicalLegacyParen
            )
        })
        .collect();

    let part_variants = sanitized_variants(part);
    let clean_title_v2 = sanitize_component_v2(media_title);
    let clean_part_v2 = sanitize_component_v2(part);

    // Step 1a: Part-corroborated canonical span (exact match, then truncated prefix match).
    if !part_variants.is_empty() {
        let with_part: Vec<&PageMarkerSpan> = canonical
            .iter()
            .copied()
            .filter(|s| s.part_start_byte.is_some())
            .collect();

        if let Some(exact) = with_part.iter().rev().find(|s| {
            let suffix = core_stem[s.part_start_byte.unwrap()..].trim();
            part_variants.iter().any(|pv| suffix == pv)
        }) {
            return if exact.num == page_num {
                PageMatchResult::StrongMatch
            } else {
                PageMatchResult::Contradiction(exact.num)
            };
        }

        if let Some(prefix) = with_part.iter().rev().find(|s| {
            let suffix = core_stem[s.part_start_byte.unwrap()..].trim();
            !suffix.is_empty() && part_variants.iter().any(|pv| pv.starts_with(suffix))
        }) {
            return if prefix.num == page_num {
                PageMatchResult::StrongMatch
            } else {
                PageMatchResult::Contradiction(prefix.num)
            };
        }
    }

    // Step 1b: Canonical end-of-core-stem marker with empty or redundant part (e.g. `UP - T - P01 [BV...]`).
    if let Some(winner) =
        pick_winning_canonical_span(&canonical, is_legacy_style, !part_variants.is_empty())
    {
        if winner.part_start_byte.is_none() {
            let digits_str = &core_stem[winner.digits_start..winner.digits_end];
            let pad_default = format_page_pad(2, i64::from(winner.num));
            let redundant = clean_part_v2.is_empty()
                || is_redundant_part(
                    &clean_part_v2,
                    &clean_title_v2,
                    i64::from(winner.num),
                    digits_str,
                )
                || is_redundant_part(
                    &clean_part_v2,
                    &clean_title_v2,
                    i64::from(winner.num),
                    &pad_default,
                );
            if winner.num == page_num {
                return if redundant {
                    PageMatchResult::StrongMatch
                } else {
                    PageMatchResult::CanonicalMatch
                };
            }
            return PageMatchResult::Contradiction(winner.num);
        }

        // Step 2: Canonical structural marker (edited/mismatched part text).
        return if winner.num == page_num {
            PageMatchResult::CanonicalMatch
        } else {
            PageMatchResult::Contradiction(winner.num)
        };
    }

    // Step 3: No canonical marker — inspect unmasked DelimitedP, then unmasked LooseParen.
    let delimited_p: Vec<&PageMarkerSpan> = spans
        .iter()
        .filter(|s| !s.in_masked_region && s.kind == PageMarkerKind::DelimitedP)
        .collect();
    if !delimited_p.is_empty() {
        let distinct_nums: BTreeSet<i32> = delimited_p.iter().map(|s| s.num).collect();
        if distinct_nums.len() == 1 {
            let only = *distinct_nums.iter().next().unwrap();
            if only == page_num {
                return PageMatchResult::WeakMatch;
            }
            if is_multipage {
                return PageMatchResult::Contradiction(only);
            }
            return PageMatchResult::NoMarker;
        }
        return PageMatchResult::NoMarker;
    }

    let loose_paren: Vec<&PageMarkerSpan> = spans
        .iter()
        .filter(|s| !s.in_masked_region && s.kind == PageMarkerKind::LooseParen)
        .collect();
    if !loose_paren.is_empty() {
        let distinct_nums: BTreeSet<i32> = loose_paren.iter().map(|s| s.num).collect();
        if distinct_nums.len() == 1 {
            let only = *distinct_nums.iter().next().unwrap();
            if only == page_num {
                return PageMatchResult::WeakMatch;
            }
        }
    }

    PageMatchResult::NoMarker
}

/// Check whether a `DateYyyyMmDd` or `DateOrSmall` AID prefix has filename/size corroboration
/// (when false, callers may still fall back to container tag verification).
fn aid_prefix_corroborated(
    entry: &DiskEntry,
    risk: AidPrefixRisk,
    media_title: &str,
    old_local_path: Option<&str>,
    recorded_file_size: Option<i64>,
) -> bool {
    match risk {
        AidPrefixRisk::Normal => true,
        AidPrefixRisk::DateYyyyMmDd => {
            // Require sanitized media title to start with `MM-DD` (matching bytes 5..10 of `YYYY-MM-DD`).
            if entry.stem.len() < 10 {
                return false;
            }
            let mm_dd = &entry.stem[5..10];
            sanitized_variants(media_title)
                .iter()
                .any(|tv| tv.starts_with(mm_dd))
        }
        AidPrefixRisk::DateOrSmall => {
            if recorded_file_size.is_some_and(|sz| sz > 0 && sz as u64 == entry.size) {
                return true;
            }
            if let Some(old_raw) = old_local_path
                && let Some(old_name) = old_raw.rsplit(['/', '\\']).next()
                && entry
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|cur| cur == old_name)
            {
                return true;
            }
            let core = entry.core_stem();
            let after_dash = match core.split_once('-') {
                Some((_, rest)) => rest.trim(),
                None => "",
            };
            let variants = sanitized_variants(media_title);
            if variants.is_empty() {
                return after_dash.is_empty();
            }
            if after_dash.is_empty() {
                return false;
            }
            variants.iter().any(|tv| {
                after_dash.starts_with(tv.as_str())
                    || (after_dash.chars().count() >= 4 && tv.starts_with(after_dash))
                    || find_longest_common_prefix_len(after_dash, tv) >= tv.len().min(6)
            })
        }
    }
}

fn filename_contains_title(entry: &DiskEntry, media_title: &str) -> bool {
    let core = entry.core_stem();
    sanitized_variants(media_title)
        .iter()
        .any(|tv| tv.chars().count() >= 2 && core.contains(tv.as_str()))
}

fn parent_dir_matches(output_dir: &Path, old_local_path: Option<&str>, entry_path: &Path) -> bool {
    let Some(old_raw) = old_local_path else {
        return false;
    };
    let Some(old_full) = try_resolve_recorded_path(output_dir, old_raw) else {
        return false;
    };
    match (old_full.parent(), entry_path.parent()) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

fn ext_matches_recorded(old_local_path: Option<&str>, entry: &DiskEntry) -> bool {
    let Some(old_raw) = old_local_path else {
        return false;
    };
    Path::new(old_raw)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case(&entry.ext_lower))
}

fn expected_media_class_for_page(page: &media_page::Model) -> Option<MediaClass> {
    let raw = page.local_path.as_deref()?;
    let cls = classify_media_extension(Path::new(raw));
    match cls {
        MediaClass::Video | MediaClass::Audio => Some(cls),
        // Tracked page with unknown/missing extension accepts any valid media class (`Video | Audio`).
        MediaClass::NonMedia => None,
    }
}

fn media_class_compatible(expected: Option<MediaClass>, actual: MediaClass) -> bool {
    if actual == MediaClass::NonMedia {
        return false;
    }
    match expected {
        Some(exp) => exp == actual,
        None => true,
    }
}

struct PendingCheck<'a> {
    media: &'a media::Model,
    page: &'a media_page::Model,
    up_name: Option<String>,
    target_bvids: Vec<String>,
    is_multipage: bool,
    expected_class: Option<MediaClass>,
    /// Deferred ambiguity when a markerless file was seen for P1 on a multi-page media without
    /// container tag or single-page `old_local_path` provenance.
    deferred_markerless_candidates: Vec<String>,
}

#[derive(Default)]
struct ReconcileScratch {
    claimed: HashSet<PathBuf>,
    global_verified_paths: HashMap<(i64, i64), PathBuf>,
    /// Completed pages whose intact Layer 1 canonical on-disk path is shared by >= 2 completed
    /// pages in SQLite (`(media_id, cid) -> display relative path`).
    duplicate_layer1_pages: HashMap<(i64, i64), String>,
    canon_cache: HashMap<PathBuf, PathBuf>,
    tag_cache: HashMap<PathBuf, Option<(i64, i64)>>,
    tag_probes_performed: usize,
}

impl ReconcileScratch {
    fn path_key(&mut self, path: &Path) -> PathBuf {
        if let Some(cached) = self.canon_cache.get(path) {
            return cached.clone();
        }
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.canon_cache.insert(path.to_path_buf(), canon.clone());
        canon
    }

    fn is_claimed(&mut self, path: &Path) -> bool {
        let key = self.path_key(path);
        self.claimed.contains(&key)
    }

    fn claim(&mut self, path: &Path) {
        let key = self.path_key(path);
        self.claimed.insert(key);
    }

    /// Hard veto (F11): returns `true` when `tag_cache` already holds a verified `(aid, cid)` tag
    /// proving `path` belongs to a different `(media_id, cid)`.
    fn has_contradicting_cached_tag(&mut self, path: &Path, media_id: i64, cid: i64) -> bool {
        let key = self.path_key(path);
        matches!(
            self.tag_cache.get(&key),
            Some(Some((tag_aid, tag_cid))) if *tag_aid != media_id || *tag_cid != cid
        )
    }

    /// Hard veto for 0-page legacy medias: returns `true` when `tag_cache` proves `path` belongs
    /// to a different `media_id`.
    fn has_contradicting_cached_media_tag(&mut self, path: &Path, media_id: i64) -> bool {
        let key = self.path_key(path);
        matches!(
            self.tag_cache.get(&key),
            Some(Some((tag_aid, _))) if *tag_aid != media_id
        )
    }

    async fn probe_tag(&mut self, muxer: &dyn Muxer, path: &Path) -> Option<(i64, i64)> {
        let key = self.path_key(path);
        if let Some(&cached) = self.tag_cache.get(&key) {
            return cached;
        }
        let raw_tag = muxer.read_comment_tag(path).await.ok().flatten();
        let parsed = raw_tag.as_deref().and_then(parse_comment_tag);
        self.tag_cache.insert(key, parsed);
        self.tag_probes_performed += 1;
        parsed
    }
}

/// Pre-Pass Global Layer 1 Ownership Lock: inspect every intact `local_path` across ALL `Completed`
/// `media_page` rows in SQLite (active, inactive, and partial medias) so scoped reconciliation can
/// never steal an intact file owned by another media AND duplicate canonical ownership (`>= 2`
/// pages sharing the same file on disk) is detected and quarantined even under `layer1_only`.
async fn preseed_global_layer1_claims(
    db: &Db,
    output_dir: &Path,
    scratch: &mut ReconcileScratch,
) -> Result<()> {
    let all_completed = db.all_completed_pages().await?;
    let mut owners_by_canon: HashMap<PathBuf, Vec<(i64, i64, PathBuf)>> = HashMap::new();

    for page in all_completed {
        let Some(raw) = page.local_path.as_deref() else {
            continue;
        };
        let Some(candidate) = try_resolve_recorded_path(output_dir, raw) else {
            continue;
        };
        if std::fs::metadata(&candidate)
            .ok()
            .is_some_and(|m| m.is_file() && m.len() > 0)
        {
            let canon = scratch.path_key(&candidate);
            scratch.claimed.insert(canon.clone());
            owners_by_canon
                .entry(canon)
                .or_default()
                .push((page.media_id, page.cid, candidate));
        }
    }

    for (_canon, owners) in owners_by_canon {
        if owners.len() == 1 {
            let (media_id, cid, candidate) = owners.into_iter().next().unwrap();
            scratch
                .global_verified_paths
                .insert((media_id, cid), candidate);
        } else {
            // Quarantine: `canon` is already in `scratch.claimed`, and none of the sharing pages
            // may verify as uniquely owning it.
            for (media_id, cid, candidate) in owners {
                let rel = relative_local_path(output_dir, &candidate);
                scratch.duplicate_layer1_pages.insert((media_id, cid), rel);
            }
        }
    }
    Ok(())
}

/// Intra-tier tie-breaking score tuple (strictly ordered; higher is better).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct EdgeScore {
    tag_confirmed: bool,
    page_rank: u8,
    exact_file_size: bool,
    same_parent_dir: bool,
    exact_ext_match: bool,
    title_in_stem: bool,
    primary_bv_over_aid: bool,
}

#[derive(Debug, Clone, Copy)]
struct CandidateEdge {
    entry_idx: usize,
    score: EdgeScore,
    confidence: MatchConfidence,
}

fn page_match_rank(res: PageMatchResult) -> u8 {
    match res {
        PageMatchResult::StrongMatch => 4,
        PageMatchResult::CanonicalMatch => 3,
        PageMatchResult::NoMarker => 2,
        PageMatchResult::WeakMatch => 1,
        PageMatchResult::Contradiction(_) => 0,
    }
}

fn old_local_path_has_single_page_provenance(
    old_local_path: Option<&str>,
    media_title: &str,
    up_name: Option<&str>,
) -> bool {
    let Some(raw) = old_local_path else {
        return false;
    };
    extract_canonical_page_marker(Path::new(raw), media_title, up_name).is_none()
}

/// Resolve edges within a single confidence tier using bipartite (two-sided) conflict resolution
/// with lazy 1–2 file tag tie-breaking and explicit [`AmbiguousPage`] refusal on remaining ties.
#[allow(clippy::too_many_arguments)]
async fn commit_bipartite_tier<'a>(
    unresolved: Vec<PendingCheck<'a>>,
    mut per_page_edges: Vec<Vec<CandidateEdge>>,
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    output_dir: &Path,
    deep: bool,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) -> Vec<PendingCheck<'a>> {
    let n = unresolved.len();
    let mut resolved_state: Vec<Option<bool>> = vec![None; n]; // Some(true)=relocated, Some(false)=ambiguous

    loop {
        let mut made_progress = false;

        // Filter out already-claimed entries and cached contradicting tags, and pick each page's top-scoring set.
        let mut single_choice_by_entry: HashMap<usize, Vec<(usize, CandidateEdge)>> =
            HashMap::new();
        // Entries tied in `Ambiguous(MultipleMatchingFiles)` during this pass; quarantined right
        // after scanning all pages so peer ambiguous pages still record ambiguity while weaker
        // same-tier contenders and lower tiers (e.g. Tier 3b bare-AID) can never steal them (P2-9).
        let mut ambiguous_to_quarantine: Vec<usize> = Vec::new();

        for page_idx in 0..n {
            if resolved_state[page_idx].is_some() {
                continue;
            }
            let item_mid = unresolved[page_idx].page.media_id;
            let item_cid = unresolved[page_idx].page.cid;
            per_page_edges[page_idx].retain(|e| {
                let path = &disk_index.entries[e.entry_idx].path;
                !scratch.is_claimed(path)
                    && !scratch.has_contradicting_cached_tag(path, item_mid, item_cid)
            });
            if per_page_edges[page_idx].is_empty() {
                continue;
            }

            let max_score = per_page_edges[page_idx]
                .iter()
                .map(|e| e.score)
                .max()
                .unwrap();
            let mut top: Vec<CandidateEdge> = per_page_edges[page_idx]
                .iter()
                .copied()
                .filter(|e| e.score == max_score)
                .collect();

            // 1-to-Many tie: lazy tag probe on up to 8 tied candidates (or ALL when `deep == true`)
            // before refusing. Never declare a unique winner while unprobed tied candidates remain.
            if top.len() > 1 {
                let item = &unresolved[page_idx];
                let mut updated = Vec::new();
                let mut eliminated: HashSet<usize> = HashSet::new();
                let mut unprobed = Vec::new();
                for (idx, mut edge) in top.into_iter().enumerate() {
                    if !deep && idx >= 8 {
                        unprobed.push(edge);
                        continue;
                    }
                    let path = &disk_index.entries[edge.entry_idx].path;
                    match scratch.probe_tag(muxer, path).await {
                        Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                            edge.score.tag_confirmed = true;
                            edge.confidence = MatchConfidence::ContainerTag;
                            updated.push(edge);
                        }
                        Some(_) => {
                            // Proven contradicting tag -> eliminate only this probed candidate!
                            eliminated.insert(edge.entry_idx);
                        }
                        None => updated.push(edge),
                    }
                }
                if !eliminated.is_empty() {
                    per_page_edges[page_idx].retain(|e| !eliminated.contains(&e.entry_idx));
                }
                // P2-8: Only retry against lower-scoring edges when ALL tied candidates at
                // `max_score` were actually probed (`unprobed.is_empty()`). When capped probing
                // eliminated the first 8 while unprobed 9th+ ties remain, fall through below so
                // an unprobed leftover can NEVER become an unverified singleton winner!
                if updated.is_empty() && unprobed.is_empty() {
                    if !eliminated.is_empty() {
                        made_progress = true;
                    }
                    continue;
                }
                let mut all_surviving = updated;
                all_surviving.extend(unprobed.iter().copied());
                let new_max = all_surviving.iter().map(|e| e.score).max().unwrap();
                let new_top: Vec<CandidateEdge> = all_surviving
                    .into_iter()
                    .filter(|e| e.score == new_max)
                    .collect();
                if new_top.len() > 1 || !unprobed.is_empty() {
                    let mut seen_entries: HashSet<usize> = HashSet::new();
                    let mut candidates: Vec<String> = Vec::new();
                    for e in new_top.iter().chain(unprobed.iter()) {
                        if seen_entries.insert(e.entry_idx) {
                            candidates.push(relative_local_path(
                                output_dir,
                                &disk_index.entries[e.entry_idx].path,
                            ));
                            ambiguous_to_quarantine.push(e.entry_idx);
                        }
                    }
                    report.ambiguous_pages.push(AmbiguousPage {
                        media_id: item.page.media_id,
                        cid: item.page.cid,
                        page: item.page.page,
                        old_local_path: item.page.local_path.clone(),
                        candidates,
                        reason: AmbiguityReason::MultipleMatchingFiles,
                    });
                    resolved_state[page_idx] = Some(false);
                    made_progress = true;
                    continue;
                }
                top = new_top;
            }

            let chosen = top[0];
            single_choice_by_entry
                .entry(chosen.entry_idx)
                .or_default()
                .push((page_idx, chosen));
        }

        for entry_idx in ambiguous_to_quarantine {
            scratch.claim(&disk_index.entries[entry_idx].path);
        }

        // Resolve entry-level competitions deterministically in `entry_idx` order.
        let mut entry_keys: Vec<usize> = single_choice_by_entry.keys().copied().collect();
        entry_keys.sort_unstable();

        for entry_idx in entry_keys {
            let raw_contenders = single_choice_by_entry.remove(&entry_idx).unwrap();
            let entry_path = &disk_index.entries[entry_idx].path;
            if scratch.is_claimed(entry_path) {
                continue;
            }

            // Hard veto (F11): reject any contender contradicted by a tag cached earlier in this iteration.
            let mut contenders = Vec::with_capacity(raw_contenders.len());
            for (page_idx, edge) in raw_contenders {
                let item = &unresolved[page_idx];
                if scratch.has_contradicting_cached_tag(
                    entry_path,
                    item.page.media_id,
                    item.page.cid,
                ) {
                    per_page_edges[page_idx].retain(|e| e.entry_idx != entry_idx);
                    made_progress = true;
                } else {
                    contenders.push((page_idx, edge));
                }
            }
            if contenders.is_empty() {
                continue;
            }

            if contenders.len() == 1 {
                let (page_idx, edge) = contenders[0];
                let item = &unresolved[page_idx];
                scratch.claim(entry_path);
                report.relocated.push(make_relocated(
                    item.page,
                    output_dir,
                    entry_path,
                    edge.confidence,
                ));
                resolved_state[page_idx] = Some(true);
                made_progress = true;
                continue;
            }

            // Many-to-1 competition: probe tag on the contested file first!
            if let Some((tag_aid, tag_cid)) = scratch.probe_tag(muxer, entry_path).await {
                let mut surviving = Vec::new();
                for (page_idx, mut edge) in contenders {
                    let item = &unresolved[page_idx];
                    if item.page.media_id == tag_aid && item.page.cid == tag_cid {
                        edge.score.tag_confirmed = true;
                        edge.confidence = MatchConfidence::ContainerTag;
                        surviving.push((page_idx, edge));
                    } else {
                        // Proven wrong page for this file -> remove edge from this page.
                        per_page_edges[page_idx].retain(|e| e.entry_idx != entry_idx);
                    }
                }
                contenders = surviving;
                if contenders.is_empty() {
                    made_progress = true;
                    continue;
                }
            }

            let best_score = contenders.iter().map(|(_, e)| e.score).max().unwrap();
            let winners: Vec<(usize, CandidateEdge)> = contenders
                .into_iter()
                .filter(|(_, e)| e.score == best_score)
                .collect();

            if winners.len() == 1 {
                let (page_idx, edge) = winners[0];
                let item = &unresolved[page_idx];
                scratch.claim(entry_path);
                report.relocated.push(make_relocated(
                    item.page,
                    output_dir,
                    entry_path,
                    edge.confidence,
                ));
                resolved_state[page_idx] = Some(true);
                made_progress = true;
            } else {
                // Strictly tied pages competing for 1 file -> quarantine the contested file
                // immediately (F24) so weaker contenders or lower tiers can NEVER steal it,
                // and refuse to auto-link ANY of the tied winners!
                scratch.claim(entry_path);
                let rel = relative_local_path(output_dir, entry_path);
                for (page_idx, _) in winners {
                    let item = &unresolved[page_idx];
                    report.ambiguous_pages.push(AmbiguousPage {
                        media_id: item.page.media_id,
                        cid: item.page.cid,
                        page: item.page.page,
                        old_local_path: item.page.local_path.clone(),
                        candidates: vec![rel.clone()],
                        reason: AmbiguityReason::CompetingPages,
                    });
                    resolved_state[page_idx] = Some(false);
                }
                made_progress = true;
            }
        }

        if !made_progress {
            break;
        }
    }

    unresolved
        .into_iter()
        .enumerate()
        .filter_map(|(idx, item)| resolved_state[idx].is_none().then_some(item))
        .collect()
}

/// Pass 2 (Tier 2): Same-disk inode match with corroboration against inode reuse and
/// deterministic hardlink selection.
#[allow(clippy::too_many_arguments)]
async fn run_tier2_inode<'a>(
    unresolved: Vec<PendingCheck<'a>>,
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    output_dir: &Path,
    deep: bool,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) -> Vec<PendingCheck<'a>> {
    let mut per_page_edges: Vec<Vec<CandidateEdge>> = vec![Vec::new(); unresolved.len()];

    for (page_idx, item) in unresolved.iter().enumerate() {
        let Some(ino) = item.page.file_inode.and_then(|v| u64::try_from(v).ok()) else {
            continue;
        };
        let Some(indices) = disk_index.by_inode.get(&ino) else {
            continue;
        };

        // Group unclaimed, media-class-compatible entries by Unix `st_dev` (same dev+ino = hardlinks).
        let mut by_dev: HashMap<Option<u64>, Vec<usize>> = HashMap::new();
        for &entry_idx in indices {
            let entry = &disk_index.entries[entry_idx];
            if scratch.is_claimed(&entry.path)
                || !media_class_compatible(item.expected_class, entry.media_class)
                || scratch.has_contradicting_cached_tag(
                    &entry.path,
                    item.page.media_id,
                    item.page.cid,
                )
            {
                continue;
            }
            by_dev.entry(entry.dev).or_default().push(entry_idx);
        }

        let mut dev_keys: Vec<Option<u64>> = by_dev.keys().copied().collect();
        dev_keys.sort_unstable();

        for dev_key in dev_keys {
            let hardlinks = &by_dev[&dev_key];
            // Pick the best hardlink path deterministically for this `(dev, ino)` file.
            let best_idx = *hardlinks
                .iter()
                .max_by(|&&a, &&b| {
                    let ea = &disk_index.entries[a];
                    let eb = &disk_index.entries[b];
                    let key = |e: &DiskEntry| {
                        let same_dir = parent_dir_matches(
                            output_dir,
                            item.page.local_path.as_deref(),
                            &e.path,
                        );
                        let same_name = item
                            .page
                            .local_path
                            .as_deref()
                            .and_then(|r| r.rsplit(['/', '\\']).next())
                            .is_some_and(|old_n| {
                                e.path.file_name().and_then(|n| n.to_str()) == Some(old_n)
                            });
                        let has_canon_id = e.ident.primary_identity().is_some();
                        let rel_len = relative_local_path(output_dir, &e.path).len();
                        (
                            same_dir,
                            same_name,
                            has_canon_id,
                            std::cmp::Reverse(rel_len),
                            std::cmp::Reverse(e.path.clone()),
                        )
                    };
                    key(ea).cmp(&key(eb))
                })
                .unwrap();

            let entry = &disk_index.entries[best_idx];
            if scratch.has_contradicting_cached_tag(&entry.path, item.page.media_id, item.page.cid)
            {
                continue;
            }
            let mut tag_confirmed = false;
            let mut confidence = MatchConfidence::SameDiskInode;

            // Corroborate against inode reuse & cross-mount collisions.
            let corroborated = if let Some(sz) = item.page.file_size.filter(|&s| s > 0) {
                if entry.size == sz as u64 {
                    true
                } else {
                    // Size changed (possible in-place metadata edit OR inode reuse) -> verify tag!
                    match scratch.probe_tag(muxer, &entry.path).await {
                        Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                            tag_confirmed = true;
                            confidence = MatchConfidence::ContainerTag;
                            true
                        }
                        _ => false,
                    }
                }
            } else {
                // `file_size` was None (upgraded DB): accept if tag matches, OR filename doesn't contradict.
                match scratch.probe_tag(muxer, &entry.path).await {
                    Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                        tag_confirmed = true;
                        confidence = MatchConfidence::ContainerTag;
                        true
                    }
                    Some(_) => false,
                    None => !entry
                        .ident
                        .contradicts_media(item.media.id, &item.target_bvids),
                }
            };

            if !corroborated {
                continue;
            }

            // Unconditionally guard against a filename whose primary identity belongs to another
            // media (F25): require explicit `fav:aid;cid` tag confirmation before accepting.
            if !tag_confirmed
                && entry
                    .ident
                    .contradicts_media(item.media.id, &item.target_bvids)
            {
                match scratch.probe_tag(muxer, &entry.path).await {
                    Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                        tag_confirmed = true;
                        confidence = MatchConfidence::ContainerTag;
                    }
                    _ => continue,
                }
            }

            // Guard against contradicting canonical page marker unless tag explicitly proved `(aid, cid)`.
            if !tag_confirmed {
                let pm = evaluate_page_marker_parsed(
                    &entry.stem,
                    &entry.ident,
                    item.page.page,
                    &item.page.part,
                    &item.media.title,
                    item.up_name.as_deref(),
                    item.is_multipage,
                );
                if matches!(pm, PageMatchResult::Contradiction(_)) {
                    // Double-check tag before accepting a genuine user rename whose filename contains another number.
                    match scratch.probe_tag(muxer, &entry.path).await {
                        Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                            tag_confirmed = true;
                            confidence = MatchConfidence::ContainerTag;
                        }
                        Some(_) => continue,
                        None => {
                            // `contradicts_media` was already ruled out above; same-disk exact (ino + size) wins.
                        }
                    }
                }
            }

            per_page_edges[page_idx].push(CandidateEdge {
                entry_idx: best_idx,
                score: EdgeScore {
                    tag_confirmed,
                    page_rank: 4,
                    exact_file_size: item
                        .page
                        .file_size
                        .is_some_and(|sz| sz > 0 && sz as u64 == entry.size),
                    same_parent_dir: parent_dir_matches(
                        output_dir,
                        item.page.local_path.as_deref(),
                        &entry.path,
                    ),
                    exact_ext_match: ext_matches_recorded(item.page.local_path.as_deref(), entry),
                    title_in_stem: filename_contains_title(entry, &item.media.title),
                    primary_bv_over_aid: entry.ident.trailing_bracket_bvid.is_some(),
                },
                confidence,
            });
        }
    }

    commit_bipartite_tier(
        unresolved,
        per_page_edges,
        disk_index,
        muxer,
        output_dir,
        deep,
        scratch,
        report,
    )
    .await
}

/// Pass 3a (`CanonicalFilename`) or Pass 3b (`SecondaryFilename`).
#[allow(clippy::too_many_arguments)]
async fn run_tier3_filename<'a>(
    mut unresolved: Vec<PendingCheck<'a>>,
    is_canonical_tier: bool,
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    output_dir: &Path,
    deep: bool,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) -> Vec<PendingCheck<'a>> {
    let mut per_page_edges: Vec<Vec<CandidateEdge>> = vec![Vec::new(); unresolved.len()];

    for (page_idx, item) in unresolved.iter_mut().enumerate() {
        let mut candidate_indices: BTreeSet<usize> = BTreeSet::new();

        if is_canonical_tier {
            for bv in &item.target_bvids {
                if let Some(list) = disk_index.by_primary_bvid.get(bv) {
                    candidate_indices.extend(list.iter().copied());
                }
            }
            if let Some(list) = disk_index.by_aid_prefix.get(&item.media.id) {
                candidate_indices.extend(list.iter().copied());
            }
            if let Some(list) = disk_index.by_bracket_aid.get(&item.media.id) {
                candidate_indices.extend(list.iter().copied());
            }
        } else {
            for bv in &item.target_bvids {
                if let Some(list) = disk_index.by_secondary_bvid.get(bv) {
                    candidate_indices.extend(list.iter().copied());
                }
            }
            if let Some(list) = disk_index.by_bare_aid.get(&item.media.id) {
                candidate_indices.extend(list.iter().copied());
            }
        }

        // Track unclaimed markerless candidates for single->multi P1 provenance check.
        let mut markerless_for_p1: Vec<usize> = Vec::new();

        for entry_idx in candidate_indices {
            let entry = &disk_index.entries[entry_idx];
            if scratch.is_claimed(&entry.path)
                || !media_class_compatible(item.expected_class, entry.media_class)
                || scratch.has_contradicting_cached_tag(
                    &entry.path,
                    item.page.media_id,
                    item.page.cid,
                )
            {
                continue;
            }
            // PrimaryIdentity contradiction hard-rejection (stops reaction-title theft!).
            if entry
                .ident
                .contradicts_media(item.media.id, &item.target_bvids)
            {
                continue;
            }

            // Corroboration gate when matched ONLY via `DateYyyyMmDd` / `DateOrSmall` AID prefix.
            let matched_via_bv_or_bracket_av = item
                .target_bvids
                .iter()
                .any(|bv| entry.ident.trailing_bracket_bvid.as_deref() == Some(bv.as_str()))
                || entry.ident.trailing_bracket_aid == Some(item.media.id)
                || entry.ident.bracket_aids.contains(&item.media.id);

            let mut tag_confirmed = false;
            let mut confidence = if is_canonical_tier {
                MatchConfidence::CanonicalFilename
            } else {
                MatchConfidence::SecondaryFilename
            };

            if is_canonical_tier
                && !matched_via_bv_or_bracket_av
                && let Some((aid, risk)) = entry.ident.aid_prefix
                && aid == item.media.id
                && !aid_prefix_corroborated(
                    entry,
                    risk,
                    &item.media.title,
                    item.page.local_path.as_deref(),
                    item.page.file_size,
                )
            {
                // Borderline DateOrSmall/DateYyyyMmDd prefix without title/size corroboration ->
                // run lazy 1-file tag check!
                match scratch.probe_tag(muxer, &entry.path).await {
                    Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                        tag_confirmed = true;
                        confidence = MatchConfidence::ContainerTag;
                    }
                    _ => continue,
                }
            }

            let pm = evaluate_page_marker_parsed(
                &entry.stem,
                &entry.ident,
                item.page.page,
                &item.page.part,
                &item.media.title,
                item.up_name.as_deref(),
                item.is_multipage,
            );

            if !tag_confirmed {
                if !item.is_multipage {
                    // Pure single-page: reject explicit contradiction (`P02`, `(2)-`).
                    if matches!(pm, PageMatchResult::Contradiction(k) if k != item.page.page) {
                        continue;
                    }
                } else {
                    match pm {
                        PageMatchResult::StrongMatch | PageMatchResult::CanonicalMatch => {}
                        PageMatchResult::WeakMatch if !is_canonical_tier => {}
                        PageMatchResult::NoMarker if item.page.page == 1 => {
                            // Single-page -> multi-page P1 evolution candidate!
                            markerless_for_p1.push(entry_idx);
                            continue;
                        }
                        _ => continue,
                    }
                }
            }

            per_page_edges[page_idx].push(CandidateEdge {
                entry_idx,
                score: EdgeScore {
                    tag_confirmed,
                    page_rank: if tag_confirmed {
                        5
                    } else {
                        page_match_rank(pm)
                    },
                    exact_file_size: item
                        .page
                        .file_size
                        .is_some_and(|sz| sz > 0 && sz as u64 == entry.size),
                    same_parent_dir: parent_dir_matches(
                        output_dir,
                        item.page.local_path.as_deref(),
                        &entry.path,
                    ),
                    exact_ext_match: ext_matches_recorded(item.page.local_path.as_deref(), entry),
                    title_in_stem: filename_contains_title(entry, &item.media.title),
                    primary_bv_over_aid: entry.ident.trailing_bracket_bvid.is_some(),
                },
                confidence,
            });
        }

        // Evaluate single-page -> multi-page P1 evolution candidates (only if no canonical P1 match exists).
        if !markerless_for_p1.is_empty() && per_page_edges[page_idx].is_empty() {
            let mut untagged_markerless = Vec::new();
            for entry_idx in markerless_for_p1 {
                let entry = &disk_index.entries[entry_idx];
                match scratch.probe_tag(muxer, &entry.path).await {
                    Some((a, c)) if a == item.page.media_id && c == item.page.cid => {
                        per_page_edges[page_idx].push(CandidateEdge {
                            entry_idx,
                            score: EdgeScore {
                                tag_confirmed: true,
                                page_rank: 5,
                                exact_file_size: item
                                    .page
                                    .file_size
                                    .is_some_and(|sz| sz > 0 && sz as u64 == entry.size),
                                same_parent_dir: parent_dir_matches(
                                    output_dir,
                                    item.page.local_path.as_deref(),
                                    &entry.path,
                                ),
                                exact_ext_match: ext_matches_recorded(
                                    item.page.local_path.as_deref(),
                                    entry,
                                ),
                                title_in_stem: filename_contains_title(entry, &item.media.title),
                                primary_bv_over_aid: entry.ident.trailing_bracket_bvid.is_some(),
                            },
                            confidence: MatchConfidence::ContainerTag,
                        });
                    }
                    Some(_) => {
                        // Proven different `(aid, cid)` -> reject!
                    }
                    None => untagged_markerless.push(entry_idx),
                }
            }

            if per_page_edges[page_idx].is_empty() && !untagged_markerless.is_empty() {
                let has_provenance = old_local_path_has_single_page_provenance(
                    item.page.local_path.as_deref(),
                    &item.media.title,
                    item.up_name.as_deref(),
                );
                if untagged_markerless.len() == 1 && has_provenance {
                    let entry_idx = untagged_markerless[0];
                    let entry = &disk_index.entries[entry_idx];
                    per_page_edges[page_idx].push(CandidateEdge {
                        entry_idx,
                        score: EdgeScore {
                            tag_confirmed: false,
                            page_rank: page_match_rank(PageMatchResult::NoMarker),
                            exact_file_size: item
                                .page
                                .file_size
                                .is_some_and(|sz| sz > 0 && sz as u64 == entry.size),
                            same_parent_dir: parent_dir_matches(
                                output_dir,
                                item.page.local_path.as_deref(),
                                &entry.path,
                            ),
                            exact_ext_match: ext_matches_recorded(
                                item.page.local_path.as_deref(),
                                entry,
                            ),
                            title_in_stem: filename_contains_title(entry, &item.media.title),
                            primary_bv_over_aid: entry.ident.trailing_bracket_bvid.is_some(),
                        },
                        confidence: if is_canonical_tier {
                            MatchConfidence::CanonicalFilename
                        } else {
                            MatchConfidence::SecondaryFilename
                        },
                    });
                } else {
                    for entry_idx in untagged_markerless {
                        let rel =
                            relative_local_path(output_dir, &disk_index.entries[entry_idx].path);
                        if !item.deferred_markerless_candidates.contains(&rel) {
                            item.deferred_markerless_candidates.push(rel);
                        }
                    }
                }
            }
        }
    }

    commit_bipartite_tier(
        unresolved,
        per_page_edges,
        disk_index,
        muxer,
        output_dir,
        deep,
        scratch,
        report,
    )
    .await
}

/// Probe a batch of `DiskEntry` indices with bounded concurrency (4) and populate `scratch.tag_cache`.
async fn probe_entries_concurrent(
    entry_indices: &[usize],
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    scratch: &mut ReconcileScratch,
) {
    let mut to_probe: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen_keys: HashSet<PathBuf> = HashSet::new();
    for &idx in entry_indices {
        let path = &disk_index.entries[idx].path;
        let key = scratch.path_key(path);
        if !scratch.tag_cache.contains_key(&key) && seen_keys.insert(key.clone()) {
            to_probe.push((path.clone(), key));
        }
    }
    if to_probe.is_empty() {
        return;
    }

    let results: Vec<(PathBuf, Option<(i64, i64)>)> = futures::stream::iter(to_probe)
        .map(|(path, key)| async move {
            let raw = muxer.read_comment_tag(&path).await.ok().flatten();
            let parsed = raw.as_deref().and_then(parse_comment_tag);
            (key, parsed)
        })
        .buffer_unordered(4)
        .collect()
        .await;

    scratch.tag_probes_performed += results.len();
    for (key, parsed) in results {
        scratch.tag_cache.insert(key, parsed);
    }
}

#[allow(clippy::too_many_arguments)]
async fn commit_tag_matches<'a>(
    unresolved: Vec<PendingCheck<'a>>,
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    output_dir: &Path,
    deep: bool,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) -> Vec<PendingCheck<'a>> {
    // Build `(aid, cid) -> Vec<entry_idx>` from already-probed unclaimed entries.
    let mut by_tag: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (entry_idx, entry) in disk_index.entries.iter().enumerate() {
        let key = scratch.path_key(&entry.path);
        if scratch.claimed.contains(&key) {
            continue;
        }
        if let Some(Some(pair)) = scratch.tag_cache.get(&key) {
            by_tag.entry(*pair).or_default().push(entry_idx);
        }
    }

    let mut per_page_edges: Vec<Vec<CandidateEdge>> = vec![Vec::new(); unresolved.len()];
    for (page_idx, item) in unresolved.iter().enumerate() {
        let Some(indices) = by_tag.get(&(item.page.media_id, item.page.cid)) else {
            continue;
        };
        for &entry_idx in indices {
            let entry = &disk_index.entries[entry_idx];
            if !media_class_compatible(item.expected_class, entry.media_class) {
                continue;
            }
            per_page_edges[page_idx].push(CandidateEdge {
                entry_idx,
                score: EdgeScore {
                    tag_confirmed: true,
                    page_rank: 5,
                    exact_file_size: item
                        .page
                        .file_size
                        .is_some_and(|sz| sz > 0 && sz as u64 == entry.size),
                    same_parent_dir: parent_dir_matches(
                        output_dir,
                        item.page.local_path.as_deref(),
                        &entry.path,
                    ),
                    exact_ext_match: ext_matches_recorded(item.page.local_path.as_deref(), entry),
                    title_in_stem: filename_contains_title(entry, &item.media.title),
                    primary_bv_over_aid: entry.ident.trailing_bracket_bvid.is_some(),
                },
                confidence: MatchConfidence::ContainerTag,
            });
        }
    }

    commit_bipartite_tier(
        unresolved,
        per_page_edges,
        disk_index,
        muxer,
        output_dir,
        deep,
        scratch,
        report,
    )
    .await
}

/// Pass 4 (Tier 4): Staged bounded container-tag probing (Stage 4a exact `file_size` +
/// cached Tier 2–3 tag commit -> Stage 4b small-pool full probe `<= full_probe_threshold` OR
/// ranked remux-window + title/dir probe capped at `max_tag_probes`, unlimited when `options.deep`).
async fn run_tier4_bounded_tag_probe<'a>(
    mut unresolved: Vec<PendingCheck<'a>>,
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    output_dir: &Path,
    options: ReconcileOptions,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) -> Vec<PendingCheck<'a>> {
    if unresolved.is_empty() {
        return unresolved;
    }

    // Stage 4a: Probe exact `file_size` candidates FIRST so exact-size copies compete against
    // changed-size Tier 2–3 cached tag matches via `EdgeScore` in `commit_tag_matches` (P2-10).
    let mut stage4a_indices: BTreeSet<usize> = BTreeSet::new();
    for item in &unresolved {
        if let Some(size_u64) = item.page.file_size.and_then(|s| u64::try_from(s).ok())
            && size_u64 > 0
            && let Some(list) = disk_index.by_size.get(&size_u64)
        {
            for &entry_idx in list {
                let entry = &disk_index.entries[entry_idx];
                let key = scratch.path_key(&entry.path);
                if !scratch.claimed.contains(&key)
                    && !scratch.tag_cache.contains_key(&key)
                    && media_class_compatible(item.expected_class, entry.media_class)
                {
                    stage4a_indices.insert(entry_idx);
                }
            }
        }
    }
    if !stage4a_indices.is_empty() {
        let mut batch: Vec<usize> = stage4a_indices.into_iter().collect();
        if !options.deep {
            let remaining_budget = options
                .max_tag_probes
                .saturating_sub(scratch.tag_probes_performed);
            if batch.len() > remaining_budget {
                batch.truncate(remaining_budget);
                report.tag_probe_budget_exceeded = true;
            }
        }
        probe_entries_concurrent(&batch, disk_index, muxer, scratch).await;
    }

    // Commit both freshly probed Stage 4a matches and any already-cached Tier 2–3 tag matches
    // before Stage 4b can early-return when no uncached files remain (F22 + P2-10).
    if !scratch.tag_cache.is_empty() {
        unresolved = commit_tag_matches(
            unresolved,
            disk_index,
            muxer,
            output_dir,
            options.deep,
            scratch,
            report,
        )
        .await;
        if unresolved.is_empty() {
            return unresolved;
        }
    }

    // Stage 4b: Remux / transcode / missing-size fallback on remaining eligible unclaimed files.
    let needed_classes: HashSet<Option<MediaClass>> =
        unresolved.iter().map(|u| u.expected_class).collect();
    let needs_class = |cls: MediaClass| {
        cls != MediaClass::NonMedia
            && (needed_classes.contains(&None) || needed_classes.contains(&Some(cls)))
    };

    let mut remaining_eligible: Vec<usize> = Vec::new();
    for (entry_idx, entry) in disk_index.entries.iter().enumerate() {
        if !needs_class(entry.media_class) {
            continue;
        }
        let key = scratch.path_key(&entry.path);
        if scratch.claimed.contains(&key) || scratch.tag_cache.contains_key(&key) {
            continue;
        }
        // Skip files whose primary identity contradicts ALL unresolved pages (e.g., other Bilibili videos).
        let contradicts_all = unresolved
            .iter()
            .all(|u| entry.ident.contradicts_media(u.media.id, &u.target_bvids));
        if contradicts_all {
            continue;
        }
        remaining_eligible.push(entry_idx);
    }

    if remaining_eligible.is_empty() {
        return unresolved;
    }

    let remaining_budget = options
        .max_tag_probes
        .saturating_sub(scratch.tag_probes_performed);
    if options.deep
        || (!report.tag_probe_budget_exceeded
            && remaining_eligible.len() <= options.full_probe_threshold
            && remaining_eligible.len() <= remaining_budget)
    {
        probe_entries_concurrent(&remaining_eligible, disk_index, muxer, scratch).await;
        unresolved = commit_tag_matches(
            unresolved,
            disk_index,
            muxer,
            output_dir,
            options.deep,
            scratch,
            report,
        )
        .await;
        return unresolved;
    }

    // Large mixed directory (`> full_probe_threshold` or budget-constrained): rank candidates and cap at `max_tag_probes`.
    if remaining_budget == 0 {
        report.tag_probe_budget_exceeded = true;
        return unresolved;
    }

    let mut ranked: Vec<((u8, u64, usize), usize)> = Vec::new();
    for &entry_idx in &remaining_eligible {
        let entry = &disk_index.entries[entry_idx];
        let mut best_tier = 3u8;
        let mut best_delta = u64::MAX;

        for item in &unresolved {
            if !media_class_compatible(item.expected_class, entry.media_class) {
                continue;
            }
            let title_or_part_hit = sanitized_variants(&item.media.title)
                .iter()
                .chain(sanitized_variants(&item.page.part).iter())
                .any(|v| v.chars().count() >= 3 && entry.core_stem().contains(v.as_str()));
            if title_or_part_hit {
                best_tier = 0;
            }
            if parent_dir_matches(output_dir, item.page.local_path.as_deref(), &entry.path) {
                best_tier = best_tier.min(1);
            }
            if let Some(rec_sz) = item.page.file_size.and_then(|s| u64::try_from(s).ok())
                && rec_sz > 0
            {
                let delta = entry.size.abs_diff(rec_sz);
                let remux_tol = (rec_sz / 20).max(4 * 1024 * 1024);
                if delta <= remux_tol {
                    best_tier = best_tier.min(2);
                    best_delta = best_delta.min(delta);
                }
            }
        }
        ranked.push(((best_tier, best_delta, entry_idx), entry_idx));
    }

    ranked.sort_by_key(|&(k, _)| k);
    let skipped_some = ranked.len() > remaining_budget;
    let to_probe: Vec<usize> = ranked
        .into_iter()
        .take(remaining_budget)
        .map(|(_, idx)| idx)
        .collect();

    probe_entries_concurrent(&to_probe, disk_index, muxer, scratch).await;
    unresolved = commit_tag_matches(
        unresolved,
        disk_index,
        muxer,
        output_dir,
        options.deep,
        scratch,
        report,
    )
    .await;

    if !unresolved.is_empty() && skipped_some {
        report.tag_probe_budget_exceeded = true;
    }

    unresolved
}

#[allow(clippy::too_many_arguments)]
fn finalize_legacy_match(
    media_row: &media::Model,
    up_name: Option<&str>,
    mut matched_indices: Vec<usize>,
    confidence: MatchConfidence,
    disk_index: &DiskIndex,
    output_dir: &Path,
    options: ReconcileOptions,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) {
    // Video + Audio mix -> prefer Video unless `sound_only_hint == true`.
    let has_video = matched_indices
        .iter()
        .any(|&i| disk_index.entries[i].media_class == MediaClass::Video);
    let has_audio = matched_indices
        .iter()
        .any(|&i| disk_index.entries[i].media_class == MediaClass::Audio);
    if has_video && has_audio {
        let preferred = if options.sound_only_hint {
            MediaClass::Audio
        } else {
            MediaClass::Video
        };
        matched_indices.retain(|&i| disk_index.entries[i].media_class == preferred);
    }

    if matched_indices.len() == 1 {
        let entry = &disk_index.entries[matched_indices[0]];
        scratch.claim(&entry.path);
        report.verified_legacy += 1;
        report.matched_legacy.push(MatchedLegacyMedia {
            media_id: media_row.id,
            paths: vec![relative_local_path(output_dir, &entry.path)],
            full_paths: vec![entry.path.clone()],
            confidence,
        });
        return;
    }

    // Multi-file legacy media: verify all files have distinct canonical page numbers.
    let mut parsed_pages: Vec<(i32, usize)> = Vec::with_capacity(matched_indices.len());
    let mut seen_pages: HashSet<i32> = HashSet::new();
    let mut all_distinct_canonical = true;
    for &idx in &matched_indices {
        let entry = &disk_index.entries[idx];
        if let Some(marker) = extract_canonical_page_marker(&entry.path, &media_row.title, up_name)
            && seen_pages.insert(marker.page)
        {
            parsed_pages.push((marker.page, idx));
        } else {
            all_distinct_canonical = false;
            break;
        }
    }

    if all_distinct_canonical {
        parsed_pages.sort_by(|a, b| {
            a.0.cmp(&b.0).then_with(|| {
                disk_index.entries[a.1]
                    .path
                    .cmp(&disk_index.entries[b.1].path)
            })
        });
        let mut rel_paths = Vec::with_capacity(parsed_pages.len());
        let mut full_paths = Vec::with_capacity(parsed_pages.len());
        for (_, idx) in parsed_pages {
            let entry = &disk_index.entries[idx];
            scratch.claim(&entry.path);
            rel_paths.push(relative_local_path(output_dir, &entry.path));
            full_paths.push(entry.path.clone());
        }
        report.verified_legacy += 1;
        report.matched_legacy.push(MatchedLegacyMedia {
            media_id: media_row.id,
            paths: rel_paths,
            full_paths,
            confidence,
        });
    } else {
        let mut rel_paths: Vec<String> = Vec::with_capacity(matched_indices.len());
        for &idx in &matched_indices {
            let entry = &disk_index.entries[idx];
            scratch.claim(&entry.path);
            rel_paths.push(relative_local_path(output_dir, &entry.path));
        }
        rel_paths.sort();
        report.ambiguous_legacy_ids.push((media_row.id, rel_paths));
    }
}

/// Partition 0-page legacy `Completed` media candidates per `#9` item 3:
/// - Mixed Video + Audio -> prefer `Video` (or `Audio` when `sound_only_hint == true`)
/// - 1 file -> `matched_legacy`
/// - `>= 2` files with distinct canonical page numbers -> claim ALL files -> `matched_legacy`
/// - duplicate same page / multiple markerless / mixed ambiguous -> `ambiguous_legacy_ids`
///
/// Also runs bounded Tier 4 container-tag probing (prioritizing `.fav-ren-*` crash-recovery
/// staging files) both for unmatched legacy medias (F18) AND to supplement filename-matched
/// legacy medias with unclaimed `.fav-ren-*` / deep-probed tag matches (P2-6).
#[allow(clippy::too_many_arguments)]
async fn reconcile_legacy_medias(
    legacy_medias: &[&media::Model],
    primary_ups: &HashMap<i64, (i64, String)>,
    disk_index: &DiskIndex,
    muxer: &dyn Muxer,
    output_dir: &Path,
    options: ReconcileOptions,
    scratch: &mut ReconcileScratch,
    report: &mut ReconcileReport,
) {
    struct LegacyFilenameMatch<'a> {
        media_row: &'a media::Model,
        target_bvids: Vec<String>,
        up_name: Option<&'a str>,
        matched_indices: Vec<usize>,
        confidence: MatchConfidence,
    }

    let mut unmatched_legacy: Vec<(&media::Model, Vec<String>, Option<&str>)> = Vec::new();
    let mut filename_matched: Vec<LegacyFilenameMatch<'_>> = Vec::new();
    let mut filename_matched_entries: HashSet<usize> = HashSet::new();

    for &media_row in legacy_medias {
        report.total_checked_legacy += 1;
        if options.layer1_only {
            report.missing_legacy_ids.push(media_row.id);
            continue;
        }

        let target_bvids = target_bvids_for_media(media_row.id, &media_row.bv_id);
        let up_name = primary_ups
            .get(&media_row.id)
            .and_then(|(uid, uname)| real_up_name(*uid, uname));

        // 1. Canonical filename candidates (T3a)
        let mut canon_candidates: BTreeSet<usize> = BTreeSet::new();
        for bv in &target_bvids {
            if let Some(list) = disk_index.by_primary_bvid.get(bv) {
                canon_candidates.extend(list.iter().copied());
            }
        }
        if let Some(list) = disk_index.by_aid_prefix.get(&media_row.id) {
            canon_candidates.extend(list.iter().copied());
        }
        if let Some(list) = disk_index.by_bracket_aid.get(&media_row.id) {
            canon_candidates.extend(list.iter().copied());
        }

        let mut matched_indices: Vec<usize> = Vec::new();
        let mut confidence = MatchConfidence::CanonicalFilename;

        for idx in canon_candidates {
            let entry = &disk_index.entries[idx];
            if scratch.is_claimed(&entry.path)
                || filename_matched_entries.contains(&idx)
                || entry.ident.contradicts_media(media_row.id, &target_bvids)
                || scratch.has_contradicting_cached_media_tag(&entry.path, media_row.id)
            {
                continue;
            }
            let via_bv_or_bracket = target_bvids
                .iter()
                .any(|bv| entry.ident.trailing_bracket_bvid.as_deref() == Some(bv.as_str()))
                || entry.ident.trailing_bracket_aid == Some(media_row.id)
                || entry.ident.bracket_aids.contains(&media_row.id);
            if !via_bv_or_bracket
                && let Some((aid, risk)) = entry.ident.aid_prefix
                && aid == media_row.id
                && !aid_prefix_corroborated(entry, risk, &media_row.title, None, None)
            {
                match scratch.probe_tag(muxer, &entry.path).await {
                    Some((a, _)) if a == media_row.id => {}
                    _ => continue,
                }
            }
            matched_indices.push(idx);
        }

        // 2. Secondary filename candidates (T3b) if no canonical match
        if matched_indices.is_empty() {
            let mut sec_candidates: BTreeSet<usize> = BTreeSet::new();
            for bv in &target_bvids {
                if let Some(list) = disk_index.by_secondary_bvid.get(bv) {
                    sec_candidates.extend(list.iter().copied());
                }
            }
            if let Some(list) = disk_index.by_bare_aid.get(&media_row.id) {
                sec_candidates.extend(list.iter().copied());
            }
            for idx in sec_candidates {
                let entry = &disk_index.entries[idx];
                if scratch.is_claimed(&entry.path)
                    || filename_matched_entries.contains(&idx)
                    || entry.ident.contradicts_media(media_row.id, &target_bvids)
                    || scratch.has_contradicting_cached_media_tag(&entry.path, media_row.id)
                {
                    continue;
                }
                matched_indices.push(idx);
            }
            if !matched_indices.is_empty() {
                confidence = MatchConfidence::SecondaryFilename;
            }
        }

        if matched_indices.is_empty() {
            unmatched_legacy.push((media_row, target_bvids, up_name));
            continue;
        }

        filename_matched_entries.extend(matched_indices.iter().copied());
        filename_matched.push(LegacyFilenameMatch {
            media_row,
            target_bvids,
            up_name,
            matched_indices,
            confidence,
        });
    }

    if unmatched_legacy.is_empty() && filename_matched.is_empty() {
        return;
    }

    // 3. Bounded Tier 4 container-tag probing for 0-page legacy medias (F18 + P2-6):
    //    - For unmatched legacy medias: probe unclaimed, uncached eligible files (prioritizing
    //      `.fav-ren-*` crash-recovery staging files!).
    //    - For filename-matched legacy medias: ALSO inspect unclaimed `.fav-ren-*` files (and
    //      eligible files under `--deep`) so a crash-staged sibling `.fav-ren-*.mp4` with a valid
    //      `fav:aid;cid` tag is recovered alongside filename-matched siblings instead of orphaned.
    let mut remaining_eligible: Vec<usize> = Vec::new();
    for (entry_idx, entry) in disk_index.entries.iter().enumerate() {
        let key = scratch.path_key(&entry.path);
        if scratch.claimed.contains(&key)
            || scratch.tag_cache.contains_key(&key)
            || filename_matched_entries.contains(&entry_idx)
        {
            continue;
        }
        let is_fav_ren = entry
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(".fav-ren-"));
        let needed_for_unmatched = !unmatched_legacy.is_empty()
            && !unmatched_legacy
                .iter()
                .all(|(m, bvids, _)| entry.ident.contradicts_media(m.id, bvids));
        let needed_for_filename_matched = !filename_matched.is_empty()
            && (is_fav_ren || options.deep)
            && !filename_matched.iter().all(|fm| {
                entry
                    .ident
                    .contradicts_media(fm.media_row.id, &fm.target_bvids)
            });
        if needed_for_unmatched || needed_for_filename_matched {
            remaining_eligible.push(entry_idx);
        }
    }

    if !remaining_eligible.is_empty() {
        let remaining_budget = options
            .max_tag_probes
            .saturating_sub(scratch.tag_probes_performed);
        if options.deep
            || (!report.tag_probe_budget_exceeded
                && remaining_eligible.len() <= options.full_probe_threshold
                && remaining_eligible.len() <= remaining_budget)
        {
            probe_entries_concurrent(&remaining_eligible, disk_index, muxer, scratch).await;
        } else if remaining_budget == 0 {
            report.tag_probe_budget_exceeded = true;
        } else {
            let mut ranked: Vec<((u8, usize), usize)> = remaining_eligible
                .iter()
                .map(|&entry_idx| {
                    let entry = &disk_index.entries[entry_idx];
                    let is_fav_ren = entry
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(".fav-ren-"));
                    let tier = if is_fav_ren {
                        0u8
                    } else if unmatched_legacy
                        .iter()
                        .map(|(m, _, _)| *m)
                        .chain(filename_matched.iter().map(|fm| fm.media_row))
                        .any(|m| {
                            sanitized_variants(&m.title).iter().any(|v| {
                                v.chars().count() >= 3 && entry.core_stem().contains(v.as_str())
                            })
                        })
                    {
                        1u8
                    } else {
                        2u8
                    };
                    ((tier, entry_idx), entry_idx)
                })
                .collect();
            ranked.sort_by_key(|&(k, _)| k);
            let skipped_some = ranked.len() > remaining_budget;
            let to_probe: Vec<usize> = ranked
                .into_iter()
                .take(remaining_budget)
                .map(|(_, idx)| idx)
                .collect();
            probe_entries_concurrent(&to_probe, disk_index, muxer, scratch).await;
            if skipped_some {
                report.tag_probe_budget_exceeded = true;
            }
        }
    }

    // Finalize filename-matched legacy medias, supplementing with any unclaimed container-tag hits
    // for the same `media_row.id` (e.g. crash-staged `.fav-ren-*.mp4` or deep-probed siblings).
    for LegacyFilenameMatch {
        media_row,
        target_bvids: _,
        up_name,
        mut matched_indices,
        confidence,
    } in filename_matched
    {
        let mut seen_idx: HashSet<usize> = matched_indices.iter().copied().collect();
        for (idx, entry) in disk_index.entries.iter().enumerate() {
            if seen_idx.contains(&idx) || filename_matched_entries.contains(&idx) {
                continue;
            }
            let key = scratch.path_key(&entry.path);
            if scratch.claimed.contains(&key) {
                continue;
            }
            if let Some(Some((a, _))) = scratch.tag_cache.get(&key)
                && *a == media_row.id
            {
                seen_idx.insert(idx);
                matched_indices.push(idx);
            }
        }
        finalize_legacy_match(
            media_row,
            up_name,
            matched_indices,
            confidence,
            disk_index,
            output_dir,
            options,
            scratch,
            report,
        );
    }

    // Match unresolved legacy medias against cached container tags (`fav:aid=...`).
    for (media_row, target_bvids, up_name) in unmatched_legacy {
        let mut matched_indices: Vec<usize> = Vec::new();
        for (idx, entry) in disk_index.entries.iter().enumerate() {
            let key = scratch.path_key(&entry.path);
            if scratch.claimed.contains(&key) {
                continue;
            }
            if let Some(Some((a, _))) = scratch.tag_cache.get(&key)
                && *a == media_row.id
            {
                matched_indices.push(idx);
            }
        }

        if !matched_indices.is_empty() {
            finalize_legacy_match(
                media_row,
                up_name,
                matched_indices,
                MatchConfidence::ContainerTag,
                disk_index,
                output_dir,
                options,
                scratch,
                report,
            );
            continue;
        }

        let has_unprobed_eligible = report.tag_probe_budget_exceeded
            && disk_index.entries.iter().any(|entry| {
                let key = scratch.path_key(&entry.path);
                !scratch.claimed.contains(&key)
                    && !scratch.tag_cache.contains_key(&key)
                    && !entry.ident.contradicts_media(media_row.id, &target_bvids)
            });
        if has_unprobed_eligible {
            report.unverified_legacy_ids.push(media_row.id);
        } else {
            report.missing_legacy_ids.push(media_row.id);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn reconcile_slice(
    medias: &[media::Model],
    pages_by_media: &HashMap<i64, Vec<media_page::Model>>,
    primary_ups: &HashMap<i64, (i64, String)>,
    muxer: &dyn Muxer,
    output_dir: &Path,
    disk_index: &DiskIndex,
    options: ReconcileOptions,
    scratch: &mut ReconcileScratch,
) -> ReconcileReport {
    if medias.is_empty() {
        return ReconcileReport::default();
    }

    let start_probes = scratch.tag_probes_performed;
    let mut report = ReconcileReport::default();
    let mut unresolved: Vec<PendingCheck<'_>> = Vec::new();
    let mut legacy_medias: Vec<&media::Model> = Vec::new();

    // Pass 1 (Layer 1): Exact `local_path` (pre-verified globally in `preseed_global_layer1_claims`,
    // including duplicate-ownership detection even under `layer1_only: true`).
    for media_row in medias {
        let Some(pages) = pages_by_media.get(&media_row.id) else {
            if media_row.state == MediaState::Completed.as_str() {
                legacy_medias.push(media_row);
            }
            continue;
        };
        if pages.is_empty() {
            if media_row.state == MediaState::Completed.as_str() {
                legacy_medias.push(media_row);
            }
            continue;
        }
        if media_row.state != MediaState::Completed.as_str() {
            report.partial_media_ids.insert(media_row.id);
        }

        let media_has_multiple_pages = pages.len() > 1;
        let up_name = primary_ups
            .get(&media_row.id)
            .and_then(|(uid, uname)| real_up_name(*uid, uname))
            .map(str::to_owned);
        let target_bvids = target_bvids_for_media(media_row.id, &media_row.bv_id);

        for page in pages {
            if page.state != MediaPageState::Completed.as_str() {
                continue;
            }
            report.total_checked_pages += 1;
            let page_key = (page.media_id, page.cid);
            if let Some(present_path) = scratch.global_verified_paths.get(&page_key).cloned() {
                report.verified_pages += 1;
                report.verified_page_paths.insert(page_key, present_path);
            } else if let Some(dup_rel) = scratch.duplicate_layer1_pages.get(&page_key).cloned() {
                report.ambiguous_pages.push(AmbiguousPage {
                    media_id: page.media_id,
                    cid: page.cid,
                    page: page.page,
                    old_local_path: page.local_path.clone(),
                    candidates: vec![dup_rel],
                    reason: AmbiguityReason::DuplicateRecordedPath,
                });
            } else {
                unresolved.push(PendingCheck {
                    media: media_row,
                    page,
                    up_name: up_name.clone(),
                    target_bvids: target_bvids.clone(),
                    is_multipage: media_has_multiple_pages || page.page > 1,
                    expected_class: expected_media_class_for_page(page),
                    deferred_markerless_candidates: Vec::new(),
                });
            }
        }
    }

    if !options.layer1_only {
        // Pass 2 (Tier 2): Corroborated same-disk inode match.
        unresolved = run_tier2_inode(
            unresolved,
            disk_index,
            muxer,
            output_dir,
            options.deep,
            scratch,
            &mut report,
        )
        .await;

        // Pass 3a (Tier 3a): Canonical filename (`[BV1...]`, strict `{aid}-`, `[av...]`).
        unresolved = run_tier3_filename(
            unresolved,
            true,
            disk_index,
            muxer,
            output_dir,
            options.deep,
            scratch,
            &mut report,
        )
        .await;

        // Pass 3b (Tier 3b): Secondary filename (delimited/bare exact-case BV, bare `av...`).
        unresolved = run_tier3_filename(
            unresolved,
            false,
            disk_index,
            muxer,
            output_dir,
            options.deep,
            scratch,
            &mut report,
        )
        .await;

        // Pass 4 (Tier 4): Staged bounded container-tag probe -> upgrades matches to `ContainerTag`.
        unresolved = run_tier4_bounded_tag_probe(
            unresolved,
            disk_index,
            muxer,
            output_dir,
            options,
            scratch,
            &mut report,
        )
        .await;
    }

    // Finalize remaining unresolved pages:
    // - deferred markerless multipage -> Ambiguous
    // - probe budget exceeded with unprobed eligible files remaining -> Unverified (F21; NEVER reset!)
    // - otherwise -> Missing
    for item in unresolved {
        if !item.deferred_markerless_candidates.is_empty() {
            report.ambiguous_pages.push(AmbiguousPage {
                media_id: item.page.media_id,
                cid: item.page.cid,
                page: item.page.page,
                old_local_path: item.page.local_path.clone(),
                candidates: item.deferred_markerless_candidates,
                reason: AmbiguityReason::UnverifiedMarkerlessMultipage,
            });
        } else if report.tag_probe_budget_exceeded
            && disk_index.entries.iter().any(|entry| {
                let key = scratch.path_key(&entry.path);
                let exact_size = item
                    .page
                    .file_size
                    .and_then(|s| u64::try_from(s).ok())
                    .is_some_and(|sz| sz > 0 && sz == entry.size);
                !scratch.claimed.contains(&key)
                    && !scratch.tag_cache.contains_key(&key)
                    && media_class_compatible(item.expected_class, entry.media_class)
                    && (exact_size
                        || !entry
                            .ident
                            .contradicts_media(item.media.id, &item.target_bvids))
            })
        {
            report.unverified_pages.push(MissingPage {
                media_id: item.page.media_id,
                cid: item.page.cid,
            });
        } else {
            report.missing_pages.push(MissingPage {
                media_id: item.page.media_id,
                cid: item.page.cid,
            });
        }
    }

    // Legacy v1.x `Completed` medias with 0 `media_page` rows.
    reconcile_legacy_medias(
        &legacy_medias,
        primary_ups,
        disk_index,
        muxer,
        output_dir,
        options,
        scratch,
        &mut report,
    )
    .await;

    report.tag_probes_performed = scratch.tag_probes_performed.saturating_sub(start_probes);
    report
}

/// Reconcile `Completed` medias in SQLite against files on disk under `output_dir` using default
/// [`ReconcileOptions`].
pub async fn reconcile_completed_medias(
    db: &Db,
    muxer: &dyn Muxer,
    output_dir: &Path,
    active_only: bool,
    filter_media_ids: Option<&HashSet<i64>>,
) -> Result<ReconcileReport> {
    reconcile_completed_medias_with_options(
        db,
        muxer,
        output_dir,
        active_only,
        filter_media_ids,
        ReconcileOptions::default(),
    )
    .await
}

/// Reconcile `Completed` (and optionally partial `Pending`/`Failed`) medias in SQLite against
/// files on disk under `output_dir`.
pub async fn reconcile_completed_medias_with_options(
    db: &Db,
    muxer: &dyn Muxer,
    output_dir: &Path,
    active_only: bool,
    filter_media_ids: Option<&HashSet<i64>>,
    options: ReconcileOptions,
) -> Result<ReconcileReport> {
    let mut medias = db
        .reconcilable_medias(active_only, options.include_partial_media_pages)
        .await?;
    if let Some(filter) = filter_media_ids {
        medias.retain(|m| filter.contains(&m.id));
    }
    if medias.is_empty() {
        return Ok(ReconcileReport::default());
    }

    let media_ids: Vec<i64> = medias.iter().map(|m| m.id).collect();
    let all_pages = db.pages_for_media_ids(&media_ids).await?;
    let mut pages_by_media: HashMap<i64, Vec<media_page::Model>> = HashMap::new();
    for page in all_pages {
        pages_by_media.entry(page.media_id).or_default().push(page);
    }
    let primary_ups = db.primary_ups_for_media_ids(&media_ids).await?;

    let disk_index = if options.layer1_only {
        DiskIndex::default()
    } else {
        let output_dir_owned = output_dir.to_path_buf();
        tokio::task::spawn_blocking(move || DiskIndex::scan(&output_dir_owned))
            .await
            .unwrap_or_default()
    };

    let mut scratch = ReconcileScratch::default();
    preseed_global_layer1_claims(db, output_dir, &mut scratch).await?;

    Ok(reconcile_slice(
        &medias,
        &pages_by_media,
        &primary_ups,
        muxer,
        output_dir,
        &disk_index,
        options,
        &mut scratch,
    )
    .await)
}

/// Reconcile active and inactive `Completed` medias in a single disk scan using default options.
pub async fn reconcile_completed_medias_scoped(
    db: &Db,
    muxer: &dyn Muxer,
    output_dir: &Path,
) -> Result<ScopedReconcileReport> {
    reconcile_completed_medias_scoped_with_options(
        db,
        muxer,
        output_dir,
        ReconcileOptions::default(),
    )
    .await
}

/// Reconcile active and inactive `Completed` (and optionally partial) medias in a single disk scan.
/// Global Layer 1 intact files are pre-claimed across all pages first, then active medias reconcile
/// before inactive medias.
pub async fn reconcile_completed_medias_scoped_with_options(
    db: &Db,
    muxer: &dyn Muxer,
    output_dir: &Path,
    options: ReconcileOptions,
) -> Result<ScopedReconcileReport> {
    let all_medias = db
        .reconcilable_medias(false, options.include_partial_media_pages)
        .await?;
    if all_medias.is_empty() {
        return Ok(ScopedReconcileReport::default());
    }

    let active_ids = db.active_media_ids().await?;
    let mut active_medias = Vec::new();
    let mut inactive_medias = Vec::new();
    for m in all_medias {
        if active_ids.contains(&m.id) {
            active_medias.push(m);
        } else {
            inactive_medias.push(m);
        }
    }

    let all_ids: Vec<i64> = active_medias
        .iter()
        .chain(inactive_medias.iter())
        .map(|m| m.id)
        .collect();
    let all_pages = db.pages_for_media_ids(&all_ids).await?;
    let mut pages_by_media: HashMap<i64, Vec<media_page::Model>> = HashMap::new();
    for page in all_pages {
        pages_by_media.entry(page.media_id).or_default().push(page);
    }
    let primary_ups = db.primary_ups_for_media_ids(&all_ids).await?;

    let disk_index = if options.layer1_only {
        DiskIndex::default()
    } else {
        let output_dir_owned = output_dir.to_path_buf();
        tokio::task::spawn_blocking(move || DiskIndex::scan(&output_dir_owned))
            .await
            .unwrap_or_default()
    };

    let mut scratch = ReconcileScratch::default();
    preseed_global_layer1_claims(db, output_dir, &mut scratch).await?;

    let active = reconcile_slice(
        &active_medias,
        &pages_by_media,
        &primary_ups,
        muxer,
        output_dir,
        &disk_index,
        options,
        &mut scratch,
    )
    .await;
    let inactive = reconcile_slice(
        &inactive_medias,
        &pages_by_media,
        &primary_ups,
        muxer,
        output_dir,
        &disk_index,
        options,
        &mut scratch,
    )
    .await;

    Ok(ScopedReconcileReport { active, inactive })
}

/// Apply a [`ReconcileReport`] to SQLite:
/// - Relinks every `Relocated` page via `db.update_page_local_path`
/// - Surgically resets ONLY `missing_pages` via `db.reset_specific_pages`
/// - Transitions ONLY `Completed` affected medias (and `missing_legacy_ids`) back to
///   `MediaState::Pending` (NEVER mutates `Failed`/`Pending` partial medias' `media.state` and
///   NEVER relinks or resets `ambiguous_pages` / `ambiguous_legacy_ids`!)
pub async fn apply_reconciliation(db: &Db, report: &ReconcileReport) -> Result<ReconcileApplied> {
    let mut applied = ReconcileApplied::default();

    for reloc in &report.relocated {
        db.update_page_local_path(
            reloc.media_id,
            reloc.cid,
            reloc.new_local_path.clone(),
            reloc.file_size,
            reloc.file_inode,
        )
        .await?;
        applied.relinked_pages += 1;
    }

    if !report.missing_pages.is_empty() {
        let pairs: Vec<(i64, i64)> = report
            .missing_pages
            .iter()
            .map(|m| (m.media_id, m.cid))
            .collect();
        applied.reset_pages = db.reset_specific_pages(&pairs).await?;
    }

    for media_id in report.affected_missing_media_ids() {
        db.set_media_state(media_id, MediaState::Pending).await?;
        applied.reset_medias += 1;
    }

    Ok(applied)
}

// =================================================================================================
// Untracked `fav download` Skip Detection (non-recursive depth-1 lazy per-parent-dir cache)
// =================================================================================================

#[derive(Debug, Default)]
struct ShallowDirBucket {
    entries: Vec<DiskEntry>,
    by_bvid: HashMap<String, Vec<usize>>,
    by_aid_prefix: HashMap<i64, Vec<usize>>,
    by_bracket_aid: HashMap<i64, Vec<usize>>,
}

impl ShallowDirBucket {
    fn scan(dir: &Path) -> Self {
        let mut entries = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return Self::default();
        };
        for entry in read_dir.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Strictly non-recursive (depth = 1): skip all directories.
            if ft.is_dir() {
                continue;
            }
            if name.starts_with('.') && !name.starts_with(".fav-ren-") {
                continue;
            }
            let path = entry.path();
            let media_class = classify_media_extension(&path);
            if media_class == MediaClass::NonMedia {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            let (size, inode, dev) = metadata_size_inode_dev(&meta);
            let stem = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let ext_lower = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let ident = parse_file_identity(&stem);
            entries.push(DiskEntry {
                path,
                stem,
                ext_lower,
                media_class,
                size,
                inode,
                dev,
                ident,
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));

        let mut bucket = Self {
            entries,
            ..Default::default()
        };
        for (idx, entry) in bucket.entries.iter().enumerate() {
            if let Some(ref bv) = entry.ident.trailing_bracket_bvid {
                bucket.by_bvid.entry(bv.clone()).or_default().push(idx);
            }
            for bv in &entry.ident.delimited_bvids {
                let list = bucket.by_bvid.entry(bv.clone()).or_default();
                if list.last().copied() != Some(idx) {
                    list.push(idx);
                }
            }
            if let Some((aid, _)) = entry.ident.aid_prefix {
                bucket.by_aid_prefix.entry(aid).or_default().push(idx);
            }
            if let Some(aid) = entry.ident.trailing_bracket_aid {
                bucket.by_bracket_aid.entry(aid).or_default().push(idx);
            }
            for &aid in &entry.ident.bracket_aids {
                let list = bucket.by_bracket_aid.entry(aid).or_default();
                if list.last().copied() != Some(idx) {
                    list.push(idx);
                }
            }
        }
        bucket
    }
}

/// Lazy, non-recursive per-parent-directory index shared across targets in a single `fav download`
/// invocation (supports flat `legacy`/`readable` dirs AND `by-up`'s `<UP>/` subdirs without ever
/// walking arbitrary directory trees).
#[derive(Debug, Default)]
pub struct ShallowDirIndex {
    dirs: tokio::sync::Mutex<HashMap<PathBuf, Arc<ShallowDirBucket>>>,
}

impl ShallowDirIndex {
    async fn get_or_scan(&self, dir: &Path) -> Arc<ShallowDirBucket> {
        let key = dir.to_path_buf();
        {
            let guard = self.dirs.lock().await;
            if let Some(bucket) = guard.get(&key) {
                return bucket.clone();
            }
        }
        let dir_owned = key.clone();
        let scanned = Arc::new(
            tokio::task::spawn_blocking(move || ShallowDirBucket::scan(&dir_owned))
                .await
                .unwrap_or_default(),
        );
        let mut guard = self.dirs.lock().await;
        guard.entry(key).or_insert(scanned).clone()
    }
}

/// Query describing a target page for untracked `fav download` skip detection.
#[derive(Debug, Clone)]
pub struct DownloadSkipQuery<'a> {
    pub aid: i64,
    pub bv_id: &'a str,
    pub up_name: Option<&'a str>,
    pub title: &'a str,
    pub cid: i64,
    pub page: i32,
    pub total_pages: usize,
    pub part: &'a str,
    pub output_dir: &'a Path,
    pub expected_new_path: &'a Path,
    pub expected_legacy_path: &'a Path,
    pub expected_media_class: MediaClass,
    /// When `Some(ext)` (e.g. `--sound-only --audio-format flac` or post-playurl `Copy`), only
    /// files with that exact lowercase extension satisfy the skip check.
    pub required_exact_ext: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadSkipReason {
    ExactCurrentName,
    ExactLegacyName,
    MatchedByIdentity,
    MatchedByContainerTag,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingDownloadMatch {
    pub path: PathBuf,
    pub reason: DownloadSkipReason,
}

/// Detect whether a `fav download` target page already exists on disk without recursing:
/// 1. O(1) `stat` on `expected_new_path` and `expected_legacy_path`.
/// 2. Lazy depth-1 scan of `expected_new_path.parent()` and `output_dir` matching strict
///    `MediaClass` / exact ext + `PrimaryIdentity` + page marker (or 1-file container tag check
///    for markerless/weak/date-prefixed cases).
pub async fn find_existing_download(
    index: &ShallowDirIndex,
    muxer: &dyn Muxer,
    query: &DownloadSkipQuery<'_>,
) -> Option<ExistingDownloadMatch> {
    // Step 1: O(1) exact-path fast checks (zero `read_dir` calls).
    if tokio::fs::metadata(query.expected_new_path)
        .await
        .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        return Some(ExistingDownloadMatch {
            path: query.expected_new_path.to_path_buf(),
            reason: DownloadSkipReason::ExactCurrentName,
        });
    }
    if query.expected_legacy_path != query.expected_new_path
        && tokio::fs::metadata(query.expected_legacy_path)
            .await
            .is_ok_and(|m| m.is_file() && m.len() > 0)
    {
        return Some(ExistingDownloadMatch {
            path: query.expected_legacy_path.to_path_buf(),
            reason: DownloadSkipReason::ExactLegacyName,
        });
    }

    // Step 2: Lazy depth-1 scan of `expected_new_path.parent()` (e.g. `<UP>/` for `by-up`) and
    // `output_dir` root (catches legacy/readable files when style changed or UP/title renamed).
    let mut dirs_to_check: Vec<&Path> = Vec::with_capacity(2);
    if let Some(parent) = query.expected_new_path.parent()
        && !parent.as_os_str().is_empty()
    {
        dirs_to_check.push(parent);
    }
    if !dirs_to_check.contains(&query.output_dir) {
        dirs_to_check.push(query.output_dir);
    }

    let is_multipage = query.total_pages > 1 || query.page > 1;
    let target_bvids = target_bvids_for_media(query.aid, query.bv_id);

    for dir in dirs_to_check {
        let bucket = index.get_or_scan(dir).await;
        let mut candidate_indices: BTreeSet<usize> = BTreeSet::new();
        for bv in &target_bvids {
            if let Some(list) = bucket.by_bvid.get(bv) {
                candidate_indices.extend(list.iter().copied());
            }
        }
        if let Some(list) = bucket.by_aid_prefix.get(&query.aid) {
            candidate_indices.extend(list.iter().copied());
        }
        if let Some(list) = bucket.by_bracket_aid.get(&query.aid) {
            candidate_indices.extend(list.iter().copied());
        }

        for entry_idx in candidate_indices {
            let entry = &bucket.entries[entry_idx];
            if entry.media_class != query.expected_media_class {
                continue;
            }
            if let Some(req_ext) = query.required_exact_ext
                && !entry.ext_lower.eq_ignore_ascii_case(req_ext)
            {
                continue;
            }
            if entry.ident.contradicts_media(query.aid, &target_bvids) {
                continue;
            }

            let via_bv_or_bracket_av = target_bvids.iter().any(|bv| {
                entry.ident.trailing_bracket_bvid.as_deref() == Some(bv.as_str())
                    || entry.ident.delimited_bvids.contains(bv)
            }) || entry.ident.trailing_bracket_aid == Some(query.aid)
                || entry.ident.bracket_aids.contains(&query.aid);

            let mut needs_tag_confirm = false;
            if !via_bv_or_bracket_av
                && let Some((aid, risk)) = entry.ident.aid_prefix
                && aid == query.aid
                && !aid_prefix_corroborated(entry, risk, query.title, None, None)
            {
                needs_tag_confirm = true;
            }

            let pm = evaluate_page_marker_parsed(
                &entry.stem,
                &entry.ident,
                query.page,
                query.part,
                query.title,
                query.up_name,
                is_multipage,
            );

            let mut reject_contradicting_tag = false;
            if !is_multipage {
                if matches!(pm, PageMatchResult::Contradiction(k) if k != query.page) {
                    continue;
                }
            } else {
                match pm {
                    PageMatchResult::StrongMatch => {}
                    // P2-16: same page number with a different part title may belong to a
                    // replaced/reordered CID; probe container tag and reject contradictions.
                    PageMatchResult::CanonicalMatch => {
                        reject_contradicting_tag = true;
                    }
                    PageMatchResult::NoMarker if query.page == 1 => {
                        needs_tag_confirm = true;
                    }
                    PageMatchResult::WeakMatch => {
                        needs_tag_confirm = true;
                    }
                    _ => continue,
                }
            }

            if needs_tag_confirm {
                let raw = muxer.read_comment_tag(&entry.path).await.ok().flatten();
                if raw.as_deref().and_then(parse_comment_tag) == Some((query.aid, query.cid)) {
                    return Some(ExistingDownloadMatch {
                        path: entry.path.clone(),
                        reason: DownloadSkipReason::MatchedByContainerTag,
                    });
                }
                continue;
            }

            if reject_contradicting_tag {
                let raw = muxer.read_comment_tag(&entry.path).await.ok().flatten();
                match raw.as_deref().and_then(parse_comment_tag) {
                    Some((tag_aid, tag_cid)) if tag_aid == query.aid && tag_cid == query.cid => {
                        return Some(ExistingDownloadMatch {
                            path: entry.path.clone(),
                            reason: DownloadSkipReason::MatchedByContainerTag,
                        });
                    }
                    Some(_) => continue,
                    None => {}
                }
            }

            return Some(ExistingDownloadMatch {
                path: entry.path.clone(),
                reason: DownloadSkipReason::MatchedByIdentity,
            });
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        downloader::file_size_and_inode,
        entity::{account, media, media_set, media_up, set, set_account, up},
        muxer::test_support::MockMuxer,
        state::{AccountState, MediaType, SetKind, SetState, UpState},
    };

    fn matches_page_marker(path: &Path, page_num: i32, part: &str) -> bool {
        matches!(
            evaluate_page_marker(path, page_num, part, "", None, true),
            PageMatchResult::StrongMatch
                | PageMatchResult::CanonicalMatch
                | PageMatchResult::WeakMatch
        )
    }

    async fn seed_completed_media(db: &Db, id: i64, bv_id: &str, title: &str) {
        db.upsert_account(account::Model {
            account_id: 1,
            name: "Alice".to_owned(),
            cookies: "SESSDATA=s".to_owned(),
            state: AccountState::Active.to_string(),
            refresh_token: None,
        })
        .await
        .unwrap();
        db.upsert_sets([set::Model {
            set_id: 10,
            name: "Fav".to_owned(),
            count: 1,
            state: SetState::Active.to_string(),
            kind: SetKind::Created.to_string(),
            owner_mid: Some(1),
            sync_complete: true,
            resume_page: None,
        }])
        .await
        .unwrap();
        db.upsert_set_accounts([set_account::Model {
            set_id: 10,
            account_id: 1,
        }])
        .await
        .unwrap();
        db.upsert_medias([media::Model {
            id,
            bv_id: bv_id.to_owned(),
            title: title.to_owned(),
            r#type: MediaType::Video.to_string(),
            state: MediaState::Completed.to_string(),
            retry_count: 0,
            last_error: None,
            updated_at: None,
        }])
        .await
        .unwrap();
        db.upsert_media_sets([media_set::Model { id, set_id: 10 }])
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn layer1_exact_and_layer2_same_disk_inode_rename_relink() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 10, "BV17x411w7KC", "Video 10").await;

        let orig = out_dir.join("10-Video 10.mp4");
        std::fs::write(&orig, b"video payload bytes").unwrap();
        let (size, inode) = file_size_and_inode(&orig);
        db.mark_page_completed(
            10,
            1001,
            1,
            "P1".to_owned(),
            "10-Video 10.mp4".to_owned(),
            size,
            inode,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();

        // Layer 1: exact path present -> 0 drift
        let rep1 = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep1.verified_pages, 1);
        assert!(!rep1.has_drift());

        // Move & rename into a nested subdir with a completely unrelated filename (same inode on Unix)
        let nested = out_dir.join("music/favorites");
        std::fs::create_dir_all(&nested).unwrap();
        let renamed = nested.join("my_custom_clip.mp4");
        std::fs::rename(&orig, &renamed).unwrap();

        #[cfg(unix)]
        {
            let rep2 = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
                .await
                .unwrap();
            assert_eq!(rep2.verified_pages, 0);
            assert_eq!(rep2.relocated.len(), 1);
            assert_eq!(rep2.relocated[0].confidence, MatchConfidence::SameDiskInode);
            assert!(rep2.missing_pages.is_empty());
            assert_eq!(
                rep2.relocated[0].new_local_path,
                "music/favorites/my_custom_clip.mp4"
            );

            let applied = apply_reconciliation(&db, &rep2).await.unwrap();
            assert_eq!(applied.relinked_pages, 1);
            assert_eq!(applied.reset_medias, 0);

            assert_eq!(
                db.get_media(10).await.unwrap().state,
                MediaState::Completed.as_str()
            );
            let pages = db.pages_for_media(10).await.unwrap();
            assert_eq!(
                pages[0].local_path.as_deref(),
                Some("music/favorites/my_custom_clip.mp4")
            );
        }
    }

    #[tokio::test]
    async fn layer3_filename_aid_bvid_and_layer4_cross_disk_tag_relink() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 20, "BV1Q541167Qg", "Clip 20").await;
        seed_completed_media(&db, 30, "BV1xx411c7mD", "Clip 30").await;

        let bv_renamed = out_dir.join("archive/custom_BV1Q541167Qg_saved.mp4");
        std::fs::create_dir_all(bv_renamed.parent().unwrap()).unwrap();
        std::fs::write(&bv_renamed, b"content-20").unwrap();
        db.mark_page_completed(
            20,
            2001,
            1,
            "P1".to_owned(),
            "20-Clip 20.mp4".to_owned(),
            Some(10),
            None,
        )
        .await
        .unwrap();

        let cross_disk = out_dir.join("totally_renamed.mp4");
        let bytes_30 = b"mock-mp4\nfav:aid=30;cid=3001\n";
        std::fs::write(&cross_disk, bytes_30).unwrap();
        db.mark_page_completed(
            30,
            3001,
            1,
            "P1".to_owned(),
            "30-Clip 30.mp4".to_owned(),
            Some(bytes_30.len() as i64),
            Some(999_999_999),
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.relocated.len(), 2);
        assert!(rep.missing_pages.is_empty());

        let applied = apply_reconciliation(&db, &rep).await.unwrap();
        assert_eq!(applied.relinked_pages, 2);
        assert_eq!(applied.reset_medias, 0);
        assert_eq!(
            db.pages_for_media(20).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("archive/custom_BV1Q541167Qg_saved.mp4")
        );
        assert_eq!(
            db.pages_for_media(30).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("totally_renamed.mp4")
        );
    }

    #[tokio::test]
    async fn surgical_multipage_reset_and_legacy_v1_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 40, "BV17x411w7KC", "Multi").await;
        seed_completed_media(&db, 50, "BV1Q541167Qg", "LegacyPresent").await;
        seed_completed_media(&db, 60, "BV1xx411c7mD", "LegacyMissing").await;

        let p1 = out_dir.join("40-Multi(1)-P1.mp4");
        std::fs::write(&p1, b"page1-data").unwrap();
        let (sz1, ino1) = file_size_and_inode(&p1);
        db.mark_page_completed(
            40,
            4001,
            1,
            "P1".to_owned(),
            "40-Multi(1)-P1.mp4".to_owned(),
            sz1,
            ino1,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            40,
            4002,
            2,
            "P2".to_owned(),
            "40-Multi(2)-P2.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        std::fs::write(out_dir.join("50-LegacyPresent.mp4"), b"legacy-ok").unwrap();
        std::fs::create_dir_all(out_dir.join(".fav-tmp")).unwrap();
        std::fs::write(out_dir.join(".fav-tmp/60-LegacyMissing.mp4"), b"ignored").unwrap();
        std::fs::write(out_dir.join("60-LegacyMissing.mp4.part"), b"ignored").unwrap();

        let muxer = MockMuxer::succeeding();

        let scoped =
            reconcile_completed_medias(&db, &muxer, &out_dir, true, Some(&HashSet::from([40])))
                .await
                .unwrap();
        assert_eq!(scoped.verified_pages, 1);
        assert_eq!(scoped.total_checked_legacy, 0);
        assert_eq!(
            scoped.missing_pages,
            vec![MissingPage {
                media_id: 40,
                cid: 4002
            }]
        );
        assert!(scoped.missing_legacy_ids.is_empty());

        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.verified_pages, 1);
        assert_eq!(rep.verified_legacy, 1);
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 40,
                cid: 4002
            }]
        );
        assert_eq!(rep.missing_legacy_ids, vec![60]);

        let applied = apply_reconciliation(&db, &rep).await.unwrap();
        assert_eq!(applied.reset_pages, 1);
        assert_eq!(applied.reset_medias, 2);

        assert_eq!(
            db.get_media(40).await.unwrap().state,
            MediaState::Pending.as_str()
        );
        let m40_pages = db.pages_for_media(40).await.unwrap();
        assert_eq!(m40_pages[0].state, MediaPageState::Completed.as_str());
        assert_eq!(m40_pages[1].state, MediaPageState::Pending.as_str());

        assert_eq!(
            db.get_media(50).await.unwrap().state,
            MediaState::Completed.as_str()
        );
        assert_eq!(
            db.get_media(60).await.unwrap().state,
            MediaState::Pending.as_str()
        );
    }

    #[tokio::test]
    async fn scoped_reconcile_partitions_active_and_inactive_in_single_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 10, "BV17x411w7KC", "ActivePresent").await;
        db.upsert_sets([set::Model {
            set_id: 20,
            name: "InactiveFav".to_owned(),
            count: 2,
            state: SetState::Inactive.to_string(),
            kind: SetKind::Created.to_string(),
            owner_mid: Some(1),
            sync_complete: true,
            resume_page: None,
        }])
        .await
        .unwrap();
        db.upsert_set_accounts([set_account::Model {
            set_id: 20,
            account_id: 1,
        }])
        .await
        .unwrap();
        db.upsert_medias([
            media::Model {
                id: 20,
                bv_id: "BV1Q541167Qg".to_owned(),
                title: "InactiveMissingLegacy".to_owned(),
                r#type: MediaType::Video.to_string(),
                state: MediaState::Completed.to_string(),
                retry_count: 0,
                last_error: None,
                updated_at: None,
            },
            media::Model {
                id: 30,
                bv_id: "BV1xx411c7mD".to_owned(),
                title: "InactivePresentLegacy".to_owned(),
                r#type: MediaType::Video.to_string(),
                state: MediaState::Completed.to_string(),
                retry_count: 0,
                last_error: None,
                updated_at: None,
            },
        ])
        .await
        .unwrap();
        db.upsert_media_sets([
            media_set::Model { id: 20, set_id: 20 },
            media_set::Model { id: 30, set_id: 20 },
        ])
        .await
        .unwrap();

        std::fs::write(out_dir.join("10-ActivePresent.mp4"), b"active").unwrap();
        std::fs::write(out_dir.join("30-InactivePresentLegacy.mp4"), b"inactive").unwrap();

        let muxer = MockMuxer::succeeding();
        let scoped = reconcile_completed_medias_scoped(&db, &muxer, &out_dir)
            .await
            .unwrap();
        let direct_active = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        assert_eq!(scoped.active.total_checked(), direct_active.total_checked());
        assert_eq!(
            scoped.active.total_verified(),
            direct_active.total_verified()
        );
        assert!(!scoped.active.has_drift());
        assert_eq!(scoped.active.verified_legacy, 1);

        assert_eq!(scoped.inactive.verified_legacy, 1);
        assert_eq!(scoped.inactive.missing_legacy_ids, vec![20]);
    }

    #[test]
    fn matches_page_marker_prefers_canonical_markers_and_supports_custom_renames() {
        assert!(matches_page_marker(
            Path::new("100-Clip (2)(1)-P1.mp4"),
            1,
            "P1"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Clip (2)(1)-P1.mp4"),
            2,
            "P1"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Clip (2)(1)-P1.mp4"),
            3,
            "P1"
        ));

        assert!(matches_page_marker(
            Path::new("100-Rust Tutorial(1)-Lecture (2024).mp4"),
            1,
            "Lecture (2024)"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Rust Tutorial(1)-Lecture (2024).mp4"),
            2024,
            "Lecture (2024)"
        ));
        assert!(matches_page_marker(
            Path::new("100-Rust Tutorial(1)-Lecture (2024) edited.mp4"),
            1,
            "Lecture (2024)"
        ));

        assert!(matches_page_marker(
            Path::new("100-Course(1)-Part (2).mp4"),
            1,
            "Part (2)"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Course(1)-Part (2).mp4"),
            2,
            "Part (2)"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Course(1)-Part (2).mp4"),
            2,
            "Other Part"
        ));

        assert!(matches_page_marker(
            Path::new("100-Clip(1)-Part (2)-Draft.mp4"),
            1,
            "Part (2)-Draft"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Clip(1)-Part (2)-Draft.mp4"),
            2,
            "Part (2)-Draft"
        ));
        assert!(matches_page_marker(
            Path::new("100-Clip(1)-Part (2)-Edited.mp4"),
            1,
            "Part (2)-Draft"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Clip(1)-Part (2)-Edited.mp4"),
            2,
            "Part (2)-Draft"
        ));

        assert!(matches_page_marker(
            Path::new("100-Title(1)-VeryLongPart.mp4"),
            1,
            "VeryLongPartNameThatWasTruncated"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Title(1)-VeryLongPart.mp4"),
            2,
            "VeryLongPartNameThatWasTruncated"
        ));

        assert!(matches_page_marker(Path::new("100-Clip (2)(1).mp4"), 1, ""));
        assert!(!matches_page_marker(
            Path::new("100-Clip (2)(1).mp4"),
            2,
            ""
        ));

        assert!(matches_page_marker(
            Path::new("100-Season (2)-Live(1)-P1.mp4"),
            1,
            "P1"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Season (2)-Live(1)-P1.mp4"),
            2,
            "P1"
        ));

        assert!(matches_page_marker(
            Path::new("season (2)/100-Clip (2)(12)-P12.mp4"),
            12,
            "P12"
        ));
        assert!(!matches_page_marker(
            Path::new("season (2)/100-Clip (2)(12)-P12.mp4"),
            2,
            "P12"
        ));

        assert!(matches_page_marker(
            Path::new("100-测试 (2)(1)-第一集.mp4"),
            1,
            "第一集"
        ));
        assert!(!matches_page_marker(
            Path::new("100-测试 (2)(1)-第一集.mp4"),
            2,
            "第一集"
        ));

        assert!(matches_page_marker(
            Path::new("custom_(2)_edited.mp4"),
            2,
            "P2"
        ));
        assert!(!matches_page_marker(
            Path::new("custom_(2)_edited.mp4"),
            1,
            "P1"
        ));

        assert!(!matches_page_marker(
            Path::new("100-Clip (0)-P1.mp4"),
            0,
            "P1"
        ));
        assert!(!matches_page_marker(
            Path::new("100-Clip (0)-P1.mp4"),
            1,
            "P1"
        ));
        assert!(!matches_page_marker(Path::new("100-Clip.mp4"), 1, "P1"));
    }

    #[tokio::test]
    async fn layer3_multipage_reconcile_ignores_parenthesized_numbers_in_title() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        let moved_dir = out_dir.join("moved");
        std::fs::create_dir_all(&moved_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 100, "BV17x411w7KC", "Clip (2)").await;
        seed_completed_media(&db, 101, "BV1Q541167Qg", "Clip (1)").await;
        seed_completed_media(&db, 102, "BV1xx411c7mD", "Clip (2)").await;

        std::fs::write(moved_dir.join("100-Clip (2)(1)-P1.mp4"), b"m100-p1").unwrap();
        db.mark_page_completed(
            100,
            1001,
            1,
            "P1".to_owned(),
            "old/100-Clip (2)(1)-P1.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            100,
            1002,
            2,
            "P2".to_owned(),
            "old/100-Clip (2)(2)-P2.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        std::fs::write(moved_dir.join("101-Clip (1)(2)-P2.mp4"), b"m101-p2").unwrap();
        db.mark_page_completed(
            101,
            1101,
            1,
            "P1".to_owned(),
            "old/101-Clip (1)(1)-P1.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            101,
            1102,
            2,
            "P2".to_owned(),
            "old/101-Clip (1)(2)-P2.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        std::fs::write(moved_dir.join("102-Clip (2)(1).mp4"), b"m102-p1").unwrap();
        db.mark_page_completed(
            102,
            1202,
            2,
            "P2".to_owned(),
            "old/102-Clip (2)(2).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        assert_eq!(rep.relocated.len(), 2);
        assert!(rep.relocated.iter().any(|r| {
            r.media_id == 100 && r.cid == 1001 && r.new_local_path == "moved/100-Clip (2)(1)-P1.mp4"
        }));
        assert!(rep.relocated.iter().any(|r| {
            r.media_id == 101 && r.cid == 1102 && r.new_local_path == "moved/101-Clip (1)(2)-P2.mp4"
        }));

        let missing: HashSet<MissingPage> = rep.missing_pages.iter().copied().collect();
        assert_eq!(
            missing,
            HashSet::from([
                MissingPage {
                    media_id: 100,
                    cid: 1002
                },
                MissingPage {
                    media_id: 101,
                    cid: 1101
                },
                MissingPage {
                    media_id: 102,
                    cid: 1202
                },
            ])
        );
    }

    #[tokio::test]
    async fn layer3_multipage_reconcile_handles_parenthesized_numbers_in_part_name() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        let moved_dir = out_dir.join("moved");
        std::fs::create_dir_all(&moved_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 200, "BV17x411w7KC", "Rust Tutorial").await;
        seed_completed_media(&db, 201, "BV1Q541167Qg", "Course").await;

        std::fs::write(
            moved_dir.join("200-Rust Tutorial(1)-Lecture (2024).mp4"),
            b"m200-p1",
        )
        .unwrap();
        db.mark_page_completed(
            200,
            2001,
            1,
            "Lecture (2024)".to_owned(),
            "old/200-Rust Tutorial(1)-Lecture (2024).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            200,
            2002,
            2,
            "Lecture (2025)".to_owned(),
            "old/200-Rust Tutorial(2)-Lecture (2025).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        std::fs::write(moved_dir.join("201-Course(1)-Part (2).mp4"), b"m201-p1").unwrap();
        db.mark_page_completed(
            201,
            2101,
            1,
            "Part (2)".to_owned(),
            "old/201-Course(1)-Part (2).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            201,
            2102,
            2,
            "Part (3)".to_owned(),
            "old/201-Course(2)-Part (3).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        assert_eq!(rep.relocated.len(), 2);
        assert!(rep.relocated.iter().any(|r| {
            r.media_id == 200
                && r.cid == 2001
                && r.new_local_path == "moved/200-Rust Tutorial(1)-Lecture (2024).mp4"
        }));
        assert!(rep.relocated.iter().any(|r| {
            r.media_id == 201
                && r.cid == 2101
                && r.new_local_path == "moved/201-Course(1)-Part (2).mp4"
        }));

        let missing: HashSet<MissingPage> = rep.missing_pages.iter().copied().collect();
        assert_eq!(
            missing,
            HashSet::from([
                MissingPage {
                    media_id: 200,
                    cid: 2002
                },
                MissingPage {
                    media_id: 201,
                    cid: 2102
                },
            ])
        );
    }

    // =============================================================================================
    // Phase 2 Comprehensive FP/FN Balance, Naming Compatibility & Edge-Case Tests
    // =============================================================================================

    #[test]
    fn page_marker_engine_handles_readable_p_markers_adversarial_tokens_up_masking_and_suffix() {
        // Readable & by-up P01 / P001 / P1 / deduped part / conflict suffix ` (2)`
        assert_eq!(
            evaluate_page_marker(
                Path::new("影视飓风 - 摄影教程 - P01 曝光三要素 [BV17x411w7KC].mp4"),
                1,
                "曝光三要素",
                "摄影教程",
                Some("影视飓风"),
                true
            ),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("影视飓风 - 摄影教程 - P01 曝光三要素 [BV17x411w7KC] (2).mp4"),
                1,
                "曝光三要素",
                "摄影教程",
                Some("影视飓风"),
                true
            ),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("影视飓风 - 摄影教程 - P003 构图 [BV17x411w7KC].mp4"),
                3,
                "构图",
                "摄影教程",
                Some("影视飓风"),
                true
            ),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("影视飓风 - 摄影教程 - P01 [BV17x411w7KC].mp4"),
                1,
                "P1",
                "摄影教程",
                Some("影视飓风"),
                true
            ),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("影视飓风 - 摄影教程 - P01 [BV17x411w7KC].mp4"),
                1,
                "摄影教程",
                "摄影教程",
                Some("影视飓风"),
                true
            ),
            PageMatchResult::StrongMatch
        );

        // Adversarial non-markers in single-page titles MUST NOT trigger Contradiction or page match
        for title in [
            "1080P 60帧演示",
            "720p60 实测",
            "MP4 转码教程",
            "MP3 音质对比",
            "P2P 网络原理",
            "P5R 流程攻略",
            "P3R 全结局",
            "华为P60评测",
            "Lecture Part 2",
            "Lecture (2024)",
            "P5 评测",
        ] {
            let fname = format!("张三 - {title} [BV17x411w7KC].mp4");
            let res = evaluate_page_marker(Path::new(&fname), 1, title, title, Some("张三"), false);
            assert!(
                !matches!(res, PageMatchResult::Contradiction(_)),
                "single-page title '{title}' triggered contradiction: {res:?}"
            );
            // Must NOT falsely match page 2 or page 5 or page 60!
            for bad_page in [2, 3, 4, 5, 60] {
                let mp_res = evaluate_page_marker(
                    Path::new(&fname),
                    bad_page,
                    "OtherPart",
                    title,
                    Some("张三"),
                    true,
                );
                assert!(
                    !matches!(
                        mp_res,
                        PageMatchResult::StrongMatch
                            | PageMatchResult::CanonicalMatch
                            | PageMatchResult::WeakMatch
                    ),
                    "title '{title}' falsely matched page {bad_page}: {mp_res:?}"
                );
            }
        }

        // UP name containing `P2` or `Studio - P2` MUST be masked (`#9` item 4)!
        assert_eq!(
            evaluate_page_marker(
                Path::new("P2 - Vlog [BV17x411w7KC].mp4"),
                1,
                "Vlog",
                "Vlog",
                Some("P2"),
                false
            ),
            PageMatchResult::NoMarker
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("Studio - P2 - Vlog [BV17x411w7KC].mp4"),
                1,
                "Vlog",
                "Vlog",
                Some("Studio - P2"),
                false
            ),
            PageMatchResult::NoMarker
        );
        // Even with `up_name = None`, structural masking before `" - Vlog"` still masks `P2`!
        assert_eq!(
            evaluate_page_marker(
                Path::new("Studio - P2 - Vlog [BV17x411w7KC].mp4"),
                1,
                "Vlog",
                "Vlog",
                None,
                false
            ),
            PageMatchResult::NoMarker
        );

        // `UP - Clip (2) - P01 Intro [BV...].mp4`: MUST match P1, MUST contradict P2 (never fall back to `(2)`!)
        assert_eq!(
            evaluate_page_marker(
                Path::new("UP - Clip (2) - P01 Intro [BV17x411w7KC].mp4"),
                1,
                "Intro",
                "Clip (2)",
                Some("UP"),
                true
            ),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("UP - Clip (2) - P01 Intro [BV17x411w7KC].mp4"),
                2,
                "Outro",
                "Clip (2)",
                Some("UP"),
                true
            ),
            PageMatchResult::Contradiction(1)
        );

        // Part containing ` - P02`: exact part match picks P01!
        assert_eq!(
            evaluate_page_marker(
                Path::new("UP - 攻略 - P01 支线 - P02 联动 [BV17x411w7KC].mp4"),
                1,
                "支线 - P02 联动",
                "攻略",
                Some("UP"),
                true
            ),
            PageMatchResult::StrongMatch
        );

        // Single-page DB row MUST contradict explicit `P02` file!
        assert_eq!(
            evaluate_page_marker(
                Path::new("UP - 普通视频 - P02 续集 [BV17x411w7KC].mp4"),
                1,
                "普通视频",
                "普通视频",
                Some("UP"),
                false
            ),
            PageMatchResult::Contradiction(2)
        );
    }

    #[tokio::test]
    async fn identity_strictness_blocks_dates_leading_zeros_case_folded_bvid_and_reaction_theft() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 1, "BV1xx411c7m9", "Real Av1").await;
        seed_completed_media(&db, 2024, "BV12x411w7AB", "Real Av2024").await;
        seed_completed_media(&db, 20260101, "BV1xW411y7ZZ", "Real Av20260101").await;
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Target Video").await;
        // Placeholder `bv_id = "av455017605"` should match `[BV1Q541167Qg]` via `aid_to_bvid`!
        seed_completed_media(&db, 455_017_605, "av455017605", "Healed Placeholder").await;

        for (mid, cid, lp) in [
            (1, 11, "1-Real Av1.mp4"),
            (2024, 24, "2024-Real Av2024.mp4"),
            (20260101, 26, "20260101-Real Av20260101.mp4"),
            (170_001, 1701, "170001-Target Video.mp4"),
            (455_017_605, 4551, "455017605-Healed Placeholder.mp4"),
        ] {
            db.mark_page_completed(
                mid,
                cid,
                1,
                "P1".to_owned(),
                lp.to_owned(),
                Some(9999),
                None,
            )
            .await
            .unwrap();
        }

        // Traps on disk that MUST NOT match:
        std::fs::write(out_dir.join("01-intro.mp4"), b"leading-zero").unwrap();
        std::fs::write(out_dir.join("2024-05-01-meeting.mp4"), b"date-yyyy-mm-dd").unwrap();
        std::fs::write(out_dir.join("2024(1).mp4"), b"paren-sep").unwrap();
        std::fs::write(out_dir.join("20260101-my_vacation.mp4"), b"date-yyyymmdd").unwrap();
        // Case-flipped BV (`BV17x411w7kc` != `BV17x411w7KC`) and embedded BV without boundaries:
        std::fs::write(
            out_dir.join("UP - WrongCase [BV17x411w7kc].mp4"),
            b"badcase",
        )
        .unwrap();
        std::fs::write(out_dir.join("xxxBV17x411w7KC999.mp4"), b"noboundary").unwrap();
        // Reaction video referencing BV17x411w7KC in title but owned by BV1Q541167Qg (455017605)!
        std::fs::write(
            out_dir.join("UP - 回复BV17x411w7KC的质疑 [BV1Q541167Qg].mp4"),
            b"reaction",
        )
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        // ONLY 455_017_605 matches the reaction video via `aid_to_bvid(455017605) == BV1Q541167Qg`!
        assert_eq!(rep.relocated.len(), 1, "relocated: {:?}", rep.relocated);
        assert_eq!(rep.relocated[0].media_id, 455_017_605);
        assert_eq!(
            rep.relocated[0].new_local_path,
            "UP - 回复BV17x411w7KC的质疑 [BV1Q541167Qg].mp4"
        );

        let missing_ids: BTreeSet<i64> = rep.missing_pages.iter().map(|m| m.media_id).collect();
        assert_eq!(missing_ids, BTreeSet::from([1, 2024, 20260101, 170_001]));
    }

    #[tokio::test]
    async fn ignores_sidecars_and_dotfiles_allows_fav_ren_and_enforces_media_class() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "VideoTrack").await;
        seed_completed_media(&db, 455_017_605, "BV1Q541167Qg", "AudioTrack").await;
        seed_completed_media(&db, 2, "BV1xx411c7mD", "StagedCrash").await;

        db.mark_page_completed(
            170_001,
            101,
            1,
            "P1".to_owned(),
            "old/170001-VideoTrack.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            455_017_605,
            201,
            1,
            "P1".to_owned(),
            "old/455017605-AudioTrack.m4a".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            2,
            301,
            1,
            "P1".to_owned(),
            "old/2-StagedCrash.mp4".to_owned(),
            Some(29),
            None,
        )
        .await
        .unwrap();

        // Sidecars & macOS AppleDouble sorting BEFORE `.mp4`, plus cross-class audio for video & video for audio:
        std::fs::write(
            out_dir.join("._UP - VideoTrack [BV17x411w7KC].mp4"),
            b"appledouble",
        )
        .unwrap();
        std::fs::write(out_dir.join("170001-VideoTrack.ass"), b"subs").unwrap();
        std::fs::write(out_dir.join("170001-VideoTrack.jpg"), b"thumb").unwrap();
        std::fs::write(out_dir.join("170001-VideoTrack.nfo"), b"nfo").unwrap();
        std::fs::write(out_dir.join("170001-VideoTrack.m4a"), b"wrong-class-audio").unwrap();
        // Genuine remuxed video (.mkv) for 170_001:
        std::fs::write(
            out_dir.join("UP - VideoTrack [BV17x411w7KC].mkv"),
            b"real-mkv",
        )
        .unwrap();

        // AudioTrack (455_017_605) has ONLY a `.mp4` (wrong class) -> MUST be Missing!
        std::fs::write(
            out_dir.join("UP - AudioTrack [BV1Q541167Qg].mp4"),
            b"wrong-class-video",
        )
        .unwrap();

        // Crash-staged `.fav-ren-123-0.mp4` MUST be visible to reconcile (`#9` item 1)!
        let staged = out_dir.join(".fav-ren-123-0.mp4");
        let staged_bytes = b"mock-mp4\nfav:aid=2;cid=301\n";
        std::fs::write(&staged, staged_bytes).unwrap();
        // Update expected size for staged file:
        db.update_page_local_path(
            2,
            301,
            "old/2-StagedCrash.mp4".to_owned(),
            Some(staged_bytes.len() as i64),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        assert_eq!(rep.relocated.len(), 2, "relocated: {:?}", rep.relocated);
        assert!(rep.relocated.iter().any(|r| {
            r.media_id == 170_001 && r.new_local_path == "UP - VideoTrack [BV17x411w7KC].mkv"
        }));
        assert!(
            rep.relocated
                .iter()
                .any(|r| { r.media_id == 2 && r.new_local_path == ".fav-ren-123-0.mp4" })
        );
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 455_017_605,
                cid: 201
            }]
        );
    }

    #[tokio::test]
    async fn single_to_multipage_evolution_and_ambiguous_refusal_and_remux_tag_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(out_dir.join("copy1")).unwrap();
        std::fs::create_dir_all(out_dir.join("copy2")).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        // 1. Single-page -> multi-page evolution (media 170_001): P1 had single-page local_path!
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Evolved").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-Evolved.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1002,
            2,
            "Bonus".to_owned(),
            "old/170001-Evolved(2)-Bonus.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        std::fs::write(
            out_dir.join("UP - Evolved [BV17x411w7KC].mp4"),
            b"p1-untagged",
        )
        .unwrap();
        std::fs::write(
            out_dir.join("UP - Evolved - P02 Bonus [BV17x411w7KC].mp4"),
            b"p2-data",
        )
        .unwrap();

        // 2. Ambiguous duplicate copies (media 455_017_605): two identical copies in copy1/ & copy2/
        seed_completed_media(&db, 455_017_605, "BV1Q541167Qg", "Duplicated").await;
        db.mark_page_completed(
            455_017_605,
            2001,
            1,
            "P1".to_owned(),
            "old/455017605-Duplicated.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        std::fs::write(
            out_dir.join("copy1/UP - Duplicated [BV1Q541167Qg].mp4"),
            b"dup",
        )
        .unwrap();
        std::fs::write(
            out_dir.join("copy2/UP - Duplicated [BV1Q541167Qg].mp4"),
            b"dup",
        )
        .unwrap();

        // 3. Remuxed + renamed file (media 2): size changed from 100 -> 34 bytes, tag preserved!
        seed_completed_media(&db, 2, "BV1xx411c7mD", "Remuxed").await;
        db.mark_page_completed(
            2,
            3001,
            1,
            "P1".to_owned(),
            "old/2-Remuxed.mp4".to_owned(),
            Some(100_000),
            None,
        )
        .await
        .unwrap();
        std::fs::write(
            out_dir.join("completely_different_name.mkv"),
            b"mock-mp4\nfav:aid=2;cid=3001\n",
        )
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        // Media 170_001 P1 (single-page provenance) & P2 (CanonicalP), plus Media 2 (Stage 4b remux tag)
        assert_eq!(rep.relocated.len(), 3, "relocated: {:?}", rep.relocated);
        assert!(
            rep.relocated
                .iter()
                .any(|r| r.media_id == 170_001 && r.cid == 1001)
        );
        assert!(
            rep.relocated
                .iter()
                .any(|r| r.media_id == 170_001 && r.cid == 1002)
        );
        assert!(rep.relocated.iter().any(|r| {
            r.media_id == 2
                && r.cid == 3001
                && r.confidence == MatchConfidence::ContainerTag
                && r.new_local_path == "completely_different_name.mkv"
        }));

        // Media 455_017_605 MUST be Ambiguous (neither relocated nor missing!)
        assert_eq!(rep.ambiguous_pages.len(), 1);
        assert_eq!(rep.ambiguous_pages[0].media_id, 455_017_605);
        assert_eq!(
            rep.ambiguous_pages[0].reason,
            AmbiguityReason::MultipleMatchingFiles
        );
        assert_eq!(rep.ambiguous_pages[0].candidates.len(), 2);
        assert!(rep.missing_pages.is_empty());

        // `apply_reconciliation` MUST NOT touch ambiguous media 455_017_605!
        let applied = apply_reconciliation(&db, &rep).await.unwrap();
        assert_eq!(applied.relinked_pages, 3);
        assert_eq!(applied.reset_pages, 0);
        assert_eq!(applied.reset_medias, 0);
        assert_eq!(
            db.get_media(455_017_605).await.unwrap().state,
            MediaState::Completed.as_str()
        );
        assert_eq!(
            db.pages_for_media(455_017_605).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("old/455017605-Duplicated.mp4")
        );
    }

    #[tokio::test]
    async fn partial_failed_media_reconciles_pages_without_resurrecting_media_state() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "PartialMulti").await;
        db.record_media_failure(170_001, "HTTP 503 on P3")
            .await
            .unwrap();

        // P1 renamed on disk; P2 deleted on disk; P3 Failed.
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "Part1".to_owned(),
            "old/170001-PartialMulti(1)-Part1.mp4".to_owned(),
            Some(10),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1002,
            2,
            "Part2".to_owned(),
            "old/170001-PartialMulti(2)-Part2.mp4".to_owned(),
            Some(10),
            None,
        )
        .await
        .unwrap();
        db.mark_page_failed(170_001, 1003, 3, "Part3".to_owned())
            .await
            .unwrap();

        std::fs::write(
            out_dir.join("Alice - PartialMulti - P01 Part1 [BV17x411w7KC].mp4"),
            b"p1-content",
        )
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                include_partial_media_pages: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(rep.relocated.len(), 1);
        assert_eq!(rep.missing_pages.len(), 1);
        assert!(rep.affected_missing_media_ids().is_empty());

        let applied = apply_reconciliation(&db, &rep).await.unwrap();
        assert_eq!(applied.relinked_pages, 1);
        assert_eq!(applied.reset_pages, 1);
        assert_eq!(applied.reset_medias, 0);

        // Media stays Failed with last_error intact (`#9` item 2)!
        let m = db.get_media(170_001).await.unwrap();
        assert_eq!(m.state, MediaState::Failed.as_str());
        assert_eq!(m.last_error.as_deref(), Some("HTTP 503 on P3"));

        let pages = db.pages_for_media(170_001).await.unwrap();
        assert_eq!(
            pages[0].local_path.as_deref(),
            Some("Alice - PartialMulti - P01 Part1 [BV17x411w7KC].mp4")
        );
        assert_eq!(pages[1].state, MediaPageState::Pending.as_str());
        assert_eq!(pages[2].state, MediaPageState::Failed.as_str());
    }

    #[tokio::test]
    async fn legacy_multipage_partitions_distinct_pages_and_flags_duplicates_ambiguous() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "LegacyMulti").await;
        seed_completed_media(&db, 455_017_605, "BV1Q541167Qg", "LegacyDup").await;

        // 170_001: 2 distinct canonical pages + an audio file -> video preferred, both pages claimed!
        std::fs::write(out_dir.join("170001-LegacyMulti(1)-A.mp4"), b"p1").unwrap();
        std::fs::write(out_dir.join("170001-LegacyMulti(2)-B.mp4"), b"p2").unwrap();
        std::fs::write(out_dir.join("170001-LegacyMulti(1)-A.m4a"), b"a1").unwrap();

        // 455_017_605: 2 duplicate markerless files -> ambiguous_legacy_ids!
        std::fs::create_dir_all(out_dir.join("sub")).unwrap();
        std::fs::write(out_dir.join("455017605-LegacyDup.mp4"), b"d1").unwrap();
        std::fs::write(out_dir.join("sub/455017605-LegacyDup.mp4"), b"d2").unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();

        assert_eq!(rep.verified_legacy, 1);
        assert_eq!(rep.matched_legacy.len(), 1);
        assert_eq!(rep.matched_legacy[0].media_id, 170_001);
        assert_eq!(
            rep.matched_legacy[0].paths,
            vec!["170001-LegacyMulti(1)-A.mp4", "170001-LegacyMulti(2)-B.mp4"]
        );
        assert_eq!(rep.ambiguous_legacy_ids.len(), 1);
        assert_eq!(rep.ambiguous_legacy_ids[0].0, 455_017_605);
        assert!(rep.missing_legacy_ids.is_empty());
    }

    #[tokio::test]
    async fn layer4_budget_cap_enforced_and_deep_overrides_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "HiddenTarget").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-HiddenTarget.mp4".to_owned(),
            Some(50_000_000),
            None,
        )
        .await
        .unwrap();

        // Create 10 unrelated media files + 1 renamed target (sorts last alphabetically: `zzz.mp4`).
        for i in 0..10 {
            std::fs::write(out_dir.join(format!("unrelated_{i:02}.mp4")), b"nope").unwrap();
        }
        std::fs::write(
            out_dir.join("zzz_renamed.mp4"),
            b"mock-mp4\nfav:aid=170001;cid=1001\n",
        )
        .unwrap();

        let muxer = MockMuxer::succeeding();
        // Tight cap (`full_probe_threshold = 2, max_tag_probes = 3`): misses `zzz_renamed.mp4` and sets budget flag!
        let capped = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                full_probe_threshold: 2,
                max_tag_probes: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(capped.tag_probe_budget_exceeded);
        assert!(capped.tag_probes_performed <= 3);
        assert!(
            capped.missing_pages.is_empty(),
            "budget-capped unresolved page must NOT be classified as missing: {:?}",
            capped.missing_pages
        );
        assert_eq!(
            capped.unverified_pages,
            vec![MissingPage {
                media_id: 170_001,
                cid: 1001,
            }]
        );

        // Applying the capped reconciliation MUST preserve Completed state and metadata
        // (`local_path`, `file_size`, `file_inode`) so a follow-up `--deep` run can recover it!
        let applied = apply_reconciliation(&db, &capped).await.unwrap();
        assert_eq!(applied.reset_pages, 0);
        assert_eq!(applied.reset_medias, 0);
        assert_eq!(
            db.get_media(170_001).await.unwrap().state,
            MediaState::Completed.as_str()
        );
        let preserved = &db.pages_for_media(170_001).await.unwrap()[0];
        assert_eq!(preserved.state, MediaPageState::Completed.as_str());
        assert_eq!(
            preserved.local_path.as_deref(),
            Some("old/170001-HiddenTarget.mp4")
        );
        assert_eq!(preserved.file_size, Some(50_000_000));

        // Follow-up `deep: true` ignores cap and recovers `zzz_renamed.mp4`!
        let deep = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                full_probe_threshold: 2,
                max_tag_probes: 3,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(!deep.tag_probe_budget_exceeded);
        assert!(deep.unverified_pages.is_empty());
        assert_eq!(deep.relocated.len(), 1);
        assert_eq!(deep.relocated[0].new_local_path, "zzz_renamed.mp4");
        assert_eq!(
            deep.relocated[0].new_full_path,
            out_dir.join("zzz_renamed.mp4")
        );
    }

    #[tokio::test]
    async fn global_layer1_preclaim_prevents_scoped_active_recheck_stealing_inactive_file() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "ActiveMissing").await;
        // Inactive set 20 with an intact file whose title happens to mention BV17x411w7KC
        db.upsert_sets([set::Model {
            set_id: 20,
            name: "Inactive".to_owned(),
            count: 1,
            state: SetState::Inactive.to_string(),
            kind: SetKind::Created.to_string(),
            owner_mid: Some(1),
            sync_complete: true,
            resume_page: None,
        }])
        .await
        .unwrap();
        db.upsert_set_accounts([set_account::Model {
            set_id: 20,
            account_id: 1,
        }])
        .await
        .unwrap();
        db.upsert_medias([media::Model {
            id: 455_017_605,
            bv_id: "BV1Q541167Qg".to_owned(),
            title: "Comment on BV17x411w7KC".to_owned(),
            r#type: MediaType::Video.to_string(),
            state: MediaState::Completed.to_string(),
            retry_count: 0,
            last_error: None,
            updated_at: None,
        }])
        .await
        .unwrap();
        db.upsert_media_sets([media_set::Model {
            id: 455_017_605,
            set_id: 20,
        }])
        .await
        .unwrap();

        // Active 170_001 is missing on disk; Inactive 455_017_605 is intact at custom name with BV17x411w7KC!
        let inactive_file = out_dir.join("note_BV17x411w7KC.mp4");
        std::fs::write(&inactive_file, b"inactive-owned").unwrap();
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "170001-ActiveMissing.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            455_017_605,
            2001,
            1,
            "P1".to_owned(),
            "note_BV17x411w7KC.mp4".to_owned(),
            Some(14),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep.relocated.is_empty(),
            "active missing media must NEVER steal inactive intact file: {:?}",
            rep.relocated
        );
        assert_eq!(rep.missing_pages.len(), 1);
    }

    #[tokio::test]
    async fn up_name_from_db_masks_p_token_during_reconcile() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Vlog").await;
        db.upsert_ups([up::Model {
            up_id: 77,
            name: "P2".to_owned(),
            state: UpState::Inactive.to_string(),
            sync_complete: false,
            resume_page: None,
        }])
        .await
        .unwrap();
        db.upsert_owner_media_ups([media_up::Model {
            id: 170_001,
            up_id: 77,
            from_up_feed: false,
            is_owner: true,
        }])
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "Vlog".to_owned(),
            "old/170001-Vlog.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        std::fs::write(out_dir.join("P2 - Vlog [BV17x411w7KC].mp4"), b"data").unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.relocated.len(), 1);
        assert_eq!(
            rep.relocated[0].new_local_path,
            "P2 - Vlog [BV17x411w7KC].mp4"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn layer2_rejects_reused_inode_with_different_size_and_no_matching_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "DeletedVideo").await;

        let unrelated = out_dir.join("completely_unrelated_movie.mp4");
        std::fs::write(&unrelated, b"small").unwrap();
        let (_, reused_ino) = file_size_and_inode(&unrelated);

        // Simulate DB row whose original 50MB file was deleted and its inode was reused by `unrelated`.
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "170001-DeletedVideo.mp4".to_owned(),
            Some(50_000_000),
            reused_ino,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep.relocated.is_empty(),
            "reused inode with mismatched size and no tag must NOT relink"
        );
        assert_eq!(rep.missing_pages.len(), 1);
    }

    #[tokio::test]
    async fn shallow_download_skip_supports_legacy_up_rename_by_up_media_class_and_non_recursion() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("dl");
        std::fs::create_dir_all(out_dir.join("Alice")).unwrap();
        std::fs::create_dir_all(out_dir.join("deep/nested")).unwrap();

        let muxer = MockMuxer::succeeding();
        let idx = ShallowDirIndex::default();

        // 1. Existing legacy file in output_dir skipped when querying readable path
        let legacy_file = out_dir.join("170001-Title.mp4");
        std::fs::write(&legacy_file, b"v").unwrap();
        let m1 = find_existing_download(
            &idx,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("Alice"),
                title: "Title",
                cid: 1001,
                page: 1,
                total_pages: 1,
                part: "P1",
                output_dir: &out_dir,
                expected_new_path: &out_dir.join("Alice - Title [BV17x411w7KC].mp4"),
                expected_legacy_path: &legacy_file,
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(m1.reason, DownloadSkipReason::ExactLegacyName);

        // 2. `by-up` subdir (`Alice/`): old title inside `Alice/` skipped, audio `.m4a` does NOT skip video!
        let by_up_old = out_dir.join("Alice/Old Title [BV1Q541167Qg].mp4");
        std::fs::write(&by_up_old, b"v2").unwrap();
        let m2 = find_existing_download(
            &idx,
            &muxer,
            &DownloadSkipQuery {
                aid: 455_017_605,
                bv_id: "BV1Q541167Qg",
                up_name: Some("Alice"),
                title: "New Title",
                cid: 2001,
                page: 1,
                total_pages: 1,
                part: "P1",
                output_dir: &out_dir,
                expected_new_path: &out_dir.join("Alice/New Title [BV1Q541167Qg].mp4"),
                expected_legacy_path: &out_dir.join("455017605-New Title.mp4"),
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(m2.path, by_up_old);
        assert_eq!(m2.reason, DownloadSkipReason::MatchedByIdentity);

        // Same video queried as `--sound-only --audio-format flac` MUST NOT be skipped by `.mp4`!
        let m2_audio = find_existing_download(
            &idx,
            &muxer,
            &DownloadSkipQuery {
                aid: 455_017_605,
                bv_id: "BV1Q541167Qg",
                up_name: Some("Alice"),
                title: "New Title",
                cid: 2001,
                page: 1,
                total_pages: 1,
                part: "P1",
                output_dir: &out_dir,
                expected_new_path: &out_dir.join("Alice/New Title [BV1Q541167Qg].flac"),
                expected_legacy_path: &out_dir.join("455017605-New Title.flac"),
                expected_media_class: MediaClass::Audio,
                required_exact_ext: Some("flac"),
            },
        )
        .await;
        assert!(m2_audio.is_none());

        // 3. Nested subdir `deep/nested/` is NEVER recursed into!
        std::fs::write(
            out_dir.join("deep/nested/Alice - Deep [BV1xx411c7mD].mp4"),
            b"deep",
        )
        .unwrap();
        let m3 = find_existing_download(
            &idx,
            &muxer,
            &DownloadSkipQuery {
                aid: 2,
                bv_id: "BV1xx411c7mD",
                up_name: Some("Alice"),
                title: "Deep",
                cid: 3001,
                page: 1,
                total_pages: 1,
                part: "P1",
                output_dir: &out_dir,
                expected_new_path: &out_dir.join("Alice - Deep [BV1xx411c7mD].mp4"),
                expected_legacy_path: &out_dir.join("2-Deep.mp4"),
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await;
        assert!(m3.is_none(), "fav download must NEVER recurse into subdirs");

        // 4. Readable UP-renamed file in output_dir root skips cleanly
        let up_renamed = out_dir.join("OldUPName - Old Title [BV17x411w7KC].mp4");
        std::fs::remove_file(&legacy_file).unwrap();
        std::fs::write(&up_renamed, b"v-renamed").unwrap();
        let idx2 = ShallowDirIndex::default();
        let m4 = find_existing_download(
            &idx2,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("NewUPName"),
                title: "New Title",
                cid: 1001,
                page: 1,
                total_pages: 1,
                part: "P1",
                output_dir: &out_dir,
                expected_new_path: &out_dir.join("NewUPName - New Title [BV17x411w7KC].mp4"),
                expected_legacy_path: &out_dir.join("170001-New Title.mp4"),
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(m4.path, up_renamed);
        assert_eq!(m4.reason, DownloadSkipReason::MatchedByIdentity);

        // 5. Single->multi P1 evolution in `fav download`: untagged markerless file does NOT skip,
        //    tagged `fav:aid;cid` markerless file DOES skip for P1 (and NEVER for P2)!
        let m5_untagged = find_existing_download(
            &idx2,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("NewUPName"),
                title: "New Title",
                cid: 1001,
                page: 1,
                total_pages: 2,
                part: "Intro",
                output_dir: &out_dir,
                expected_new_path: &out_dir
                    .join("NewUPName - New Title - P01 Intro [BV17x411w7KC].mp4"),
                expected_legacy_path: &out_dir.join("170001-New Title(1)-Intro.mp4"),
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await;
        assert!(m5_untagged.is_none());

        std::fs::write(&up_renamed, b"mock-mp4\nfav:aid=170001;cid=1001\n").unwrap();
        let m5_tagged_p1 = find_existing_download(
            &idx2,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("NewUPName"),
                title: "New Title",
                cid: 1001,
                page: 1,
                total_pages: 2,
                part: "Intro",
                output_dir: &out_dir,
                expected_new_path: &out_dir
                    .join("NewUPName - New Title - P01 Intro [BV17x411w7KC].mp4"),
                expected_legacy_path: &out_dir.join("170001-New Title(1)-Intro.mp4"),
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            m5_tagged_p1.reason,
            DownloadSkipReason::MatchedByContainerTag
        );

        let m5_tagged_p2 = find_existing_download(
            &idx2,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("NewUPName"),
                title: "New Title",
                cid: 1002,
                page: 2,
                total_pages: 2,
                part: "Part2",
                output_dir: &out_dir,
                expected_new_path: &out_dir
                    .join("NewUPName - New Title - P02 Part2 [BV17x411w7KC].mp4"),
                expected_legacy_path: &out_dir.join("170001-New Title(2)-Part2.mp4"),
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await;
        assert!(m5_tagged_p2.is_none());
    }

    #[tokio::test]
    async fn competing_pages_unverified_markerless_and_layer1_only_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        // 1. Two pages competing for 1 untagged file -> CompetingPages ambiguity (neither claims it!)
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Compete").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "Intro".to_owned(),
            "old/170001-Compete(1)-Intro.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1002,
            1,
            "Intro".to_owned(),
            "old/170001-Compete(1)-Intro.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        std::fs::write(
            out_dir.join("UP - Compete - P01 Intro [BV17x411w7KC].mp4"),
            b"untagged-contested",
        )
        .unwrap();

        // 2. Multi-page P1 whose old_local_path HAD `(1)` vs untagged markerless file on disk ->
        //    UnverifiedMarkerlessMultipage ambiguity!
        seed_completed_media(&db, 455_017_605, "BV1Q541167Qg", "NoProv").await;
        db.mark_page_completed(
            455_017_605,
            2001,
            1,
            "A".to_owned(),
            "old/455017605-NoProv(1)-A.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            455_017_605,
            2002,
            2,
            "B".to_owned(),
            "old/455017605-NoProv(2)-B.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        std::fs::write(
            out_dir.join("UP - NoProv [BV1Q541167Qg].mp4"),
            b"markerless",
        )
        .unwrap();

        // 3. Intact Layer 1 page for verifying `layer1_only: true`
        seed_completed_media(&db, 2, "BV1xx411c7mD", "Intact").await;
        let intact_path = out_dir.join("2-Intact.mp4");
        std::fs::write(&intact_path, b"ok").unwrap();
        db.mark_page_completed(
            2,
            3001,
            1,
            "P1".to_owned(),
            "2-Intact.mp4".to_owned(),
            Some(2),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.verified_pages, 1);
        assert_eq!(rep.verified_page_paths.get(&(2, 3001)), Some(&intact_path));
        assert!(rep.relocated.is_empty());
        assert_eq!(
            rep.ambiguous_pages
                .iter()
                .filter(|a| a.reason == AmbiguityReason::CompetingPages)
                .count(),
            2
        );
        assert!(rep.ambiguous_pages.iter().any(|a| {
            a.media_id == 455_017_605
                && a.cid == 2001
                && a.reason == AmbiguityReason::UnverifiedMarkerlessMultipage
        }));
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 455_017_605,
                cid: 2002
            }]
        );

        // `layer1_only: true` skips DiskIndex::scan and classifies non-exact pages as missing
        let l1 = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                layer1_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(l1.verified_pages, 1);
        assert_eq!(l1.verified_page_paths.get(&(2, 3001)), Some(&intact_path));
        assert!(l1.relocated.is_empty());
        assert!(l1.ambiguous_pages.is_empty());
        assert_eq!(l1.missing_pages.len(), 4);
    }

    #[test]
    fn page_marker_parser_never_panics_on_cjk_emoji_and_combining_prefixes() {
        // F12 regression: UTF-8 multibyte chars immediately before `P01` or short ASCII titles
        // previously sliced `[idx - 3..idx]` across a UTF-8 char boundary and panicked.
        let cases = [
            ("中 P01 [BV17x411w7KC].mp4", "中", None),
            ("中 P01 [BV17x411w7KC].mp4", "a", None),
            ("中a [BV17x411w7KC].mp4", "a", None),
            ("🔥P01 [BV17x411w7KC].mp4", "🔥", None),
            ("🔥 P01 [BV17x411w7KC].mp4", "🔥", Some("UP")),
            ("e\u{0301} P01 [BV17x411w7KC].mp4", "e\u{0301}", None),
            ("中 - a - P01 序幕 [BV17x411w7KC].mp4", "a", Some("中")),
            ("中 - P01 序幕 [BV17x411w7KC].mp4", "中", None),
        ];
        for (name, title, up_name) in cases {
            let p = Path::new(name);
            let _ = evaluate_page_marker(p, 1, "序幕", title, up_name, true);
            let _ = extract_canonical_page_marker(p, title, up_name);
        }
        assert_eq!(
            evaluate_page_marker(
                Path::new("中 - a - P01 序幕 [BV17x411w7KC].mp4"),
                1,
                "序幕",
                "a",
                Some("中"),
                true,
            ),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(
                Path::new("中 P01 [BV17x411w7KC].mp4"),
                1,
                "",
                "中",
                None,
                true,
            ),
            PageMatchResult::WeakMatch
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn relocated_and_legacy_expose_native_full_paths_with_unix_backslashes() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "TrackedBackslash").await;
        seed_completed_media(&db, 455_017_605, "BV1Q541167Qg", "LegacyBackslash").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-TrackedBackslash.mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        let tricky_tracked = out_dir.join(r"x\..\..\sibling\Tracked [BV17x411w7KC].mp4");
        let tricky_legacy = out_dir.join(r"y\..\..\sibling\Legacy [BV1Q541167Qg].mp4");
        std::fs::write(&tricky_tracked, b"tracked").unwrap();
        std::fs::write(&tricky_legacy, b"legacy").unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.relocated.len(), 1);
        assert_eq!(rep.relocated[0].new_full_path, tricky_tracked);
        assert_eq!(rep.matched_legacy.len(), 1);
        assert_eq!(rep.matched_legacy[0].full_paths, vec![tricky_legacy]);
    }

    #[tokio::test]
    async fn layer1_duplicate_recorded_path_marks_ambiguous_and_quarantines_even_layer1_only() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let shared_file = out_dir.join("170001-Shared.mp4");
        std::fs::write(&shared_file, b"shared-payload").unwrap();
        let (sz, ino) = file_size_and_inode(&shared_file);

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "SharedA").await;
        seed_completed_media(&db, 455_017_605, "BV1Q541167Qg", "SharedB").await;
        // Two different pages point to the exact same canonical file on disk (even via `./`).
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "170001-Shared.mp4".to_owned(),
            sz,
            ino,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            455_017_605,
            2001,
            1,
            "P1".to_owned(),
            "./170001-Shared.mp4".to_owned(),
            sz,
            ino,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        // Full reconcile: BOTH pages must be flagged DuplicateRecordedPath, NOT verified!
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.verified_pages, 0);
        assert!(rep.verified_page_paths.is_empty());
        assert!(rep.relocated.is_empty());
        assert_eq!(rep.ambiguous_pages.len(), 2);
        assert!(
            rep.ambiguous_pages
                .iter()
                .all(|a| a.reason == AmbiguityReason::DuplicateRecordedPath)
        );

        // Scoped `layer1_only: true` (as used by `fav rename --no-recheck`): even when filtering
        // to ONLY media 170001, out-of-scope duplicate owner 455017605 MUST still trigger
        // DuplicateRecordedPath ambiguity and quarantine the shared file!
        let scope = HashSet::from([170_001]);
        let l1 = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            Some(&scope),
            ReconcileOptions {
                layer1_only: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(l1.verified_pages, 0);
        assert!(l1.verified_page_paths.is_empty());
        assert_eq!(l1.ambiguous_pages.len(), 1);
        assert_eq!(l1.ambiguous_pages[0].media_id, 170_001);
        assert_eq!(
            l1.ambiguous_pages[0].reason,
            AmbiguityReason::DuplicateRecordedPath
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cached_contradicting_tag_from_tier2_vetoes_tier3_filename_match() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let disk_file = out_dir.join("170001-Demo.mp4");
        // Disk file carries CID 22's tag and has a different size from CID 11's recorded size!
        std::fs::write(&disk_file, b"mock-mp4\nfav:aid=170001;cid=22\n").unwrap();
        let (_actual_sz, ino) = file_size_and_inode(&disk_file);

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Demo").await;
        db.mark_page_completed(
            170_001,
            11,
            1,
            "P1".to_owned(),
            "old/170001-Demo.mp4".to_owned(),
            Some(9999),
            ino,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep.relocated.is_empty(),
            "Tier 3 MUST NOT override Tier 2's cached contradicting tag: {:?}",
            rep.relocated
        );
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 170_001,
                cid: 11,
            }]
        );
    }

    #[tokio::test]
    async fn legacy_only_workspace_recovers_fav_ren_staged_file_via_tier4_tag_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        // 0-page legacy completed media with ONLY a `.fav-ren-*` crash-staged file on disk.
        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "LegacyStaged").await;
        let staged = out_dir.join(".fav-ren-4242-0.mp4");
        std::fs::write(&staged, b"mock-mp4\nfav:aid=170001;cid=1001\n").unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.verified_legacy, 1);
        assert!(rep.missing_legacy_ids.is_empty());
        assert_eq!(rep.matched_legacy.len(), 1);
        assert_eq!(rep.matched_legacy[0].media_id, 170_001);
        assert_eq!(rep.matched_legacy[0].paths, vec![".fav-ren-4242-0.mp4"]);
        assert_eq!(rep.matched_legacy[0].full_paths, vec![staged]);
        assert_eq!(
            rep.matched_legacy[0].confidence,
            MatchConfidence::ContainerTag
        );
    }

    #[tokio::test]
    async fn tier4_commits_already_cached_tag_matches_before_early_return() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "MultiCached").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "PartOne".to_owned(),
            "old/170001-MultiCached(1)-PartOne.mp4".to_owned(),
            Some(99_999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1002,
            2,
            "PartTwo".to_owned(),
            "old/170001-MultiCached(2)-PartTwo.mp4".to_owned(),
            Some(88_888),
            None,
        )
        .await
        .unwrap();

        // Single markerless file with changed size carrying P2's tag: Tier 3 probes it during P1's
        // markerless check, caches `(170001, 1002)`, and leaves 0 uncached files for Tier 4b!
        let p2_file = out_dir.join("UP - MultiCached [BV17x411w7KC].mp4");
        std::fs::write(&p2_file, b"mock-mp4\nfav:aid=170001;cid=1002\n").unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.relocated.len(), 1, "relocated: {:?}", rep.relocated);
        assert_eq!(rep.relocated[0].cid, 1002);
        assert_eq!(rep.relocated[0].confidence, MatchConfidence::ContainerTag);
        assert_eq!(rep.relocated[0].new_full_path, p2_file);
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 170_001,
                cid: 1001,
            }]
        );
    }

    #[tokio::test]
    async fn bipartite_tie_cap_refuses_false_winner_when_unprobed_ties_remain_and_deep_probes_all()
    {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "NineTies").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-NineTies.mp4".to_owned(),
            Some(999_999),
            None,
        )
        .await
        .unwrap();

        // Create 9 equally-scored candidate files in subdirs `d0`..`d8`:
        // #0 and #8 both have matching tag; #1..#7 are untagged.
        let mut paths = Vec::new();
        for i in 0..9 {
            let sub = out_dir.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            let p = sub.join("UP - NineTies [BV17x411w7KC].mp4");
            let content = if i == 0 || i == 8 {
                b"mock-mp4\nfav:aid=170001;cid=1001\n".as_slice()
            } else {
                b"untagged-equal-len-bytes-33-len!\n".as_slice()
            };
            std::fs::write(&p, content).unwrap();
            paths.push(p);
        }

        let muxer = MockMuxer::succeeding();
        // Capped (deep=false): must NOT let #0 beat unprobed #8!
        let capped = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(capped.relocated.is_empty());
        assert_eq!(capped.ambiguous_pages.len(), 1);
        assert_eq!(
            capped.ambiguous_pages[0].reason,
            AmbiguityReason::MultipleMatchingFiles
        );

        // Deep (deep=true): probes all 9, sees both #0 and #8 match -> still Ambiguous!
        let deep_dup = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(deep_dup.relocated.is_empty());
        assert_eq!(deep_dup.ambiguous_pages.len(), 1);

        // Now remove tag from #8 so ONLY #0 is tagged:
        // deep=false STILL refuses (since #8 was unprobed), while deep=true uniquely recovers #0!
        std::fs::write(&paths[8], b"untagged-equal-len-bytes-33-len!\n").unwrap();
        let capped_unique = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(capped_unique.relocated.is_empty());
        assert_eq!(capped_unique.ambiguous_pages.len(), 1);

        let deep_unique = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(deep_unique.ambiguous_pages.is_empty());
        assert_eq!(deep_unique.relocated.len(), 1);
        assert_eq!(deep_unique.relocated[0].new_full_path, paths[0]);
        assert_eq!(
            deep_unique.relocated[0].confidence,
            MatchConfidence::ContainerTag
        );
    }

    #[tokio::test]
    async fn competing_pages_ambiguity_quarantines_file_from_weaker_contender() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let contested = out_dir.join("UP - Triad - P01 Intro [BV17x411w7KC].mp4");
        std::fs::write(&contested, vec![b'x'; 100]).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Triad").await;
        // Two strong contenders (matching recorded size 100) + one weaker contender (size 50).
        for (cid, rec_size) in [(1001, 100), (1002, 100), (1003, 50)] {
            db.mark_page_completed(
                170_001,
                cid,
                1,
                "Intro".to_owned(),
                "old/170001-Triad(1)-Intro.mp4".to_owned(),
                Some(rec_size),
                None,
            )
            .await
            .unwrap();
        }

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep.relocated.is_empty(),
            "weaker contender MUST NOT steal a quarantined contested file: {:?}",
            rep.relocated
        );
        let amb_cids: BTreeSet<i64> = rep
            .ambiguous_pages
            .iter()
            .filter(|a| a.reason == AmbiguityReason::CompetingPages)
            .map(|a| a.cid)
            .collect();
        assert_eq!(amb_cids, BTreeSet::from([1001, 1002]));
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 170_001,
                cid: 1003,
            }]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tier2_inode_rejects_contradicting_media_identity_without_tag_confirmation() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let other_file = out_dir.join("455017605-Other.mp4");
        std::fs::write(&other_file, b"unrelated-video-bytes").unwrap();
        let (sz, ino) = file_size_and_inode(&other_file);

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Target").await;
        // Simulate inode reuse: recorded inode & size match `455017605-Other.mp4` (single-page).
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-Target.mp4".to_owned(),
            sz,
            ino,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep_untagged = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep_untagged.relocated.is_empty(),
            "untagged file with contradicting media AID must be rejected by Tier 2: {:?}",
            rep_untagged.relocated
        );
        assert_eq!(rep_untagged.missing_pages.len(), 1);

        // When the file actually carries `fav:aid=170001;cid=1001`, tag confirmation allows it!
        std::fs::write(&other_file, b"mock-mp4\nfav:aid=170001;cid=1001\n").unwrap();
        let (sz2, ino2) = file_size_and_inode(&other_file);
        db.update_page_local_path(170_001, 1001, "old/170001-Target.mp4".to_owned(), sz2, ino2)
            .await
            .unwrap();
        let rep_tagged = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep_tagged.relocated.len(), 1);
        assert_eq!(
            rep_tagged.relocated[0].confidence,
            MatchConfidence::ContainerTag
        );
        assert_eq!(rep_tagged.relocated[0].new_full_path, other_file);
    }

    #[tokio::test]
    async fn legacy_and_readable_conflict_suffix_roundtrip() {
        use crate::naming::{FilenameContext, FilenameStyle, build_media_path_with_suffix};

        // 1. Multi-page empty part with conflict suffix (2) across Legacy, Readable, ByUp.
        let p1_empty = FilenameContext {
            aid: 170_001,
            bv_id: "BV17x411w7KC",
            up_name: Some("Creator"),
            up_id: Some(42),
            title: "Demo",
            cid: Some(1001),
            page: 1,
            total_pages: 2,
            part: "",
            ext: "mp4",
        };
        let leg_empty = build_media_path_with_suffix(FilenameStyle::Legacy, &p1_empty, 2);
        assert_eq!(leg_empty.db_local_path, "170001-Demo(1) (2).mp4");
        assert_eq!(
            evaluate_page_marker(&leg_empty.rel_path, 1, "", "Demo", Some("Creator"), true),
            PageMatchResult::StrongMatch
        );
        assert_eq!(
            evaluate_page_marker(&leg_empty.rel_path, 2, "", "Demo", Some("Creator"), true),
            PageMatchResult::Contradiction(1)
        );
        assert_eq!(
            extract_canonical_page_marker(&leg_empty.rel_path, "Demo", Some("Creator"))
                .map(|m| m.page),
            Some(1)
        );

        for style in [
            FilenameStyle::Legacy,
            FilenameStyle::Readable,
            FilenameStyle::ByUp,
        ] {
            let p1_part = FilenameContext {
                part: "Intro",
                ..p1_empty
            };
            let rendered = build_media_path_with_suffix(style, &p1_part, 2);
            let pm1 = evaluate_page_marker(
                &rendered.rel_path,
                1,
                "Intro",
                "Demo",
                Some("Creator"),
                true,
            );
            assert!(
                matches!(
                    pm1,
                    PageMatchResult::StrongMatch | PageMatchResult::CanonicalMatch
                ),
                "style={style} path={:?} got {pm1:?}",
                rendered.rel_path
            );
            assert_eq!(
                evaluate_page_marker(
                    &rendered.rel_path,
                    2,
                    "Outro",
                    "Demo",
                    Some("Creator"),
                    true,
                ),
                PageMatchResult::Contradiction(1),
                "style={style} path={:?}",
                rendered.rel_path
            );
        }

        // 2. End-to-end Tier 3 recovery of `170001-Demo(1) (2).mp4` after inode-changing move.
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        let disk_file = out_dir.join(&leg_empty.rel_path);
        std::fs::write(&disk_file, b"legacy-conflict-p1").unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Demo").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "".to_owned(),
            "old/170001-Demo(1).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1002,
            2,
            "".to_owned(),
            "old/170001-Demo(2).mp4".to_owned(),
            Some(999),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.relocated.len(), 1);
        assert_eq!(rep.relocated[0].cid, 1001);
        assert_eq!(rep.relocated[0].new_full_path, disk_file);
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 170_001,
                cid: 1002,
            }]
        );
    }

    #[tokio::test]
    async fn legacy_filename_match_also_recovers_staged_fav_ren_and_deep_opaque_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "MixedLegacy").await;

        // P1 matched by canonical filename, P2 crash-staged as `.fav-ren-*.mp4` with valid tag.
        let p1 = out_dir.join("170001-MixedLegacy(1)-One.mp4");
        let staged_p2 = out_dir.join(".fav-ren-999-0.mp4");
        std::fs::write(&p1, b"mock-mp4\nfav:aid=170001;cid=1001\n").unwrap();
        std::fs::write(&staged_p2, b"mock-mp4\nfav:aid=170001;cid=1002\n").unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep.matched_legacy.is_empty(),
            "must not finalize only P1 while crash-staged P2 exists: {:?}",
            rep.matched_legacy
        );
        assert_eq!(rep.ambiguous_legacy_ids.len(), 1);
        assert_eq!(rep.ambiguous_legacy_ids[0].0, 170_001);
        assert_eq!(
            rep.ambiguous_legacy_ids[0].1,
            vec![
                ".fav-ren-999-0.mp4".to_owned(),
                "170001-MixedLegacy(1)-One.mp4".to_owned(),
            ]
        );

        // Under `--deep`, an opaque renamed tagged sibling (not `.fav-ren-*`) is ALSO recovered!
        std::fs::remove_file(&staged_p2).unwrap();
        let opaque_p2 = out_dir.join("renamed_clip_two.mp4");
        std::fs::write(&opaque_p2, b"mock-mp4\nfav:aid=170001;cid=1002\n").unwrap();
        let deep_rep = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(deep_rep.ambiguous_legacy_ids.len(), 1);
        assert_eq!(
            deep_rep.ambiguous_legacy_ids[0].1,
            vec![
                "170001-MixedLegacy(1)-One.mp4".to_owned(),
                "renamed_clip_two.mp4".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn tier4_budget_exceeded_exact_size_contradicting_filename_stays_unverified_not_missing()
    {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        // Two files with contradicting AID in filename (`455017605`), exact same size (40 bytes).
        // The second one actually holds `(170001, 1001)` in its container tag!
        let decoy = out_dir.join("455017605-OtherA.mp4");
        let real = out_dir.join("455017605-OtherB.mp4");
        let decoy_bytes = b"0123456789012345678901234567890123456789";
        let real_bytes = b"mock-mp4\nfav:aid=170001;cid=1001\nPADDING";
        assert_eq!(decoy_bytes.len(), 40);
        assert_eq!(real_bytes.len(), 40);
        std::fs::write(&decoy, decoy_bytes).unwrap();
        std::fs::write(&real, real_bytes).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "ExactSizeTarget").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-ExactSizeTarget.mp4".to_owned(),
            Some(40),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        // Budget cap = 1 probes only `decoy` (`OtherA`), leaving `real` (`OtherB`) unprobed.
        let capped = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: false,
                full_probe_threshold: 0,
                max_tag_probes: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(capped.tag_probe_budget_exceeded);
        assert!(
            capped.missing_pages.is_empty(),
            "budget-truncated exact-size candidate must NOT turn page Missing: {:?}",
            capped.missing_pages
        );
        assert_eq!(
            capped.unverified_pages,
            vec![MissingPage {
                media_id: 170_001,
                cid: 1001,
            }]
        );

        // `apply_reconciliation` must preserve Completed state + recorded metadata!
        let applied = apply_reconciliation(&db, &capped).await.unwrap();
        assert_eq!(applied.reset_pages, 0);
        assert_eq!(applied.reset_medias, 0);
        assert_eq!(
            db.pages_for_media(170_001).await.unwrap()[0].file_size,
            Some(40)
        );

        // `--deep` probes both exact-size candidates and recovers `real` via ContainerTag!
        let deep_rep = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                full_probe_threshold: 0,
                max_tag_probes: 1,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(deep_rep.relocated.len(), 1);
        assert_eq!(deep_rep.relocated[0].new_full_path, real);
        assert_eq!(
            deep_rep.relocated[0].confidence,
            MatchConfidence::ContainerTag
        );
    }

    #[tokio::test]
    async fn bipartite_nine_way_tie_all_eight_probed_contradicting_never_accepts_unprobed_ninth() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "AllNineContra").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-AllNineContra.mp4".to_owned(),
            Some(999_999),
            None,
        )
        .await
        .unwrap();

        let mut paths = Vec::new();
        for i in 0..9 {
            let sub = out_dir.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            let p = sub.join("UP - AllNineContra [BV17x411w7KC].mp4");
            // All 9 carry contradicting tags!
            std::fs::write(&p, b"mock-mp4\nfav:aid=170001;cid=9999\n").unwrap();
            paths.push(p);
        }

        let muxer = MockMuxer::succeeding();
        // Case A: 9th has contradicting tag -> capped (deep=false) must NOT accept unprobed 9th!
        let capped_contra = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            capped_contra.relocated.is_empty(),
            "unprobed 9th candidate MUST NOT win without tag probing: {:?}",
            capped_contra.relocated
        );
        assert_eq!(capped_contra.ambiguous_pages.len(), 1);
        assert_eq!(
            capped_contra.ambiguous_pages[0].reason,
            AmbiguityReason::MultipleMatchingFiles
        );

        // With deep=true, all 9 contradicting tags are eliminated cleanly -> Missing!
        let deep_contra = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(deep_contra.relocated.is_empty());
        assert!(deep_contra.ambiguous_pages.is_empty());
        assert_eq!(deep_contra.missing_pages.len(), 1);

        // Case B: 9th is untagged while first 8 are contradicting -> capped STILL refuses unprobed
        // 9th, whereas deep=true verifies all 9 and uniquely accepts the 9th!
        std::fs::write(&paths[8], b"untagged-equal-len-bytes-33-len!\n").unwrap();
        let capped_untagged = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(capped_untagged.relocated.is_empty());
        assert_eq!(capped_untagged.ambiguous_pages.len(), 1);

        let deep_untagged = reconcile_completed_medias_with_options(
            &db,
            &muxer,
            &out_dir,
            true,
            None,
            ReconcileOptions {
                deep: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(deep_untagged.ambiguous_pages.is_empty());
        assert_eq!(deep_untagged.relocated.len(), 1);
        assert_eq!(deep_untagged.relocated[0].new_full_path, paths[8]);
    }

    #[tokio::test]
    async fn multiple_matching_files_quarantines_tied_candidates_from_weaker_tier3b_match() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        // Two equally scored untagged canonical Tier 3a candidates for Media A (170001).
        // The first also mentions Media B's bare AID (`av455017605`), which would match Tier 3b
        // for Media B if not quarantined!
        let f1 = out_dir.join("Demo [av170001] vs av455017605.mp4");
        let f2 = out_dir.join("Demo [av170001] copy.mp4");
        std::fs::write(&f1, b"untagged-file-one").unwrap();
        std::fs::write(&f2, b"untagged-file-two").unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "Demo").await;
        db.upsert_medias([media::Model {
            id: 455_017_605,
            bv_id: "BV1Q541167Qg".to_owned(),
            title: "Other".to_owned(),
            r#type: MediaType::Video.to_string(),
            state: MediaState::Completed.to_string(),
            retry_count: 0,
            last_error: None,
            updated_at: None,
        }])
        .await
        .unwrap();
        db.upsert_media_sets([media_set::Model {
            id: 455_017_605,
            set_id: 10,
        }])
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "P1".to_owned(),
            "old/170001-Demo.mp4".to_owned(),
            Some(99_999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            455_017_605,
            2001,
            1,
            "P1".to_owned(),
            "old/455017605-Other.mp4".to_owned(),
            Some(88_888),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert!(
            rep.relocated.is_empty(),
            "Media B must NOT steal Media A's quarantined ambiguous candidate: {:?}",
            rep.relocated
        );
        assert_eq!(rep.ambiguous_pages.len(), 1);
        assert_eq!(rep.ambiguous_pages[0].media_id, 170_001);
        assert_eq!(
            rep.ambiguous_pages[0].reason,
            AmbiguityReason::MultipleMatchingFiles
        );
        assert_eq!(
            rep.missing_pages,
            vec![MissingPage {
                media_id: 455_017_605,
                cid: 2001,
            }]
        );
    }

    #[tokio::test]
    async fn tier4_stage4a_exact_size_copy_beats_changed_size_tier3_cached_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let exact_payload = b"mock-mp4\nfav:aid=170001;cid=1002\nEXACT_BYTES_1234567890";
        let changed_payload = b"mock-mp4\nfav:aid=170001;cid=1002\n";
        assert_ne!(exact_payload.len(), changed_payload.len());

        // 1. Markerless changed-size file probed & cached during P1's Tier 3 markerless check.
        let cached_changed = out_dir.join("UP - MultiCached [BV17x411w7KC].mp4");
        std::fs::write(&cached_changed, changed_payload).unwrap();
        // 2. Opaque-named exact-size copy only discovered by Stage 4a exact `file_size` probe!
        let exact_copy = out_dir.join("opaque_exact_p2.mp4");
        std::fs::write(&exact_copy, exact_payload).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        seed_completed_media(&db, 170_001, "BV17x411w7KC", "MultiCached").await;
        db.mark_page_completed(
            170_001,
            1001,
            1,
            "PartOne".to_owned(),
            "old/170001-MultiCached(1)-PartOne.mp4".to_owned(),
            Some(99_999),
            None,
        )
        .await
        .unwrap();
        db.mark_page_completed(
            170_001,
            1002,
            2,
            "PartTwo".to_owned(),
            "old/170001-MultiCached(2)-PartTwo.mp4".to_owned(),
            Some(exact_payload.len() as i64),
            None,
        )
        .await
        .unwrap();

        let muxer = MockMuxer::succeeding();
        let rep = reconcile_completed_medias(&db, &muxer, &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rep.relocated.len(), 1, "relocated: {:?}", rep.relocated);
        assert_eq!(rep.relocated[0].cid, 1002);
        assert_eq!(
            rep.relocated[0].new_full_path, exact_copy,
            "Stage 4a exact-size copy must beat changed-size Tier-3-cached copy"
        );
        assert_eq!(rep.relocated[0].confidence, MatchConfidence::ContainerTag);
    }

    #[tokio::test]
    async fn find_existing_download_rejects_multipage_canonical_match_with_contradicting_cid_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        // Previously downloaded P2 with old part name + old CID tag (`cid=2001`).
        let old_p2 = out_dir.join("Creator - Series - P02 OldPart [BV17x411w7KC].mp4");
        std::fs::write(&old_p2, b"mock-mp4\nfav:aid=170001;cid=2001\n").unwrap();

        let expected_new = out_dir.join("Creator - Series - P02 NewPart [BV17x411w7KC].mp4");
        let expected_legacy = out_dir.join("170001-Series(2)-NewPart.mp4");
        let index = ShallowDirIndex::default();
        let muxer = MockMuxer::succeeding();

        // 1. New/reordered P2 (`cid=2002`, different part title -> `CanonicalMatch`) MUST NOT
        //    be skipped when the existing file carries contradicting `cid=2001`!
        let rejected = find_existing_download(
            &index,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("Creator"),
                title: "Series",
                cid: 2002,
                page: 2,
                total_pages: 3,
                part: "NewPart",
                output_dir: &out_dir,
                expected_new_path: &expected_new,
                expected_legacy_path: &expected_legacy,
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await;
        assert_eq!(
            rejected, None,
            "contradicting CID tag on multipage CanonicalMatch must NOT skip download"
        );

        // 2. Same CID (`cid=2001`) with edited part title DOES skip via `MatchedByContainerTag`.
        let matched_tag = find_existing_download(
            &index,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("Creator"),
                title: "Series",
                cid: 2001,
                page: 2,
                total_pages: 3,
                part: "NewPart",
                output_dir: &out_dir,
                expected_new_path: &expected_new,
                expected_legacy_path: &expected_legacy,
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await
        .expect("matching CID tag should skip");
        assert_eq!(matched_tag.path, old_p2);
        assert_eq!(
            matched_tag.reason,
            DownloadSkipReason::MatchedByContainerTag
        );

        // 3. Untagged legacy file with CanonicalMatch still skips via `MatchedByIdentity`.
        std::fs::write(&old_p2, b"untagged-legacy-bytes").unwrap();
        let matched_untagged = find_existing_download(
            &index,
            &muxer,
            &DownloadSkipQuery {
                aid: 170_001,
                bv_id: "BV17x411w7KC",
                up_name: Some("Creator"),
                title: "Series",
                cid: 2002,
                page: 2,
                total_pages: 3,
                part: "NewPart",
                output_dir: &out_dir,
                expected_new_path: &expected_new,
                expected_legacy_path: &expected_legacy,
                expected_media_class: MediaClass::Video,
                required_exact_ext: None,
            },
        )
        .await
        .expect("untagged CanonicalMatch should still skip");
        assert_eq!(matched_untagged.path, old_p2);
        assert_eq!(
            matched_untagged.reason,
            DownloadSkipReason::MatchedByIdentity
        );
    }
}
