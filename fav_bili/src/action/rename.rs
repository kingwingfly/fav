use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::OpenOptions,
    io::Write as _,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use console::Term;
use futures::StreamExt as _;
use sea_orm::{
    ColumnTrait as _, Condition, EntityTrait as _, IntoActiveModel as _, QueryFilter as _,
    TransactionTrait as _,
    sea_query::{Expr, OnConflict},
};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    action::media::resolve_media_ids,
    api::{BiliApiError, BiliClient},
    config::write_workspace_filename_style,
    context::AppContext,
    db::{Db, MediaFilter, PrimaryUp, media_up::real_up_name},
    downloader::{
        file_size_and_inode, metadata_size_and_inode, parse_comment_tag, try_resolve_recorded_path,
    },
    entity::{media, media_page, media_up, up},
    error::{AppError, AppResult},
    muxer::Muxer,
    naming::{FilenameContext, FilenameStyle, build_media_path, build_media_path_with_suffix},
    reconcile::{
        AmbiguityReason, PageMatchResult, ReconcileOptions, ReconcileReport, evaluate_page_marker,
        extract_canonical_page_and_part, reconcile_completed_medias_with_options,
        relative_local_path,
    },
    response::{MediaInfoData, Page},
    state::{AccountState, MediaPageState, MediaState, SetState, UpState},
    table::{
        OutputFormat, TableOptions, render_ids, render_jsonl, render_table, render_tsv,
        write_stdout_line,
    },
};

static RENAME_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static CASE_PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);

const MAX_CONFLICT_SUFFIX: u32 = 9_999;

/// Behavior when a planned destination path already exists or collides with another move.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum ConflictPolicy {
    #[default]
    Skip,
    Suffix,
    Fail,
}

/// Policy controlling how user-organized custom subdirectories are handled during `fav rename`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum SubdirPolicy {
    /// Preserve existing parent directories for flat targets (`legacy`, `readable`), and move
    /// into `<UP>/` directories for `by-up`.
    #[default]
    Auto,
    /// Always rename the basename in-place inside each file's current parent directory.
    Preserve,
    /// Move all files directly to the target style layout under `output_dir`.
    Flatten,
}

#[derive(Debug, Clone)]
pub struct RenameOptions {
    /// Merged positional `[TARGETS]...` and `--media <ID>` values.
    pub targets: Vec<String>,
    pub set_ids: Vec<i64>,
    pub up_ids: Vec<i64>,
    /// `--all` / `--include-inactive`: include completed medias in inactive sets/UPs.
    pub include_inactive: bool,
    /// Target filename preset (`--to` / `--style`); defaults to workspace/global effective style.
    pub style: Option<FilenameStyle>,
    /// Persist target `filename_style` into `<workspace>/.fav/config.toml` after apply.
    pub save_config: bool,
    pub on_conflict: ConflictPolicy,
    pub subdirs: SubdirPolicy,
    /// Pre-reconcile relocated/legacy files before renaming (default `true`; `--no-recheck` sets `false`).
    pub recheck: bool,
    /// Remove Layer 4 container-tag probe cap during pre-reconcile (`--deep`).
    pub deep: bool,
    /// Opt-in online `/view` backfill for missing UP names and 0-page legacy medias.
    pub fetch_missing_meta: bool,
    /// Remove vacated empty subdirectories strictly inside `output_dir` (default `true`).
    pub prune_empty_dirs: bool,
    pub output_dir: Option<PathBuf>,
    pub dry_run: bool,
    /// Execute without interactive confirmation (`--apply` / `--yes` / `-y`).
    pub apply: bool,
    pub ignore_errors: bool,
    pub format: OutputFormat,
    pub wide: bool,
}

impl Default for RenameOptions {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            set_ids: Vec::new(),
            up_ids: Vec::new(),
            include_inactive: false,
            style: None,
            save_config: false,
            on_conflict: ConflictPolicy::Skip,
            subdirs: SubdirPolicy::Auto,
            recheck: true,
            deep: false,
            fetch_missing_meta: false,
            prune_empty_dirs: true,
            output_dir: None,
            dry_run: false,
            apply: false,
            ignore_errors: false,
            format: OutputFormat::Table,
            wide: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RenameItemStatus {
    Planned,
    Renamed,
    Unchanged,
    RelinkedOnly,
    SkippedMissing,
    SkippedConflict,
    SkippedAmbiguous,
    SkippedLegacyAmbiguous,
    SkippedUnverified,
    Failed,
}

impl RenameItemStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Renamed => "renamed",
            Self::Unchanged => "unchanged",
            Self::RelinkedOnly => "relinked",
            Self::SkippedMissing => "skipped_missing",
            Self::SkippedConflict => "skipped_conflict",
            Self::SkippedAmbiguous => "skipped_ambiguous",
            Self::SkippedLegacyAmbiguous => "skipped_legacy_ambiguous",
            Self::SkippedUnverified => "skipped_unverified",
            Self::Failed => "failed",
        }
    }

    pub const fn is_partial_issue(self) -> bool {
        matches!(
            self,
            Self::SkippedMissing
                | Self::SkippedConflict
                | Self::SkippedAmbiguous
                | Self::SkippedLegacyAmbiguous
                | Self::SkippedUnverified
                | Self::Failed
        )
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RenameItem {
    pub media_id: i64,
    pub bv_id: String,
    pub cid: Option<i64>,
    pub page: Option<i32>,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    pub status: RenameItemStatus,
    pub two_phase: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RenameReport {
    pub target_style: FilenameStyle,
    pub output_dir: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub aborted: bool,
    pub total_items: usize,
    pub planned: usize,
    pub renamed: usize,
    pub unchanged: usize,
    pub relinked_only: usize,
    pub skipped_missing: usize,
    pub skipped_conflict: usize,
    pub skipped_ambiguous: usize,
    pub skipped_legacy_ambiguous: usize,
    pub skipped_unverified: usize,
    pub failed: usize,
    pub fetch_errors: usize,
    pub pruned_dirs: usize,
    pub config_saved: bool,
    pub items: Vec<RenameItem>,
}

impl RenameReport {
    fn from_items(
        target_style: FilenameStyle,
        output_dir: &Path,
        dry_run: bool,
        fetch_errors: usize,
        pruned_dirs: usize,
        config_saved: bool,
        items: Vec<RenameItem>,
    ) -> Self {
        let mut rep = Self {
            target_style,
            output_dir: output_dir.display().to_string(),
            dry_run,
            aborted: false,
            total_items: items.len(),
            planned: 0,
            renamed: 0,
            unchanged: 0,
            relinked_only: 0,
            skipped_missing: 0,
            skipped_conflict: 0,
            skipped_ambiguous: 0,
            skipped_legacy_ambiguous: 0,
            skipped_unverified: 0,
            failed: 0,
            fetch_errors,
            pruned_dirs,
            config_saved,
            items,
        };
        for item in &rep.items {
            match item.status {
                RenameItemStatus::Planned => rep.planned += 1,
                RenameItemStatus::Renamed => rep.renamed += 1,
                RenameItemStatus::Unchanged => rep.unchanged += 1,
                RenameItemStatus::RelinkedOnly => rep.relinked_only += 1,
                RenameItemStatus::SkippedMissing => rep.skipped_missing += 1,
                RenameItemStatus::SkippedConflict => rep.skipped_conflict += 1,
                RenameItemStatus::SkippedAmbiguous => rep.skipped_ambiguous += 1,
                RenameItemStatus::SkippedLegacyAmbiguous => rep.skipped_legacy_ambiguous += 1,
                RenameItemStatus::SkippedUnverified => rep.skipped_unverified += 1,
                RenameItemStatus::Failed => rep.failed += 1,
            }
        }
        rep
    }

    fn has_partial_issues(&self) -> bool {
        self.fetch_errors > 0 || self.items.iter().any(|i| i.status.is_partial_issue())
    }
}

/// Transactional per-media backfill specification for 0-page legacy medias verified against `/view`
/// so sibling pages (matched on disk OR missing/`Pending`) are persisted atomically in the same
/// SQLite transaction and never silently orphaned (F19).
#[derive(Debug, Clone)]
struct BackfillPageSeed {
    cid: i64,
    page: i32,
    part: String,
    /// `Some((rel_path, size, inode))` when matched to an on-disk file; `None` when unmatched (`Pending`).
    matched_pre_move: Option<(String, Option<i64>, Option<i64>)>,
}

#[derive(Debug, Clone)]
struct BackfillMediaPlan {
    pages: Vec<BackfillPageSeed>,
    has_unmatched_pages: bool,
    refreshed_title: Option<String>,
    refreshed_bvid: Option<String>,
}

/// Internal DB persistence target for a single rename unit.
#[derive(Debug, Clone)]
enum DbUpdateTarget {
    /// Existing tracked `media_page` row -> update `local_path`, `file_size`, `file_inode`.
    TrackedPage { cid: i64 },
    /// 0-page legacy media verified 1-to-1 against `/view` `info.pages` -> transactional `media_page` backfill.
    BackfillLegacyPage {
        cid: i64,
        page: i32,
        part: String,
        plan: Arc<BackfillMediaPlan>,
    },
    /// Offline 0-page legacy media without `cid` -> disk rename only (reconcile still tracks via ID).
    LegacyOfflineOnly,
}

#[derive(Debug, Clone)]
struct CandidateMove {
    media_id: i64,
    bv_id: String,
    title: String,
    up_name: Option<String>,
    up_id: Option<i64>,
    cid: Option<i64>,
    page: i32,
    total_pages: usize,
    part: String,
    ext: String,
    src_full: PathBuf,
    src_display: String,
    dst_full: PathBuf,
    dst_db_local_path: String,
    db_target: DbUpdateTarget,
    needs_db_relink: bool,
    is_case_only: bool,
}

#[derive(Debug, Clone)]
enum PlanStep {
    Direct(usize),
    StageToTemp { idx: usize, temp_path: PathBuf },
    FinalizeFromTemp { idx: usize, temp_path: PathBuf },
}

#[derive(Debug)]
struct RenamePlan {
    candidates: Vec<CandidateMove>,
    /// Atomic execution units (each direct move is 1 unit; each cycle or case-only rename is 1 unit
    /// so Ctrl-C never stops mid-2-phase rename).
    units: Vec<Vec<PlanStep>>,
    /// Index -> `true` if the move uses a 2-phase temp rename.
    two_phase_indices: HashSet<usize>,
    /// Items whose on-disk path already matches target (with or without DB relink).
    relink_only_indices: Vec<usize>,
    unchanged_indices: Vec<usize>,
    /// Items skipped due to conflict (index -> reason).
    conflict_skipped: Vec<(usize, String)>,
    /// Fatal conflicts under `ConflictPolicy::Fail`.
    fatal_conflicts: Vec<String>,
}

struct CaseProbeGuard {
    path: PathBuf,
}

impl Drop for CaseProbeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Detect whether `output_dir` resides on a case-insensitive filesystem.
/// In apply mode, creates and immediately removes an ephemeral probe file; in dry-run mode, uses a
/// strictly read-only probe over existing entries with an OS fallback.
pub(crate) fn detect_case_insensitive_fs(output_dir: &Path, dry_run: bool) -> bool {
    if !dry_run {
        let pid = std::process::id();
        let seq = CASE_PROBE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let lower = output_dir.join(format!(".fav-case-probe-{pid}-{seq}"));
        let upper = output_dir.join(format!(".FAV-CASE-PROBE-{pid}-{seq}"));
        if OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lower)
            .is_ok()
        {
            let _guard = CaseProbeGuard {
                path: lower.clone(),
            };
            if same_file_identity(&lower, &upper) {
                return true;
            }
            // Non-Unix fallback where `same_file_identity` cannot compare inodes: if the freshly
            // created lowercase probe makes the uppercase name immediately visible, the FS folds case.
            #[cfg(not(unix))]
            if std::fs::symlink_metadata(&upper).is_ok() {
                return true;
            }
            return false;
        }
    }

    // Strictly read-only dry-run probe: check up to 32 existing entries with ASCII letters.
    if let Ok(entries) = std::fs::read_dir(output_dir) {
        for entry in entries.flatten().take(32) {
            let name = entry.file_name();
            let Some(s) = name.to_str() else {
                continue;
            };
            let flipped = flip_ascii_case(s);
            if flipped == s {
                continue;
            }
            let orig = entry.path();
            let alt = output_dir.join(&flipped);
            if is_same_directory_entry(&orig, &alt) {
                return true;
            }
            #[cfg(unix)]
            {
                // On Unix, if `alt` doesn't exist at all, we just proved case-sensitivity!
                if std::fs::symlink_metadata(&alt).is_err() {
                    return false;
                }
            }
            #[cfg(not(unix))]
            {
                if std::fs::symlink_metadata(&alt).is_err() {
                    return false;
                }
                return true;
            }
        }
    }

    cfg!(any(windows, target_os = "macos"))
}

fn flip_ascii_case(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_lowercase() {
                c.to_ascii_uppercase()
            } else if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect()
}

/// Returns `true` when `a` and `b` both exist and refer to the exact same filesystem inode
/// `(st_dev, st_ino)` on Unix (used internally by case-probe and same-directory-entry checks).
fn same_file_identity(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
            return false;
        };
        ma.dev() == mb.dev() && ma.ino() == mb.ino()
    }
    #[cfg(not(unix))]
    {
        let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) else {
            return false;
        };
        ca == cb
    }
}

/// Returns `true` ONLY when `a` and `b` are alternate spellings of the **same single directory
/// entry** (same parent directory, same inode, and NOT two distinct filenames co-existing in
/// `read_dir(parent)`). Distinct Unix hardlinks (`a.mp4` and `b.mp4`) both appear in
/// `read_dir(parent)` and therefore return `false` (F29).
fn is_same_directory_entry(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if a.parent() != b.parent() {
        return false;
    }
    if !same_file_identity(a, b) {
        return false;
    }
    let (Some(parent), Some(name_a), Some(name_b)) = (
        a.parent().filter(|p| !p.as_os_str().is_empty()),
        a.file_name(),
        b.file_name(),
    ) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    let mut saw_a = false;
    let mut saw_b = false;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        if fname == name_a {
            saw_a = true;
        }
        if fname == name_b {
            saw_b = true;
        }
        if saw_a && saw_b {
            return false;
        }
    }
    saw_a ^ saw_b
}

/// Classify whether `(src, dst)` is a case-folding or Unicode-normalization-only rename of the
/// same directory entry, never misclassifying two distinct Unix hardlinks as case-only (F29).
fn is_case_or_norm_only_rename(src: &Path, dst: &Path, case_insensitive: bool) -> bool {
    if src == dst {
        return false;
    }
    if case_insensitive && norm_path_key(src, true) == norm_path_key(dst, true) {
        if same_file_identity(src, dst) && src.parent() == dst.parent() {
            return is_same_directory_entry(src, dst);
        }
        return true;
    }
    is_same_directory_entry(src, dst)
}

fn norm_path_key(path: &Path, case_insensitive: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir => parts.push("/".to_owned()),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_owned()),
            Component::Normal(s) => parts.push(s.to_string_lossy().into_owned()),
        }
    }
    let joined = parts.join("/");
    if case_insensitive {
        joined.to_lowercase()
    } else {
        joined
    }
}

/// Return proper ancestor directories of `dst` strictly inside `output_dir`.
fn proper_ancestors_inside(output_dir: &Path, dst: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rel) = dst.strip_prefix(output_dir) else {
        return out;
    };
    let mut cur = output_dir.to_path_buf();
    let comps: Vec<_> = rel.components().collect();
    if comps.len() <= 1 {
        return out;
    }
    for comp in &comps[..comps.len() - 1] {
        cur.push(comp);
        out.push(cur.clone());
    }
    out
}

const MAX_STAGE_COLLISION_RETRIES: usize = 128;

fn make_stage_temp_path(
    src: &Path,
    reserved: &mut HashSet<String>,
    case_insensitive: bool,
) -> PathBuf {
    let parent = src
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    let pid = std::process::id();
    for _ in 0..MAX_STAGE_COLLISION_RETRIES * 16 {
        let seq = RENAME_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(".fav-ren-{pid}-{seq}.{ext}"));
        let key = norm_path_key(&cand, case_insensitive);
        if !reserved.contains(&key) && std::fs::symlink_metadata(&cand).is_err() {
            reserved.insert(key);
            return cand;
        }
    }
    let seq = RENAME_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let fallback = parent.join(format!(".fav-ren-{pid}-{seq}.{ext}"));
    reserved.insert(norm_path_key(&fallback, case_insensitive));
    fallback
}

fn compute_target_paths(
    output_dir: &Path,
    target_style: FilenameStyle,
    subdirs: SubdirPolicy,
    src_full: &Path,
    ctx: &FilenameContext<'_>,
    suffix_n: Option<u32>,
) -> (PathBuf, String, bool) {
    let rendered = match suffix_n {
        Some(n) => build_media_path_with_suffix(target_style, ctx, n),
        None => build_media_path(target_style, ctx),
    };
    let target_basename = rendered
        .rel_path
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| rendered.rel_path.clone());

    let src_rel_dir: Option<PathBuf> = src_full
        .strip_prefix(output_dir)
        .ok()
        .and_then(|r| r.parent())
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let is_external = src_full.strip_prefix(output_dir).is_err();

    let (dst_full, by_up_nested_hint) = match subdirs {
        SubdirPolicy::Preserve => {
            let parent = src_full
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(output_dir)
                .to_path_buf();
            (parent.join(&target_basename), false)
        }
        SubdirPolicy::Flatten => (output_dir.join(&rendered.rel_path), false),
        SubdirPolicy::Auto => {
            if target_style.has_subdirs() {
                (output_dir.join(&rendered.rel_path), false)
            } else if is_external {
                let parent = src_full
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(output_dir)
                    .to_path_buf();
                (parent.join(&target_basename), false)
            } else if let Some(ref rel_dir) = src_rel_dir {
                let dst_dir = output_dir.join(rel_dir);
                let dst = dst_dir.join(&target_basename);
                // Detect `by-up` -> `readable` producing `<UP>/<UP> - ...` under `--subdirs auto`.
                let by_up_hint = target_style == FilenameStyle::Readable
                    && rel_dir.components().count() == 1
                    && {
                        let by_up_preview = build_media_path(FilenameStyle::ByUp, ctx);
                        by_up_preview.has_subdirs
                            && by_up_preview.rel_path.parent() == Some(rel_dir.as_path())
                    };
                (dst, by_up_hint)
            } else {
                (output_dir.join(&rendered.rel_path), false)
            }
        }
    };

    let db_local_path = relative_local_path(output_dir, &dst_full);
    (dst_full, db_local_path, by_up_nested_hint)
}

fn build_rename_plan_with_case_sensitivity(
    output_dir: &Path,
    target_style: FilenameStyle,
    on_conflict: ConflictPolicy,
    subdirs: SubdirPolicy,
    mut candidates: Vec<CandidateMove>,
    case_insensitive: bool,
) -> RenamePlan {
    // Deterministic ordering across runs.
    candidates.sort_by(|a, b| {
        (a.media_id, a.page, a.cid, &a.src_full).cmp(&(b.media_id, b.page, b.cid, &b.src_full))
    });

    let mut unchanged_indices = Vec::new();
    let mut relink_only_indices = Vec::new();
    let mut active_movers: Vec<usize> = Vec::new();
    let mut occupied_static: HashSet<String> = HashSet::new();

    for (idx, cand) in candidates.iter_mut().enumerate() {
        let src_key = norm_path_key(&cand.src_full, case_insensitive);

        if cand.src_full == cand.dst_full {
            occupied_static.insert(src_key);
            if cand.needs_db_relink
                || matches!(cand.db_target, DbUpdateTarget::BackfillLegacyPage { .. })
            {
                relink_only_indices.push(idx);
            } else {
                unchanged_indices.push(idx);
            }
            continue;
        }

        // Case-only or normalization-only rename (same directory entry, NOT distinct hardlinks!).
        if is_case_or_norm_only_rename(&cand.src_full, &cand.dst_full, case_insensitive) {
            cand.is_case_only = true;
        }
        active_movers.push(idx);
    }

    let mut active_set: BTreeSet<usize> = active_movers.into_iter().collect();
    let mut conflict_skipped: Vec<(usize, String)> = Vec::new();
    let mut fatal_conflicts: Vec<String> = Vec::new();

    // Fixed-point conflict resolution: if an item is skipped under `ConflictPolicy::Skip`, its
    // source path remains occupied on disk, which can in turn block an upstream chain mover!
    loop {
        let mut changed = false;

        let moving_src_keys: HashMap<String, usize> = active_set
            .iter()
            .map(|&idx| {
                (
                    norm_path_key(&candidates[idx].src_full, case_insensitive),
                    idx,
                )
            })
            .collect();

        // Group active movers by destination key.
        let mut by_dst: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for &idx in &active_set {
            let dk = norm_path_key(&candidates[idx].dst_full, case_insensitive);
            by_dst.entry(dk).or_default().push(idx);
        }

        // Track planned parent directory keys for active movers (to catch file-vs-dir collisions).
        let mut planned_dir_keys: HashSet<String> = HashSet::new();
        for &idx in &active_set {
            for anc in proper_ancestors_inside(output_dir, &candidates[idx].dst_full) {
                planned_dir_keys.insert(norm_path_key(&anc, case_insensitive));
            }
        }

        let mut claimed_dst_keys: HashSet<String> = HashSet::new();
        let mut newly_skipped: Vec<(usize, String)> = Vec::new();

        // Helper checking if a candidate destination path is blocked externally, by another static
        // or claimed file, or by a file-vs-directory ancestor collision.
        let is_dst_blocked = |cand_dst: &Path,
                              self_idx: usize,
                              is_case_only: bool,
                              claimed: &HashSet<String>,
                              moving_srcs: &HashMap<String, usize>,
                              occ_static: &HashSet<String>,
                              dir_keys: &HashSet<String>|
         -> Option<String> {
            let dk = norm_path_key(cand_dst, case_insensitive);
            if claimed.contains(&dk) {
                return Some(format!(
                    "destination '{}' collides with another planned rename",
                    relative_local_path(output_dir, cand_dst)
                ));
            }
            if occ_static.contains(&dk) {
                return Some(format!(
                    "destination '{}' is occupied by an unchanged tracked file",
                    relative_local_path(output_dir, cand_dst)
                ));
            }
            if dir_keys.contains(&dk) {
                return Some(format!(
                    "destination '{}' collides with a planned directory path",
                    relative_local_path(output_dir, cand_dst)
                ));
            }
            // Check external existence on disk (unless this is a case-only rename of itself, OR
            // the occupant is another active mover whose source will move away).
            if !is_case_only
                && !moving_srcs.contains_key(&dk)
                && std::fs::symlink_metadata(cand_dst).is_ok()
            {
                return Some(format!(
                    "destination '{}' already exists on disk",
                    relative_local_path(output_dir, cand_dst)
                ));
            }
            // Check if any proper ancestor directory inside `output_dir` is blocked by an existing
            // non-directory file (unless that file is itself moving away) or another claimed dst!
            for anc in proper_ancestors_inside(output_dir, cand_dst) {
                let ak = norm_path_key(&anc, case_insensitive);
                if claimed.contains(&ak) || occ_static.contains(&ak) {
                    return Some(format!(
                        "ancestor directory '{}' collides with a tracked file",
                        relative_local_path(output_dir, &anc)
                    ));
                }
                if !moving_srcs.contains_key(&ak)
                    && std::fs::symlink_metadata(&anc).is_ok_and(|m| !m.is_dir())
                {
                    return Some(format!(
                        "ancestor path '{}' already exists as a non-directory file",
                        relative_local_path(output_dir, &anc)
                    ));
                }
            }
            // Ensure self isn't colliding with another mover's src that actually equals self (impossible except case_only).
            let _ = self_idx;
            None
        };

        // Process duplicate destination groups first, then singletons, in deterministic order.
        for (dst_key, group) in by_dst {
            if group.len() > 1 {
                match on_conflict {
                    ConflictPolicy::Fail => {
                        fatal_conflicts.push(format!(
                            "multiple files ({}) map to the same destination '{}'",
                            group.len(),
                            relative_local_path(output_dir, &candidates[group[0]].dst_full)
                        ));
                    }
                    ConflictPolicy::Skip => {
                        // Skip ALL competing movers to avoid picking an arbitrary winner.
                        let reason = format!(
                            "destination '{}' is targeted by {} competing items",
                            relative_local_path(output_dir, &candidates[group[0]].dst_full),
                            group.len()
                        );
                        for idx in group {
                            newly_skipped.push((idx, reason.clone()));
                        }
                    }
                    ConflictPolicy::Suffix => {
                        for (pos, idx) in group.into_iter().enumerate() {
                            let try_base = pos == 0
                                && is_dst_blocked(
                                    &candidates[idx].dst_full,
                                    idx,
                                    candidates[idx].is_case_only,
                                    &claimed_dst_keys,
                                    &moving_src_keys,
                                    &occupied_static,
                                    &planned_dir_keys,
                                )
                                .is_none();
                            if try_base {
                                claimed_dst_keys.insert(dst_key.clone());
                                continue;
                            }
                            if let Some((new_dst, new_db_path)) = find_free_suffixed_dst(
                                output_dir,
                                target_style,
                                subdirs,
                                &candidates[idx],
                                &claimed_dst_keys,
                                &moving_src_keys,
                                &occupied_static,
                                &planned_dir_keys,
                                case_insensitive,
                            ) {
                                let new_key = norm_path_key(&new_dst, case_insensitive);
                                candidates[idx].dst_full = new_dst;
                                candidates[idx].dst_db_local_path = new_db_path;
                                candidates[idx].is_case_only = is_case_or_norm_only_rename(
                                    &candidates[idx].src_full,
                                    &candidates[idx].dst_full,
                                    case_insensitive,
                                );
                                claimed_dst_keys.insert(new_key);
                                changed = true;
                            } else {
                                newly_skipped.push((
                                    idx,
                                    "exhausted conflict suffixes (2..=9999)".to_owned(),
                                ));
                            }
                        }
                    }
                }
                continue;
            }

            let idx = group[0];
            if let Some(reason) = is_dst_blocked(
                &candidates[idx].dst_full,
                idx,
                candidates[idx].is_case_only,
                &claimed_dst_keys,
                &moving_src_keys,
                &occupied_static,
                &planned_dir_keys,
            ) {
                match on_conflict {
                    ConflictPolicy::Fail => {
                        fatal_conflicts.push(reason);
                    }
                    ConflictPolicy::Skip => {
                        newly_skipped.push((idx, reason));
                    }
                    ConflictPolicy::Suffix => {
                        if let Some((new_dst, new_db_path)) = find_free_suffixed_dst(
                            output_dir,
                            target_style,
                            subdirs,
                            &candidates[idx],
                            &claimed_dst_keys,
                            &moving_src_keys,
                            &occupied_static,
                            &planned_dir_keys,
                            case_insensitive,
                        ) {
                            let new_key = norm_path_key(&new_dst, case_insensitive);
                            candidates[idx].dst_full = new_dst;
                            candidates[idx].dst_db_local_path = new_db_path;
                            candidates[idx].is_case_only = is_case_or_norm_only_rename(
                                &candidates[idx].src_full,
                                &candidates[idx].dst_full,
                                case_insensitive,
                            );
                            claimed_dst_keys.insert(new_key);
                            changed = true;
                        } else {
                            newly_skipped.push((idx, reason));
                        }
                    }
                }
            } else {
                claimed_dst_keys.insert(dst_key);
            }
        }

        if !fatal_conflicts.is_empty() {
            break;
        }

        if !newly_skipped.is_empty() {
            for (idx, reason) in newly_skipped {
                if active_set.remove(&idx) {
                    let sk = norm_path_key(&candidates[idx].src_full, case_insensitive);
                    occupied_static.insert(sk);
                    conflict_skipped.push((idx, reason));
                    changed = true;
                }
            }
        }

        if !changed {
            break;
        }
    }

    // Re-check if any suffixed item ended up equal to its own `src_full`.
    let mut suffixed_unchanged = Vec::new();
    for &idx in &active_set {
        if candidates[idx].src_full == candidates[idx].dst_full {
            suffixed_unchanged.push(idx);
        }
    }
    for idx in suffixed_unchanged {
        active_set.remove(&idx);
        if candidates[idx].needs_db_relink
            || matches!(
                candidates[idx].db_target,
                DbUpdateTarget::BackfillLegacyPage { .. }
            )
        {
            relink_only_indices.push(idx);
        } else {
            unchanged_indices.push(idx);
        }
    }

    // Build dependency-ordered execution units (topological leaf chains + 2-phase cycle breaking).
    let mut units: Vec<Vec<PlanStep>> = Vec::new();
    let mut two_phase_indices: HashSet<usize> = HashSet::new();
    let mut reserved_temps: HashSet<String> = HashSet::new();

    if fatal_conflicts.is_empty() {
        // 1. Emit case-only / normalization-only 1-cycles as atomic 2-phase units first.
        let case_only_list: Vec<usize> = active_set
            .iter()
            .copied()
            .filter(|&idx| candidates[idx].is_case_only)
            .collect();
        for idx in case_only_list {
            active_set.remove(&idx);
            let temp_path = make_stage_temp_path(
                &candidates[idx].src_full,
                &mut reserved_temps,
                case_insensitive,
            );
            two_phase_indices.insert(idx);
            units.push(vec![
                PlanStep::StageToTemp {
                    idx,
                    temp_path: temp_path.clone(),
                },
                PlanStep::FinalizeFromTemp { idx, temp_path },
            ]);
        }

        // 2. Group remaining active movers into weakly connected dependency components so that
        //    dependency chains (`B -> C`, then `A -> B`) and cycles each form ONE ordered unit
        //    where any disk or DB failure immediately aborts all downstream dependent moves (F6).
        let active_src_keys: HashMap<String, usize> = active_set
            .iter()
            .map(|&idx| {
                (
                    norm_path_key(&candidates[idx].src_full, case_insensitive),
                    idx,
                )
            })
            .collect();

        // Directed dependency: `idx` is blocked by every mover in `blockers_map[idx]` whose
        // `src_full` occupies `idx`'s `dst_full` or a proper ancestor directory of `dst_full`.
        let mut blockers_map: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut undir_adj: HashMap<usize, Vec<usize>> = HashMap::new();
        for &idx in &active_set {
            let mut blockers: Vec<usize> = Vec::new();
            let dk = norm_path_key(&candidates[idx].dst_full, case_insensitive);
            if let Some(&b) = active_src_keys.get(&dk)
                && b != idx
            {
                blockers.push(b);
            }
            for anc in proper_ancestors_inside(output_dir, &candidates[idx].dst_full) {
                let ak = norm_path_key(&anc, case_insensitive);
                if let Some(&b) = active_src_keys.get(&ak)
                    && b != idx
                    && !blockers.contains(&b)
                {
                    blockers.push(b);
                }
            }
            for &b in &blockers {
                undir_adj.entry(idx).or_default().push(b);
                undir_adj.entry(b).or_default().push(idx);
            }
            blockers_map.insert(idx, blockers);
        }

        let mut visited_comp: HashSet<usize> = HashSet::new();
        let ordered_active: Vec<usize> = active_set.iter().copied().collect();
        for seed in ordered_active {
            if !visited_comp.insert(seed) {
                continue;
            }
            let mut comp: BTreeSet<usize> = BTreeSet::new();
            let mut queue: VecDeque<usize> = VecDeque::new();
            comp.insert(seed);
            queue.push_back(seed);
            while let Some(node) = queue.pop_front() {
                if let Some(neighbors) = undir_adj.get(&node) {
                    for &nbr in neighbors {
                        if visited_comp.insert(nbr) {
                            comp.insert(nbr);
                            queue.push_back(nbr);
                        }
                    }
                }
            }

            let mut comp_unit: Vec<PlanStep> = Vec::new();
            while !comp.is_empty() {
                let blocker_in_comp = |idx: usize, rem: &BTreeSet<usize>| -> Option<usize> {
                    blockers_map
                        .get(&idx)
                        .and_then(|bs| bs.iter().copied().find(|b| rem.contains(b)))
                };

                let free_leaves: Vec<usize> = comp
                    .iter()
                    .copied()
                    .filter(|&idx| blocker_in_comp(idx, &comp).is_none())
                    .collect();

                if !free_leaves.is_empty() {
                    for idx in free_leaves {
                        comp.remove(&idx);
                        active_set.remove(&idx);
                        comp_unit.push(PlanStep::Direct(idx));
                    }
                    continue;
                }

                // Every remaining mover in this component is blocked -> walk blocker links to find a cycle!
                let start = *comp.iter().next().unwrap();
                let mut visited_order: Vec<usize> = Vec::new();
                let mut visited_pos: HashMap<usize, usize> = HashMap::new();
                let mut cur = start;
                let cycle_nodes: Vec<usize> = loop {
                    if let Some(&pos) = visited_pos.get(&cur) {
                        break visited_order[pos..].to_vec();
                    }
                    visited_pos.insert(cur, visited_order.len());
                    visited_order.push(cur);
                    match blocker_in_comp(cur, &comp) {
                        Some(next) => cur = next,
                        None => break vec![cur],
                    }
                };

                let breaker = cycle_nodes[0];
                let temp_path = make_stage_temp_path(
                    &candidates[breaker].src_full,
                    &mut reserved_temps,
                    case_insensitive,
                );
                two_phase_indices.insert(breaker);

                comp_unit.push(PlanStep::StageToTemp {
                    idx: breaker,
                    temp_path: temp_path.clone(),
                });
                comp.remove(&breaker);
                active_set.remove(&breaker);

                // In `cycle_nodes = [c0, c1, ..., c_{k-1}]`, `c_i` is blocked by `c_{i+1}`, and
                // `c_{k-1}` is blocked by `c0` (the breaker!). Now that `c0` is staged, `c_{k-1}`
                // is free first, then `c_{k-2}`, ..., down to `c1`!
                for &node in cycle_nodes[1..].iter().rev() {
                    comp.remove(&node);
                    active_set.remove(&node);
                    comp_unit.push(PlanStep::Direct(node));
                }
                comp_unit.push(PlanStep::FinalizeFromTemp {
                    idx: breaker,
                    temp_path,
                });
            }

            if !comp_unit.is_empty() {
                units.push(comp_unit);
            }
        }
    }

    RenamePlan {
        candidates,
        units,
        two_phase_indices,
        relink_only_indices,
        unchanged_indices,
        conflict_skipped,
        fatal_conflicts,
    }
}

#[allow(clippy::too_many_arguments)]
fn find_free_suffixed_dst(
    output_dir: &Path,
    target_style: FilenameStyle,
    subdirs: SubdirPolicy,
    cand: &CandidateMove,
    claimed_dst_keys: &HashSet<String>,
    moving_src_keys: &HashMap<String, usize>,
    occupied_static: &HashSet<String>,
    planned_dir_keys: &HashSet<String>,
    case_insensitive: bool,
) -> Option<(PathBuf, String)> {
    let ctx = FilenameContext {
        aid: cand.media_id,
        bv_id: &cand.bv_id,
        up_name: cand.up_name.as_deref(),
        up_id: cand.up_id,
        title: &cand.title,
        cid: cand.cid,
        page: i64::from(cand.page),
        total_pages: cand.total_pages,
        part: &cand.part,
        ext: &cand.ext,
    };
    // Parent directory does not change across suffix numbers: bail out in O(1) if any proper
    // ancestor directory is blocked by a non-directory file or static/claimed destination.
    let ancestor_blocked = proper_ancestors_inside(output_dir, &cand.dst_full)
        .iter()
        .any(|anc| {
            let ak = norm_path_key(anc, case_insensitive);
            claimed_dst_keys.contains(&ak)
                || occupied_static.contains(&ak)
                || (!moving_src_keys.contains_key(&ak)
                    && std::fs::symlink_metadata(anc).is_ok_and(|m| !m.is_dir()))
        });
    if ancestor_blocked {
        return None;
    }

    for n in 2..=MAX_CONFLICT_SUFFIX {
        let (dst_full, db_path, _) = compute_target_paths(
            output_dir,
            target_style,
            subdirs,
            &cand.src_full,
            &ctx,
            Some(n),
        );
        let dk = norm_path_key(&dst_full, case_insensitive);
        if claimed_dst_keys.contains(&dk)
            || occupied_static.contains(&dk)
            || planned_dir_keys.contains(&dk)
        {
            continue;
        }
        let is_self_src = norm_path_key(&cand.src_full, case_insensitive) == dk;
        if !is_self_src
            && !moving_src_keys.contains_key(&dk)
            && std::fs::symlink_metadata(&dst_full).is_ok()
        {
            continue;
        }
        return Some((dst_full, db_path));
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    len: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileIdentity {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                ctime: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                len: meta.len(),
                modified: meta.modified().ok(),
            }
        }
    }

    /// Strict source-unchanged check (P2-5): detects replacements AND in-place edits
    /// (length, mtime, and Unix ctime changes).
    fn matches_same_source(&self, expected: &Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == expected.dev
                && self.ino == expected.ino
                && self.len == expected.len
                && self.modified == expected.modified
                && self.ctime == expected.ctime
                && self.ctime_nsec == expected.ctime_nsec
        }
        #[cfg(not(unix))]
        {
            self.len == expected.len && self.modified == expected.modified
        }
    }

    /// Hard-link identity check (P2-4): `std::fs::hard_link` increments `st_nlink` and updates
    /// Unix `ctime`, so compare `(dev, ino, len, modified)` against the pre-link snapshot.
    fn matches_same_hardlink(&self, pre_link: &Self) -> bool {
        #[cfg(unix)]
        {
            self.dev == pre_link.dev
                && self.ino == pre_link.ino
                && self.len == pre_link.len
                && self.modified == pre_link.modified
        }
        #[cfg(not(unix))]
        {
            self.len == pre_link.len && self.modified == pre_link.modified
        }
    }
}

#[derive(Debug)]
struct PendingCrossDeviceUnlink {
    src_path: PathBuf,
    expected_identity: FileIdentity,
}

#[derive(Debug)]
enum MoveOutcome {
    Renamed,
    CrossDevicePendingUnlink(PendingCrossDeviceUnlink),
}

#[derive(Debug)]
enum MoveError {
    AlreadyExists(anyhow::Error),
    Other(anyhow::Error),
}

impl MoveError {
    fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::AlreadyExists(e) | Self::Other(e) => e,
        }
    }
}

/// Owned RAII cleanup guard armed strictly AFTER `create_new(true)` succeeds so pre-existing
/// staging files can never be deleted on open/collision errors (F3).
struct RemoveFileGuard {
    path: Option<PathBuf>,
}

impl RemoveFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for RemoveFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn fsync_dir_best_effort(dir: &Path) {
    #[cfg(unix)]
    {
        let target = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        if let Ok(d) = std::fs::File::open(target) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

/// Verify post-move destination exists as a regular non-symlink file and extract `(size, inode)`
/// (F30: never silently record `(None, None)` while reporting `Renamed`).
fn verified_file_size_and_inode(path: &Path) -> Result<(Option<i64>, Option<i64>)> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("Failed inspecting destination '{}'", path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(anyhow!(
            "Destination '{}' is unexpectedly a symlink",
            path.display()
        ));
    }
    if !meta.file_type().is_file() {
        return Err(anyhow!(
            "Destination '{}' is not a regular file",
            path.display()
        ));
    }
    let (size, inode) = metadata_size_and_inode(&meta);
    Ok((
        i64::try_from(size).ok(),
        inode.and_then(|ino| i64::try_from(ino).ok()),
    ))
}

fn create_unique_exdev_part_file(parent: &Path) -> Result<(std::fs::File, PathBuf), MoveError> {
    let pid = std::process::id();
    for _ in 0..MAX_STAGE_COLLISION_RETRIES {
        let seq = RENAME_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let cand = parent.join(format!(".fav-ren-copy-{pid}-{seq}.part"));
        match OpenOptions::new().write(true).create_new(true).open(&cand) {
            Ok(file) => return Ok((file, cand)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(MoveError::Other(anyhow!(
                    "Failed creating cross-device staging file '{}': {e}",
                    cand.display()
                )));
            }
        }
    }
    Err(MoveError::Other(anyhow!(
        "Exhausted cross-device staging file collision retries in '{}'",
        parent.display()
    )))
}

fn publish_file_no_replace(tmp_src: &Path, dst: &Path) -> Result<(), MoveError> {
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    match std::fs::hard_link(tmp_src, dst) {
        Ok(()) => {
            fsync_dir_best_effort(parent);
            let _ = std::fs::remove_file(tmp_src);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(MoveError::AlreadyExists(anyhow!(
                "Refusing to overwrite existing path '{}' after cross-device copy",
                dst.display()
            )))
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            match std::fs::symlink_metadata(dst) {
                Err(me) if me.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(MoveError::AlreadyExists(anyhow!(
                        "Refusing to overwrite existing path '{}' after cross-device copy",
                        dst.display()
                    )));
                }
                Err(me) => {
                    return Err(MoveError::Other(anyhow!(
                        "Failed inspecting destination '{}' before cross-device publish: {me}",
                        dst.display()
                    )));
                }
            }
            std::fs::rename(tmp_src, dst).map_err(|re| {
                MoveError::Other(anyhow!(
                    "Failed atomically placing cross-device copy '{}' -> '{}': {re}",
                    tmp_src.display(),
                    dst.display()
                ))
            })?;
            fsync_dir_best_effort(parent);
            Ok(())
        }
        Err(e) => Err(MoveError::Other(anyhow!(
            "Failed atomically linking cross-device copy '{}' -> '{}': {e}",
            tmp_src.display(),
            dst.display()
        ))),
    }
}

/// Cross-device copy helper (F3, F4, F5):
/// 1. Opens and verifies `src` matches recorded `(dev, ino)` BEFORE creating any staging file.
/// 2. Writes to `dst_parent/.fav-ren-copy-{pid}-{seq}.part` (excluded from `DiskIndex::scan`!)
///    with collision retries and a post-create RAII `RemoveFileGuard`.
/// 3. Verifies exact byte count and calls `sync_all` BEFORE atomically publishing `.part -> dst`
///    without overwriting an existing `dst`, then best-effort fsyncs `dst_parent`.
fn copy_file_cross_device_safe(
    src: &Path,
    dst: &Path,
    src_meta: &std::fs::Metadata,
) -> Result<PendingCrossDeviceUnlink, MoveError> {
    if src_meta.file_type().is_symlink() {
        return Err(MoveError::Other(anyhow!(
            "Refusing to move symlink '{}'",
            src.display()
        )));
    }
    if !src_meta.file_type().is_file() {
        return Err(MoveError::Other(anyhow!(
            "Refusing to move non-regular file '{}'",
            src.display()
        )));
    }
    let expected_identity = FileIdentity::from_metadata(src_meta);

    // Open `src` FIRST before creating any staging file so open failures never touch staging paths.
    let mut reader = std::fs::File::open(src)
        .map_err(|e| MoveError::Other(anyhow!("Failed opening source '{}': {e}", src.display())))?;
    let open_meta = reader.metadata().map_err(|e| {
        MoveError::Other(anyhow!(
            "Failed inspecting open source '{}': {e}",
            src.display()
        ))
    })?;
    let open_identity = FileIdentity::from_metadata(&open_meta);
    if !open_meta.file_type().is_file() || !open_identity.matches_same_source(&expected_identity) {
        return Err(MoveError::Other(anyhow!(
            "Source '{}' changed identity before cross-device copy",
            src.display()
        )));
    }
    let expected_len = open_meta.len();

    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (mut writer, tmp_part) = create_unique_exdev_part_file(parent)?;
    // Arm RAII cleanup strictly AFTER `create_new(true)` succeeded!
    let mut cleanup_guard = RemoveFileGuard::new(tmp_part.clone());

    let copied = std::io::copy(&mut reader, &mut writer).map_err(|e| {
        MoveError::Other(anyhow!(
            "Failed copying '{}' -> '{}': {e}",
            src.display(),
            tmp_part.display()
        ))
    })?;
    writer.sync_all().map_err(|e| {
        MoveError::Other(anyhow!(
            "Failed syncing staging file '{}': {e}",
            tmp_part.display()
        ))
    })?;
    let written_len = writer
        .metadata()
        .map_err(|e| {
            MoveError::Other(anyhow!(
                "Failed inspecting staging file '{}': {e}",
                tmp_part.display()
            ))
        })?
        .len();
    drop(writer);

    let post_src_meta = reader.metadata().map_err(|e| {
        MoveError::Other(anyhow!(
            "Failed re-checking source '{}': {e}",
            src.display()
        ))
    })?;
    let post_src_id = FileIdentity::from_metadata(&post_src_meta);
    let post_src_len = post_src_meta.len();
    if copied != expected_len
        || written_len != expected_len
        || post_src_len != expected_len
        || !post_src_id.matches_same_source(&expected_identity)
    {
        return Err(MoveError::Other(anyhow!(
            "Source '{}' changed during cross-device copy (expected {expected_len}, copied {copied}, written {written_len}, current source {post_src_len})",
            src.display()
        )));
    }

    publish_file_no_replace(&tmp_part, dst)?;
    // Publication succeeded (`hard_link` already removed `tmp_part`, or `rename` moved it to `dst`).
    cleanup_guard.disarm();

    Ok(PendingCrossDeviceUnlink {
        src_path: src.to_path_buf(),
        expected_identity,
    })
}

/// Verify `old_src` still refers to the exact same `(dev, ino)` recorded before the EXDEV copy
/// before unlinking it, surfacing any identity mismatch or unlink failure as an error (F4).
fn unlink_verified_cross_device_source(pending: &PendingCrossDeviceUnlink) -> Result<()> {
    let meta = match std::fs::symlink_metadata(&pending.src_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(anyhow!(
                "source '{}' disappeared before cross-device cleanup",
                pending.src_path.display()
            ));
        }
        Err(e) => {
            return Err(anyhow!(
                "failed inspecting source '{}' before cross-device cleanup: {e}",
                pending.src_path.display()
            ));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(anyhow!(
            "refusing to unlink '{}': path was replaced by a symlink during cross-device copy",
            pending.src_path.display()
        ));
    }
    let current_id = FileIdentity::from_metadata(&meta);
    if !current_id.matches_same_source(&pending.expected_identity) {
        return Err(anyhow!(
            "refusing to unlink '{}': file identity changed during cross-device copy (replacement file preserved)",
            pending.src_path.display()
        ));
    }
    std::fs::remove_file(&pending.src_path).with_context(|| {
        format!(
            "failed removing original source '{}' after cross-device copy",
            pending.src_path.display()
        )
    })
}

/// Atomically move `src -> dst` without ever clobbering an existing file at `dst` (F2, F30):
/// - Inspects `symlink_metadata(src)` upfront, uniformly refusing symlinks and non-regular files.
/// - Uses stdlib `std::fs::hard_link(src, dst)` (atomic `AlreadyExists` failure!) followed by
///   `std::fs::remove_file(src)` (rolling back `dst` only if `src` is still intact).
/// - Falls back to checked `rename` only if `hard_link` returns `Unsupported`/`PermissionDenied`
///   (e.g. FAT/exFAT/SMB), or to crash-safe `.part` copy on `CrossesDevices`.
fn move_file_safe(src: &Path, dst: &Path) -> Result<MoveOutcome, MoveError> {
    let src_meta = std::fs::symlink_metadata(src).map_err(|e| {
        MoveError::Other(anyhow!("Failed inspecting source '{}': {e}", src.display()))
    })?;
    if src_meta.file_type().is_symlink() {
        return Err(MoveError::Other(anyhow!(
            "Refusing to move symlink '{}'",
            src.display()
        )));
    }
    if !src_meta.file_type().is_file() {
        return Err(MoveError::Other(anyhow!(
            "Refusing to move non-regular file '{}'",
            src.display()
        )));
    }
    let src_id = FileIdentity::from_metadata(&src_meta);

    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| {
            MoveError::Other(anyhow!(
                "Failed to create destination directory '{}': {e}",
                parent.display()
            ))
        })?;
    }
    let dst_parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    match std::fs::hard_link(src, dst) {
        Ok(()) => match std::fs::remove_file(src) {
            Ok(()) => {
                fsync_dir_best_effort(dst_parent);
                Ok(MoveOutcome::Renamed)
            }
            Err(remove_err) => {
                // Only roll back `dst` if BOTH `src` AND `dst` still refer to the exact same
                // hard-linked file we created (P2-4) so we never delete the only surviving link
                // or a concurrently replaced `dst`!
                let cur_src = std::fs::symlink_metadata(src)
                    .ok()
                    .filter(|m| !m.file_type().is_symlink())
                    .map(|m| FileIdentity::from_metadata(&m));
                let cur_dst = std::fs::symlink_metadata(dst)
                    .ok()
                    .filter(|m| !m.file_type().is_symlink())
                    .map(|m| FileIdentity::from_metadata(&m));
                if let (Some(src_now), Some(dst_now)) = (cur_src, cur_dst)
                    && src_now.matches_same_hardlink(&src_id)
                    && dst_now.matches_same_hardlink(&src_id)
                    && dst_now.matches_same_source(&src_now)
                {
                    let _ = std::fs::remove_file(dst);
                }
                Err(MoveError::Other(anyhow!(
                    "Linked '{}' -> '{}' but failed removing source '{}': {remove_err}",
                    src.display(),
                    dst.display(),
                    src.display()
                )))
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(MoveError::AlreadyExists(anyhow!(
                "Refusing to overwrite existing path '{}' during rename",
                dst.display()
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_file_cross_device_safe(src, dst, &src_meta)
                .map(MoveOutcome::CrossDevicePendingUnlink)
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            match std::fs::symlink_metadata(dst) {
                Err(me) if me.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(MoveError::AlreadyExists(anyhow!(
                        "Refusing to overwrite existing path '{}' during rename",
                        dst.display()
                    )));
                }
                Err(me) => {
                    return Err(MoveError::Other(anyhow!(
                        "Failed inspecting destination '{}' before fallback rename: {me}",
                        dst.display()
                    )));
                }
            }
            match std::fs::rename(src, dst) {
                Ok(()) => {
                    fsync_dir_best_effort(dst_parent);
                    Ok(MoveOutcome::Renamed)
                }
                Err(re) if re.kind() == std::io::ErrorKind::CrossesDevices => {
                    copy_file_cross_device_safe(src, dst, &src_meta)
                        .map(MoveOutcome::CrossDevicePendingUnlink)
                }
                Err(re) => Err(MoveError::Other(anyhow!(
                    "Failed renaming '{}' -> '{}': {re}",
                    src.display(),
                    dst.display()
                ))),
            }
        }
        Err(e) => Err(MoveError::Other(anyhow!(
            "Failed linking '{}' -> '{}': {e}",
            src.display(),
            dst.display()
        ))),
    }
}

/// Stage `src` to `planned_temp`, atomically retrying with fresh sibling `.fav-ren-*` names if
/// another process concurrently created `planned_temp` between plan time and execution (F2).
fn stage_file_to_unique_temp(src: &Path, planned_temp: &Path) -> Result<(PathBuf, MoveOutcome)> {
    let parent = planned_temp
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| src.parent().filter(|p| !p.as_os_str().is_empty()))
        .unwrap_or_else(|| Path::new("."));
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    let pid = std::process::id();

    let mut candidate = planned_temp.to_path_buf();
    for _ in 0..MAX_STAGE_COLLISION_RETRIES {
        match move_file_safe(src, &candidate) {
            Ok(outcome) => return Ok((candidate, outcome)),
            Err(MoveError::AlreadyExists(_)) => {
                let seq = RENAME_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
                candidate = parent.join(format!(".fav-ren-{pid}-{seq}.{ext}"));
            }
            Err(MoveError::Other(e)) => return Err(e),
        }
    }
    Err(anyhow!(
        "Exhausted staging temp-path collision retries for '{}'",
        src.display()
    ))
}

/// Returns `Some(false)` iff `dir` is a lexical descendant of `base` whose intermediate and leaf
/// directory components under `base` are ALL real non-symlink directories; `Some(true)` if any
/// component traverses a symlink / non-dir / `..`; `None` if `dir` does not start with `base`.
fn path_traverses_symlink_under(base: &Path, dir: &Path) -> Option<bool> {
    let rel = dir.strip_prefix(base).ok()?;
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                    return Some(true);
                };
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Some(true);
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// Remove empty directories vacated by cross-directory moves strictly inside `output_dir`,
/// sorted deepest-first. Inspects every component from `output_dir` down to each vacated dir via
/// `symlink_metadata` BEFORE canonicalizing (P2-15) so internal directory symlinks are never
/// followed or broken, and verifies strict canonical containment before removing real empty dirs
/// (never removing `output_dir`, `.fav`, `.fav-tmp`, symlinks, or non-empty dirs) (F1).
fn prune_vacated_empty_dirs(output_dir: &Path, vacated: &BTreeSet<PathBuf>) -> usize {
    let Ok(canon_output_dir) = std::fs::canonicalize(output_dir) else {
        return 0;
    };

    let mut unique_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for d in vacated {
        let traverses_symlink = path_traverses_symlink_under(output_dir, d)
            .or_else(|| path_traverses_symlink_under(&canon_output_dir, d))
            .unwrap_or(true);
        if traverses_symlink {
            continue;
        }
        let Ok(canon_d) = std::fs::canonicalize(d) else {
            continue;
        };
        if canon_d.starts_with(&canon_output_dir) && canon_d != canon_output_dir {
            unique_dirs.insert(canon_d);
        }
    }

    let mut dirs: Vec<PathBuf> = unique_dirs.into_iter().collect();
    // Deepest first so nested empty trees collapse cleanly in one pass.
    dirs.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| a.cmp(b))
    });

    let mut pruned = 0usize;
    let mut seen_pruned: HashSet<PathBuf> = HashSet::new();

    for start_dir in dirs {
        let mut cur = start_dir;
        while cur.starts_with(&canon_output_dir) && cur != canon_output_dir {
            if seen_pruned.contains(&cur) {
                break;
            }
            if cur
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == ".fav" || n == ".fav-tmp")
            {
                break;
            }
            // Re-verify real directory and strict canonical containment right before `remove_dir`.
            let Ok(meta) = std::fs::symlink_metadata(&cur) else {
                break;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                break;
            }
            let Ok(verified) = std::fs::canonicalize(&cur) else {
                break;
            };
            if verified != cur
                || !verified.starts_with(&canon_output_dir)
                || verified == canon_output_dir
            {
                break;
            }
            match std::fs::remove_dir(&verified) {
                Ok(()) => {
                    seen_pruned.insert(verified.clone());
                    pruned += 1;
                    match verified.parent() {
                        Some(p) => cur = p.to_path_buf(),
                        None => break,
                    }
                }
                Err(_) => break, // Non-empty (e.g. sidecar .nfo/.srt) or already gone.
            }
        }
    }
    pruned
}

async fn validate_rename_scope(
    ctx: &AppContext,
    opts: &RenameOptions,
    target_media_ids: &[i64],
) -> AppResult<()> {
    for &set_id in &opts.set_ids {
        let set_row = ctx.db.get_set(set_id).await.map_err(AppError::usage)?;
        if !opts.include_inactive {
            if set_row.state != SetState::Active.as_str() {
                return Err(AppError::usage(anyhow!(
                    "Set<{set_id} {}> is {} (not Active). Pass --all to include inactive sets/UPs.",
                    set_row.name,
                    set_row.state
                )));
            }
            if !ctx.db.is_set_owned_by_active_account(set_id).await? {
                return Err(AppError::usage(anyhow!(
                    "Set<{set_id} {}> is not owned by any Active account. Pass --all to include inactive sets/UPs.",
                    set_row.name
                )));
            }
        }
    }

    for &up_id in &opts.up_ids {
        let up_row = ctx.db.get_up(up_id).await.map_err(AppError::usage)?;
        if !opts.include_inactive {
            if up_row.state != UpState::Active.as_str() {
                return Err(AppError::usage(anyhow!(
                    "UP<{up_id} {}> is {} (not Active). Pass --all to include inactive sets/UPs.",
                    up_row.name,
                    up_row.state
                )));
            }
            if !ctx.db.is_up_followed_by_active_account(up_id).await? {
                return Err(AppError::usage(anyhow!(
                    "UP<{up_id} {}> is not followed by any Active account. Pass --all to include inactive sets/UPs.",
                    up_row.name
                )));
            }
        }
    }

    if !opts.include_inactive {
        for &media_id in target_media_ids {
            if !ctx.db.is_media_active(media_id).await? {
                let row = ctx.db.get_media(media_id).await?;
                return Err(AppError::usage(anyhow!(
                    "Media '{}' (av{media_id}) belongs to an inactive set/UP. Pass --all to include inactive sets/UPs.",
                    row.bv_id
                )));
            }
        }
    }

    Ok(())
}

struct FetchMetaResult {
    fetched: HashMap<i64, MediaInfoData>,
    errors: HashMap<i64, String>,
    expired_account_ids: Vec<i64>,
    all_active_accounts_expired: bool,
}

async fn fetch_missing_metadata(
    ctx: &AppContext,
    media_ids: &[i64],
    read_only: bool,
) -> AppResult<FetchMetaResult> {
    if media_ids.is_empty() {
        return Ok(FetchMetaResult {
            fetched: HashMap::new(),
            errors: HashMap::new(),
            expired_account_ids: Vec::new(),
            all_active_accounts_expired: false,
        });
    }

    let accounts = ctx.db.active_accounts().await?;
    let mut sessions: Vec<(Option<i64>, String, BiliClient)> = Vec::new();
    for acct in accounts {
        let client = ctx.client_for_account(&acct.cookies)?;
        sessions.push((Some(acct.account_id), acct.name, client));
    }
    let has_active_accounts = !sessions.is_empty();
    if sessions.is_empty() {
        warn!("No active workspace account found; fetching missing metadata anonymously.");
        sessions.push((None, "anonymous".to_owned(), ctx.anonymous_client()?));
    }

    let concurrency = ctx.effective_api_concurrency();
    let mut remaining: Vec<i64> = media_ids.to_vec();
    let mut fetched: HashMap<i64, MediaInfoData> = HashMap::new();
    let mut errors: HashMap<i64, String> = HashMap::new();
    let mut expired_account_ids: Vec<i64> = Vec::new();
    let mut expired_accounts = 0usize;

    for (acct_id, acct_name, client) in &sessions {
        if remaining.is_empty() {
            break;
        }
        if let Err(e) = client.ensure_anti_bot_cookies().await {
            debug!("Could not bootstrap anti-bot cookies for {acct_name}: {e:#}");
        }

        let batch = std::mem::take(&mut remaining);
        let mut retry_next = Vec::new();
        let mut session_expired = false;

        let mut stream = futures::stream::iter(batch)
            .map(|aid| {
                let client = client.clone();
                async move { (aid, client.media_info(aid).await) }
            })
            .buffer_unordered(concurrency);

        while let Some((aid, res)) = stream.next().await {
            match res {
                Ok(info) => {
                    fetched.insert(aid, info);
                }
                Err(e) => {
                    if acct_id.is_some()
                        && e.downcast_ref::<BiliApiError>()
                            .is_some_and(BiliApiError::is_auth_expired)
                    {
                        retry_next.push(aid);
                        if !session_expired {
                            session_expired = true;
                            expired_accounts += 1;
                            if let Some(id) = acct_id {
                                expired_account_ids.push(*id);
                                if !read_only {
                                    let _ =
                                        ctx.db.set_account_state(*id, AccountState::Expired).await;
                                }
                            }
                            warn!(
                                "Account<{acct_name}> session expired while fetching metadata; trying next account."
                            );
                        }
                    } else {
                        errors.insert(aid, format!("{e:#}"));
                    }
                }
            }
        }
        remaining = retry_next;
    }

    let all_active_accounts_expired =
        has_active_accounts && expired_accounts == sessions.len() && fetched.is_empty();
    for aid in remaining {
        errors
            .entry(aid)
            .or_insert_with(|| "account session expired before metadata fetch".to_owned());
    }

    Ok(FetchMetaResult {
        fetched,
        errors,
        expired_account_ids,
        all_active_accounts_expired,
    })
}

/// Verify strict 1-to-1 correspondence between a 0-page legacy media's on-disk files and `/view`
/// `info.pages` before allowing DB `media_page` backfill (`#9` item 3).
async fn match_legacy_files_to_pages_1to1<'a>(
    media_id: i64,
    media_title: &str,
    up_name: Option<&str>,
    paths: &[PathBuf],
    pages: &'a [Page],
    muxer: &dyn Muxer,
) -> Option<Vec<(PathBuf, &'a Page)>> {
    if paths.is_empty() || pages.is_empty() || paths.len() > pages.len() {
        return None;
    }
    // Reject malformed duplicate CIDs in remote page list.
    let unique_remote_cids: HashSet<i64> = pages.iter().map(|pg| pg.cid).collect();
    if unique_remote_cids.len() != pages.len() {
        return None;
    }

    if pages.len() == 1 && paths.len() == 1 {
        let p = &paths[0];
        let pg = &pages[0];
        // Container tag check if present
        if let Ok(Some(raw)) = muxer.read_comment_tag(p).await
            && let Some((tag_aid, tag_cid)) = parse_comment_tag(&raw)
            && (tag_aid != media_id || tag_cid != pg.cid)
        {
            return None;
        }
        let res = evaluate_page_marker(p, pg.page as i32, &pg.part, media_title, up_name, false);
        if matches!(res, PageMatchResult::Contradiction(_)) {
            return None;
        }
        return Some(vec![(p.clone(), pg)]);
    }

    // Multi-page: every file MUST map unambiguously to a distinct `Page` (via tag or page marker).
    let mut used_cids: HashSet<i64> = HashSet::new();
    let mut mapped: Vec<(PathBuf, &'a Page)> = Vec::with_capacity(paths.len());

    for p in paths {
        // 1. Authoritative container tag match (`fav:aid=<aid>;cid=<cid>`).
        if let Ok(Some(raw)) = muxer.read_comment_tag(p).await
            && let Some((tag_aid, tag_cid)) = parse_comment_tag(&raw)
        {
            if tag_aid != media_id {
                return None;
            }
            let pg = pages.iter().find(|pg| pg.cid == tag_cid)?;
            if !used_cids.insert(pg.cid) {
                return None;
            }
            mapped.push((p.clone(), pg));
            continue;
        }

        // 2. Canonical/strong page marker matching against `info.pages`.
        let mut strong: Vec<&'a Page> = Vec::new();
        let mut canonical: Vec<&'a Page> = Vec::new();
        for pg in pages {
            match evaluate_page_marker(p, pg.page as i32, &pg.part, media_title, up_name, true) {
                PageMatchResult::StrongMatch => strong.push(pg),
                PageMatchResult::CanonicalMatch => canonical.push(pg),
                _ => {}
            }
        }
        let chosen = if strong.len() == 1 {
            strong[0]
        } else if strong.is_empty() && canonical.len() == 1 {
            canonical[0]
        } else {
            return None;
        };
        if !used_cids.insert(chosen.cid) {
            return None;
        }
        mapped.push((p.clone(), chosen));
    }

    Some(mapped)
}

/// Render a [`RenameReport`] in the requested [`OutputFormat`].
pub fn render_rename_report(
    report: &RenameReport,
    format: OutputFormat,
    table_opts: TableOptions,
) -> Result<String> {
    match format {
        OutputFormat::Json => Ok(serde_json::to_string_pretty(report)?),
        OutputFormat::Jsonl => render_jsonl(&report.items),
        OutputFormat::Tsv => Ok(render_tsv(
            [
                "media_id", "bv_id", "page", "status", "old_path", "new_path", "detail",
            ],
            report.items.iter().map(|i| {
                [
                    i.media_id.to_string(),
                    i.bv_id.clone(),
                    i.page.map(|p| p.to_string()).unwrap_or_default(),
                    i.status.as_str().to_owned(),
                    i.old_path.clone().unwrap_or_default(),
                    i.new_path.clone().unwrap_or_default(),
                    i.detail.clone().unwrap_or_default(),
                ]
            }),
        )),
        OutputFormat::Ids => {
            let mut seen = BTreeSet::new();
            let mut ids = Vec::new();
            for item in &report.items {
                if matches!(
                    item.status,
                    RenameItemStatus::Planned
                        | RenameItemStatus::Renamed
                        | RenameItemStatus::RelinkedOnly
                ) && seen.insert(item.media_id)
                {
                    ids.push(item.bv_id.clone());
                }
            }
            Ok(render_ids(ids))
        }
        OutputFormat::Table => {
            let shown: Vec<&RenameItem> = report
                .items
                .iter()
                .filter(|i| i.status != RenameItemStatus::Unchanged)
                .collect();
            if shown.is_empty() {
                return Ok(String::new());
            }
            Ok(render_table(
                ["bv_id", "page", "status", "from", "to"],
                shown.iter().map(|i| {
                    [
                        i.bv_id.clone(),
                        i.page
                            .map(|p| format!("P{p}"))
                            .unwrap_or_else(|| "-".to_owned()),
                        i.status.as_str().to_owned(),
                        table_opts.format_cell(i.old_path.as_deref().unwrap_or("-"), 40),
                        table_opts.format_cell(i.new_path.as_deref().unwrap_or("-"), 48),
                    ]
                }),
                table_opts,
            ))
        }
    }
}

/// Validate mutually exclusive rename flags and fail fast with [`AppError::usage`] (Exit 2)
/// in non-interactive / non-TTY sessions when neither `--dry-run` nor `--apply` is specified,
/// BEFORE acquiring `WorkspaceLock` or performing any disk, DB, or network work.
pub(crate) fn ensure_rename_execution_mode(
    opts: &RenameOptions,
    non_interactive: bool,
) -> AppResult<()> {
    if opts.dry_run && opts.apply {
        return Err(AppError::usage(anyhow!(
            "Cannot combine `--dry-run` with `--apply` / `--yes`."
        )));
    }
    if !opts.recheck && opts.deep {
        return Err(AppError::usage(anyhow!(
            "Cannot combine `--no-recheck` with `--deep`."
        )));
    }
    if !opts.dry_run && !opts.apply && (non_interactive || !Term::stderr().is_term()) {
        return Err(AppError::usage(anyhow!(
            "Pass --apply (or --yes) to execute renames non-interactively, or --dry-run to preview."
        )));
    }
    Ok(())
}

/// Atomically persist a backfilled 0-page legacy media's `media_page` rows in ONE SQLite
/// transaction:
/// - Upserts the currently moved/relinked page as `Completed` with its latest path/size/inode.
/// - Seeds all remaining pages from `/view` (`on_conflict_do_nothing`): matched siblings as
///   `Completed` at their pre-move disk path, unmatched siblings as `Pending` (`None` path).
/// - If any page from `/view` was unmatched on disk, transitions `media.state` to `Pending` in the
///   same transaction so `reconcile`/`pull` never silently orphans missing pages (F19).
#[allow(clippy::too_many_arguments)]
async fn persist_legacy_backfill_page_tx(
    db: &Db,
    media_id: i64,
    cid: i64,
    page: i32,
    part: &str,
    local_path: String,
    file_size: Option<i64>,
    file_inode: Option<i64>,
    plan: &BackfillMediaPlan,
) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let txn = db.conn.begin().await?;

    let active_model = media_page::Model {
        media_id,
        cid,
        page,
        part: part.to_owned(),
        state: MediaPageState::Completed.to_string(),
        local_path: Some(local_path),
        downloaded_at: Some(now),
        file_size,
        file_inode,
    }
    .into_active_model();
    media_page::Entity::insert_many([active_model])
        .on_conflict(
            OnConflict::columns([media_page::Column::MediaId, media_page::Column::Cid])
                .update_columns([
                    media_page::Column::Page,
                    media_page::Column::Part,
                    media_page::Column::State,
                    media_page::Column::LocalPath,
                    media_page::Column::DownloadedAt,
                    media_page::Column::FileSize,
                    media_page::Column::FileInode,
                ])
                .to_owned(),
        )
        .exec_without_returning(&txn)
        .await?;

    let siblings: Vec<media_page::ActiveModel> = plan
        .pages
        .iter()
        .filter(|p| p.cid != cid)
        .map(|p| match &p.matched_pre_move {
            Some((rel, sz, ino)) => media_page::Model {
                media_id,
                cid: p.cid,
                page: p.page,
                part: p.part.clone(),
                state: MediaPageState::Completed.to_string(),
                local_path: Some(rel.clone()),
                downloaded_at: Some(now),
                file_size: *sz,
                file_inode: *ino,
            },
            None => media_page::Model {
                media_id,
                cid: p.cid,
                page: p.page,
                part: p.part.clone(),
                state: MediaPageState::Pending.to_string(),
                local_path: None,
                downloaded_at: None,
                file_size: None,
                file_inode: None,
            },
        })
        .map(|m| m.into_active_model())
        .collect();
    for chunk in siblings.chunks(crate::db::CHUNK_SIZE) {
        media_page::Entity::insert_many(chunk.iter().cloned())
            .on_conflict_do_nothing()
            .exec_without_returning(&txn)
            .await?;
    }

    // P2-14: Persist refreshed `media.title` and valid `media.bv_id` atomically with the
    // backfilled page rows so a follow-up `fav rename` is idempotent instead of flipping back to
    // a stale SQLite title. Guard `media.bv_id` against UNIQUE constraint collisions inside `&txn`.
    let safe_bvid = if let Some(ref bvid) = plan.refreshed_bvid {
        let conflict = media::Entity::find()
            .filter(
                Condition::all()
                    .add(media::Column::BvId.eq(bvid.as_str()))
                    .add(media::Column::Id.ne(media_id)),
            )
            .one(&txn)
            .await?;
        if let Some(other) = conflict {
            warn!(
                media_id,
                other_media_id = other.id,
                bvid = %bvid,
                "Skipping media.bv_id update during legacy backfill due to UNIQUE collision with another row"
            );
            None
        } else {
            Some(bvid.clone())
        }
    } else {
        None
    };

    if plan.refreshed_title.is_some() || safe_bvid.is_some() {
        let mut update = media::Entity::update_many()
            .col_expr(media::Column::UpdatedAt, Expr::value(Some(now)))
            .filter(media::Column::Id.eq(media_id));
        if let Some(ref title) = plan.refreshed_title {
            update = update.col_expr(media::Column::Title, Expr::value(title.clone()));
        }
        if let Some(bvid) = safe_bvid {
            update = update.col_expr(media::Column::BvId, Expr::value(bvid));
        }
        update.exec(&txn).await?;
    }

    if plan.has_unmatched_pages {
        media::Entity::update_many()
            .col_expr(
                media::Column::State,
                Expr::value(MediaState::Pending.as_str()),
            )
            .col_expr(
                media::Column::LastError,
                Expr::value(Option::<String>::None),
            )
            .col_expr(media::Column::UpdatedAt, Expr::value(Some(now)))
            .filter(
                Condition::all()
                    .add(media::Column::Id.eq(media_id))
                    .add(media::Column::State.eq(MediaState::Completed.as_str())),
            )
            .exec(&txn)
            .await?;
    }

    txn.commit().await?;
    Ok(())
}

/// Summary of all disk, DB, and config mutations pending interactive confirmation (F31).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RenameMutationSummary {
    planned_moves: usize,
    relink_only: usize,
    deferred_up_updates: usize,
    deferred_expired_accounts: usize,
    save_config: bool,
}

impl RenameMutationSummary {
    fn has_mutations(&self) -> bool {
        self.planned_moves > 0
            || self.relink_only > 0
            || self.deferred_up_updates > 0
            || self.deferred_expired_accounts > 0
            || self.save_config
    }

    fn confirmation_prompt(&self) -> String {
        let mut extras: Vec<String> = Vec::new();
        if self.relink_only > 0 {
            extras.push(format!("{} DB relink(s)", self.relink_only));
        }
        if self.deferred_up_updates > 0 {
            extras.push(format!(
                "{} UP metadata update(s)",
                self.deferred_up_updates
            ));
        }
        if self.deferred_expired_accounts > 0 {
            extras.push(format!(
                "{} expired account update(s)",
                self.deferred_expired_accounts
            ));
        }
        if self.save_config {
            extras.push("save filename_style config".to_owned());
        }
        let extra_str = if extras.is_empty() {
            String::new()
        } else {
            format!(" (+ {})", extras.join(", "))
        };
        format!(
            "Apply {} rename(s){extra_str} on disk and update database? [y/N] ",
            self.planned_moves
        )
    }
}

fn canonical_path_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Core execution engine for `fav rename` (`mv` / `migrate`), returning the structured
/// [`RenameReport`] for both CLI presentation and integration tests.
pub async fn rename_with_report(ctx: &AppContext, opts: RenameOptions) -> AppResult<RenameReport> {
    ensure_rename_execution_mode(&opts, ctx.runtime.non_interactive)?;
    rename_with_report_inner(ctx, opts, None).await
}

type ConfirmCallback = Box<dyn FnOnce(&str, &RenameReport) -> Result<bool> + Send>;

async fn rename_with_report_inner(
    ctx: &AppContext,
    opts: RenameOptions,
    confirm_override: Option<ConfirmCallback>,
) -> AppResult<RenameReport> {
    // Strictly avoid disk/DB mutations before interactive `[y/N]` confirmation (and in `--dry-run`).
    let read_only_preflight = opts.dry_run || !opts.apply;

    let target_style = ctx.effective_filename_style(opts.style);
    let output_dir = ctx.effective_output_dir(opts.output_dir.as_deref());
    if !output_dir.is_dir() {
        return Err(AppError::runtime(anyhow!(
            "Output directory '{}' does not exist or is not a directory.",
            output_dir.display()
        )));
    }

    let target_media_ids: Vec<i64> = if opts.targets.is_empty() {
        Vec::new()
    } else {
        resolve_media_ids(ctx, &opts.targets)
            .await?
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
    validate_rename_scope(ctx, &opts, &target_media_ids).await?;

    // Build scoped set of reconcilable medias (all `Completed` medias plus partial
    // `Pending`/`Failed`/`Downloading` medias that already have >= 1 `Completed` `media_page` row,
    // so interrupted partial legacy backfills and partially downloaded videos can still rename
    // their completed pages while leaving `Pending`/`Failed` pages untouched) (P2-13).
    let mut scoped_medias = ctx
        .db
        .reconcilable_medias(!opts.include_inactive, true)
        .await?;
    if !target_media_ids.is_empty() {
        let allowed: HashSet<i64> = target_media_ids.iter().copied().collect();
        scoped_medias.retain(|m| allowed.contains(&m.id));
    }
    if !opts.set_ids.is_empty() {
        let mut allowed: HashSet<i64> = HashSet::new();
        for &set_id in &opts.set_ids {
            allowed.extend(ctx.db.get_media_ids_of_set(set_id).await?);
        }
        scoped_medias.retain(|m| allowed.contains(&m.id));
    }
    if !opts.up_ids.is_empty() {
        let mut allowed: HashSet<i64> = HashSet::new();
        for &up_id in &opts.up_ids {
            let rows = ctx
                .db
                .query_medias(&MediaFilter {
                    up_id: Some(up_id),
                    ..Default::default()
                })
                .await?;
            allowed.extend(rows.into_iter().map(|m| m.id));
        }
        scoped_medias.retain(|m| allowed.contains(&m.id));
    }

    let media_by_id: HashMap<i64, media::Model> =
        scoped_medias.iter().map(|m| (m.id, m.clone())).collect();
    let media_ids: Vec<i64> = scoped_medias.iter().map(|m| m.id).collect();
    let filter_set: HashSet<i64> = media_ids.iter().copied().collect();

    let reconcile_opts = ReconcileOptions {
        layer1_only: !opts.recheck,
        include_partial_media_pages: true,
        deep: opts.deep,
        sound_only_hint: ctx.effective_sound_only(false),
        ..Default::default()
    };

    let reconcile_report: ReconcileReport = if media_ids.is_empty() {
        ReconcileReport::default()
    } else {
        reconcile_completed_medias_with_options(
            &ctx.db,
            ctx.muxer.as_ref(),
            &output_dir,
            !opts.include_inactive,
            Some(&filter_set),
            reconcile_opts,
        )
        .await?
    };

    if reconcile_report.tag_probe_budget_exceeded {
        warn!(
            "Pre-reconcile reached container-tag probe cap ({} probe(s)); re-run with `--deep` for exhaustive recovery.",
            reconcile_report.tag_probes_performed
        );
    }

    let all_pages = ctx.db.pages_for_media_ids(&media_ids).await?;
    let mut pages_by_media: HashMap<i64, Vec<media_page::Model>> = HashMap::new();
    for p in all_pages {
        pages_by_media.entry(p.media_id).or_default().push(p);
    }
    let mut primary_ups: HashMap<i64, PrimaryUp> =
        ctx.db.primary_up_infos_for_media_ids(&media_ids).await?;

    // Build global canonical completed-page ownership index (defense-in-depth for F8, even under
    // `--no-recheck` and across out-of-scope / inactive completed pages).
    let mut global_completed_owners: HashMap<PathBuf, Vec<(i64, i64)>> = HashMap::new();
    for cp in ctx.db.all_completed_pages().await? {
        if let Some(raw) = cp.local_path.as_deref()
            && let Some(resolved) = try_resolve_recorded_path(&output_dir, raw)
            && std::fs::symlink_metadata(&resolved).is_ok()
        {
            global_completed_owners
                .entry(canonical_path_key(&resolved))
                .or_default()
                .push((cp.media_id, cp.cid));
        }
    }

    // Optional `--fetch-missing-meta` online backfill (strictly opt-in; default 100% offline).
    let mut fetched_meta: HashMap<i64, MediaInfoData> = HashMap::new();
    let mut fetch_errors: HashMap<i64, String> = HashMap::new();
    let mut expired_account_ids: Vec<i64> = Vec::new();
    let mut auth_all_expired = false;

    if opts.fetch_missing_meta && !media_ids.is_empty() {
        let mut need_fetch: BTreeSet<i64> = BTreeSet::new();
        for ml in &reconcile_report.matched_legacy {
            need_fetch.insert(ml.media_id);
        }
        // F20: also fetch `/view` for ambiguous 0-page legacy medias so markerless multi-file
        // medias carrying valid container CID tags can be disambiguated 1-to-1!
        for (amb_id, _) in &reconcile_report.ambiguous_legacy_ids {
            need_fetch.insert(*amb_id);
        }
        if target_style != FilenameStyle::Legacy {
            for &mid in &media_ids {
                // F16: also fetch when `PrimaryUp.is_owner == false` (migrated multi-UP fallback
                // lacking an authoritative owner!).
                let has_authoritative_real_up = primary_ups
                    .get(&mid)
                    .is_some_and(|pu| pu.is_owner && real_up_name(pu.up_id, &pu.name).is_some());
                if !has_authoritative_real_up {
                    need_fetch.insert(mid);
                }
            }
        }
        let ids_to_fetch: Vec<i64> = need_fetch.into_iter().collect();
        if !ids_to_fetch.is_empty() {
            info!(
                "Fetching missing metadata from Bilibili for {} media(s)...",
                ids_to_fetch.len()
            );
            let res = fetch_missing_metadata(ctx, &ids_to_fetch, read_only_preflight).await?;
            auth_all_expired = res.all_active_accounts_expired;
            expired_account_ids = res.expired_account_ids;
            for (aid, info) in &res.fetched {
                if info.owner.mid > 0
                    && let Some(owner_name) = real_up_name(info.owner.mid, &info.owner.name)
                {
                    primary_ups.insert(
                        *aid,
                        PrimaryUp {
                            up_id: info.owner.mid,
                            name: owner_name.to_owned(),
                            is_owner: true,
                        },
                    );
                }
            }
            fetched_meta = res.fetched;
            fetch_errors = res.errors;
        }
    }

    if auth_all_expired {
        return Err(AppError::auth(anyhow!(
            "All active accounts expired while fetching missing metadata."
        )));
    }

    // Build candidate move list + pre-known skipped items (missing / ambiguous / legacy ambiguous / unverified).
    let mut candidates: Vec<CandidateMove> = Vec::new();
    let mut pre_skipped: Vec<RenameItem> = Vec::new();
    let mut missing_up_medias: BTreeSet<i64> = BTreeSet::new();
    let mut legacy_offline_medias: BTreeSet<i64> = BTreeSet::new();
    let mut by_up_nested_hint_count = 0usize;

    // 1. Tracked `media_page` items: Layer 1 verified + Layers 2-4 relocated.
    let mut relocated_by_key: HashMap<(i64, i64), &crate::reconcile::RelocatedPage> =
        HashMap::new();
    for rel in &reconcile_report.relocated {
        relocated_by_key.insert((rel.media_id, rel.cid), rel);
    }
    let missing_page_set: HashSet<(i64, i64)> = reconcile_report
        .missing_pages
        .iter()
        .map(|m| (m.media_id, m.cid))
        .collect();
    let unverified_page_set: HashSet<(i64, i64)> = reconcile_report
        .unverified_pages
        .iter()
        .map(|m| (m.media_id, m.cid))
        .collect();
    let ambiguous_page_map: HashMap<(i64, i64), &crate::reconcile::AmbiguousPage> =
        reconcile_report
            .ambiguous_pages
            .iter()
            .map(|a| ((a.media_id, a.cid), a))
            .collect();

    for m in &scoped_medias {
        let Some(pages) = pages_by_media.get(&m.id) else {
            continue;
        };
        if pages.is_empty() {
            continue;
        }
        let total_pages = pages.len();
        let up_entry = primary_ups.get(&m.id);
        let up_id = up_entry.map(|pu| pu.up_id);
        let up_name = up_entry.and_then(|pu| real_up_name(pu.up_id, &pu.name));
        if target_style != FilenameStyle::Legacy && up_name.is_none() {
            missing_up_medias.insert(m.id);
        }

        for page in pages {
            if page.state != MediaPageState::Completed.as_str() {
                continue;
            }
            let key = (m.id, page.cid);
            if let Some(amb) = ambiguous_page_map.get(&key) {
                let detail = match amb.reason {
                    AmbiguityReason::DuplicateRecordedPath => format!(
                        "DuplicateRecordedPath: file [{}] is referenced by multiple completed pages",
                        amb.candidates.join(", ")
                    ),
                    other => format!("{other:?}: candidates [{}]", amb.candidates.join(", ")),
                };
                pre_skipped.push(RenameItem {
                    media_id: m.id,
                    bv_id: m.bv_id.clone(),
                    cid: Some(page.cid),
                    page: Some(page.page),
                    old_path: page.local_path.clone(),
                    new_path: None,
                    status: RenameItemStatus::SkippedAmbiguous,
                    two_phase: false,
                    detail: Some(detail),
                });
                continue;
            }
            if unverified_page_set.contains(&key) {
                pre_skipped.push(RenameItem {
                    media_id: m.id,
                    bv_id: m.bv_id.clone(),
                    cid: Some(page.cid),
                    page: Some(page.page),
                    old_path: page.local_path.clone(),
                    new_path: None,
                    status: RenameItemStatus::SkippedUnverified,
                    two_phase: false,
                    detail: Some(
                        "unverified because container-tag probe cap was reached; re-run with `--deep`"
                            .to_owned(),
                    ),
                });
                continue;
            }
            if missing_page_set.contains(&key) {
                pre_skipped.push(RenameItem {
                    media_id: m.id,
                    bv_id: m.bv_id.clone(),
                    cid: Some(page.cid),
                    page: Some(page.page),
                    old_path: page.local_path.clone(),
                    new_path: None,
                    status: RenameItemStatus::SkippedMissing,
                    two_phase: false,
                    detail: Some("file not found on disk".to_owned()),
                });
                continue;
            }

            // F1: consume native `PathBuf` directly from reconcile (`verified_page_paths` and
            // `RelocatedPage.new_full_path`) instead of round-tripping through separator splitting.
            let (src_full, needs_db_relink) = if let Some(exact) =
                reconcile_report.verified_page_paths.get(&key)
            {
                (exact.clone(), false)
            } else if let Some(rel) = relocated_by_key.get(&key) {
                let full = if !rel.new_full_path.as_os_str().is_empty() {
                    rel.new_full_path.clone()
                } else if let Some(p) = try_resolve_recorded_path(&output_dir, &rel.new_local_path)
                {
                    p
                } else {
                    pre_skipped.push(RenameItem {
                        media_id: m.id,
                        bv_id: m.bv_id.clone(),
                        cid: Some(page.cid),
                        page: Some(page.page),
                        old_path: Some(rel.new_local_path.clone()),
                        new_path: None,
                        status: RenameItemStatus::SkippedAmbiguous,
                        two_phase: false,
                        detail: Some(
                            "rejected unsafe relocated path containing traversal".to_owned(),
                        ),
                    });
                    continue;
                };
                (full, true)
            } else {
                continue;
            };

            let ext = src_full
                .extension()
                .and_then(|e| e.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("mp4")
                .to_owned();

            let filename_ctx = FilenameContext {
                aid: m.id,
                bv_id: &m.bv_id,
                up_name,
                up_id,
                title: &m.title,
                cid: Some(page.cid),
                page: i64::from(page.page),
                total_pages,
                part: &page.part,
                ext: &ext,
            };
            let (dst_full, dst_db_local_path, nested_hint) = compute_target_paths(
                &output_dir,
                target_style,
                opts.subdirs,
                &src_full,
                &filename_ctx,
                None,
            );
            if nested_hint {
                by_up_nested_hint_count += 1;
            }

            candidates.push(CandidateMove {
                media_id: m.id,
                bv_id: m.bv_id.clone(),
                title: m.title.clone(),
                up_name: up_name.map(str::to_owned),
                up_id,
                cid: Some(page.cid),
                page: page.page,
                total_pages,
                part: page.part.clone(),
                ext,
                src_display: relative_local_path(&output_dir, &src_full),
                src_full,
                dst_full,
                dst_db_local_path,
                db_target: DbUpdateTarget::TrackedPage { cid: page.cid },
                needs_db_relink,
                is_case_only: false,
            });
        }
    }

    // 2. Legacy v1.x 0-page medias: missing, unverified, ambiguous, and matched.
    for &missing_id in &reconcile_report.missing_legacy_ids {
        if let Some(m) = media_by_id.get(&missing_id) {
            pre_skipped.push(RenameItem {
                media_id: m.id,
                bv_id: m.bv_id.clone(),
                cid: None,
                page: None,
                old_path: None,
                new_path: None,
                status: RenameItemStatus::SkippedMissing,
                two_phase: false,
                detail: Some("legacy v1.x media file not found on disk".to_owned()),
            });
        }
    }

    // F21: report budget-capped unverified legacy medias clearly without treating them as Missing.
    for &unverified_id in &reconcile_report.unverified_legacy_ids {
        if let Some(m) = media_by_id.get(&unverified_id) {
            pre_skipped.push(RenameItem {
                media_id: m.id,
                bv_id: m.bv_id.clone(),
                cid: None,
                page: None,
                old_path: None,
                new_path: None,
                status: RenameItemStatus::SkippedUnverified,
                two_phase: false,
                detail: Some(
                    "legacy v1.x media unverified because container-tag probe cap was reached; re-run with `--deep`"
                        .to_owned(),
                ),
            });
        }
    }

    // Helper for F19 + F20 + P2-14 + P2-17: verify 1-to-1 correspondence against `/view`
    // `info.pages`, emit transactional `BackfillLegacyPage` candidates carrying the full
    // `BackfillMediaPlan` (including refreshed title/BVID), and surface unmatched remote siblings
    // as `SkippedMissing` items in preview/JSON reports.
    let try_backfill_legacy_with_view = async |m: &media::Model,
                                               info: &MediaInfoData,
                                               full_paths: &[PathBuf],
                                               up_id: Option<i64>,
                                               up_name: Option<&str>,
                                               out_candidates: &mut Vec<CandidateMove>,
                                               out_pre_skipped: &mut Vec<RenameItem>,
                                               nested_hint_count: &mut usize|
           -> bool {
        let refreshed_title = (!info.title.trim().is_empty()).then(|| info.title.clone());
        let refreshed_bvid = {
            let trimmed = info.bvid.trim();
            if crate::id_parse::bvid_to_aid(trimmed) == Some(m.id) {
                let mut bytes = trimmed.as_bytes().to_vec();
                bytes[0] = b'B';
                bytes[1] = b'V';
                match String::from_utf8(bytes) {
                    Ok(normalized) => {
                        let collides = ctx
                            .db
                            .get_media_by_bvid(&normalized)
                            .await
                            .ok()
                            .flatten()
                            .is_some_and(|other| other.id != m.id);
                        if collides {
                            warn!(
                                media_id = m.id,
                                bvid = %normalized,
                                "Skipping refreshed bv_id because another media row already holds it"
                            );
                            None
                        } else {
                            Some(normalized)
                        }
                    }
                    Err(_) => None,
                }
            } else {
                None
            }
        };
        let eff_title = refreshed_title.as_deref().unwrap_or(m.title.as_str());
        let eff_bvid = refreshed_bvid.as_deref().unwrap_or(m.bv_id.as_str());
        // F8: refuse if any legacy candidate file is already referenced by a completed `media_page`.
        if full_paths
            .iter()
            .any(|p| global_completed_owners.contains_key(&canonical_path_key(p)))
        {
            return false;
        }
        let Some(mapped) = match_legacy_files_to_pages_1to1(
            m.id,
            eff_title,
            up_name,
            full_paths,
            &info.pages,
            ctx.muxer.as_ref(),
        )
        .await
        else {
            return false;
        };

        let mut matched_by_cid: HashMap<i64, (String, Option<i64>, Option<i64>)> = HashMap::new();
        for (src_full, pg) in &mapped {
            let rel = relative_local_path(&output_dir, src_full);
            let (sz, ino) = file_size_and_inode(src_full);
            matched_by_cid.insert(pg.cid, (rel, sz, ino));
        }
        let page_seeds: Vec<BackfillPageSeed> = info
            .pages
            .iter()
            .map(|pg| BackfillPageSeed {
                cid: pg.cid,
                page: pg.page as i32,
                part: pg.part.clone(),
                matched_pre_move: matched_by_cid.get(&pg.cid).cloned(),
            })
            .collect();
        let has_unmatched_pages = page_seeds.iter().any(|s| s.matched_pre_move.is_none());
        // P2-17: report every unmatched remote sibling page explicitly as `SkippedMissing`.
        for seed in &page_seeds {
            if seed.matched_pre_move.is_none() {
                out_pre_skipped.push(RenameItem {
                    media_id: m.id,
                    bv_id: eff_bvid.to_owned(),
                    cid: Some(seed.cid),
                    page: Some(seed.page),
                    old_path: None,
                    new_path: None,
                    status: RenameItemStatus::SkippedMissing,
                    two_phase: false,
                    detail: Some(
                        "remote sibling page missing on disk (seeded as Pending; run `fav pull` to download)"
                            .to_owned(),
                    ),
                });
            }
        }
        let backfill_plan = Arc::new(BackfillMediaPlan {
            pages: page_seeds,
            has_unmatched_pages,
            refreshed_title: refreshed_title.clone(),
            refreshed_bvid: refreshed_bvid.clone(),
        });

        let total_pages = info.pages.len();
        for (src_full, pg) in mapped {
            let ext = src_full
                .extension()
                .and_then(|e| e.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("mp4")
                .to_owned();
            let filename_ctx = FilenameContext {
                aid: m.id,
                bv_id: eff_bvid,
                up_name,
                up_id,
                title: eff_title,
                cid: Some(pg.cid),
                page: pg.page,
                total_pages,
                part: &pg.part,
                ext: &ext,
            };
            let (dst_full, dst_db_local_path, nested_hint) = compute_target_paths(
                &output_dir,
                target_style,
                opts.subdirs,
                &src_full,
                &filename_ctx,
                None,
            );
            if nested_hint {
                *nested_hint_count += 1;
            }
            out_candidates.push(CandidateMove {
                media_id: m.id,
                bv_id: eff_bvid.to_owned(),
                title: eff_title.to_owned(),
                up_name: up_name.map(str::to_owned),
                up_id,
                cid: Some(pg.cid),
                page: pg.page as i32,
                total_pages,
                part: pg.part.clone(),
                ext,
                src_display: relative_local_path(&output_dir, &src_full),
                src_full,
                dst_full,
                dst_db_local_path,
                db_target: DbUpdateTarget::BackfillLegacyPage {
                    cid: pg.cid,
                    page: pg.page as i32,
                    part: pg.part.clone(),
                    plan: Arc::clone(&backfill_plan),
                },
                needs_db_relink: true,
                is_case_only: false,
            });
        }
        true
    };

    // F20: under `--fetch-missing-meta`, attempt 1-to-1 disambiguation (CID tags / page markers)
    // for `ambiguous_legacy_ids` against fetched `/view` pages before keeping `SkippedAmbiguous`!
    for (amb_id, cands) in &reconcile_report.ambiguous_legacy_ids {
        let Some(m) = media_by_id.get(amb_id) else {
            continue;
        };
        let up_entry = primary_ups.get(&m.id);
        let up_id = up_entry.map(|pu| pu.up_id);
        let up_name = up_entry.and_then(|pu| real_up_name(pu.up_id, &pu.name));
        if target_style != FilenameStyle::Legacy && up_name.is_none() {
            missing_up_medias.insert(m.id);
        }

        if let Some(info) = fetched_meta.get(&m.id) {
            let resolved_paths: Option<Vec<PathBuf>> = cands
                .iter()
                .map(|rel| try_resolve_recorded_path(&output_dir, rel))
                .collect();
            if let Some(full_paths) = resolved_paths
                && !full_paths.is_empty()
                && try_backfill_legacy_with_view(
                    m,
                    info,
                    &full_paths,
                    up_id,
                    up_name,
                    &mut candidates,
                    &mut pre_skipped,
                    &mut by_up_nested_hint_count,
                )
                .await
            {
                continue;
            }
        }

        pre_skipped.push(RenameItem {
            media_id: m.id,
            bv_id: m.bv_id.clone(),
            cid: None,
            page: None,
            old_path: None,
            new_path: None,
            status: RenameItemStatus::SkippedAmbiguous,
            two_phase: false,
            detail: Some(format!(
                "ambiguous legacy v1.x disk matches [{}]",
                cands.join(", ")
            )),
        });
    }

    for matched in &reconcile_report.matched_legacy {
        let Some(m) = media_by_id.get(&matched.media_id) else {
            continue;
        };
        let up_entry = primary_ups.get(&m.id);
        let up_id = up_entry.map(|pu| pu.up_id);
        let up_name = up_entry.and_then(|pu| real_up_name(pu.up_id, &pu.name));
        if target_style != FilenameStyle::Legacy && up_name.is_none() {
            missing_up_medias.insert(m.id);
        }

        // F1: consume native `PathBuf`s directly from `MatchedLegacyMedia.full_paths`.
        let full_paths: Vec<PathBuf> = if !matched.full_paths.is_empty() {
            matched.full_paths.clone()
        } else {
            let Some(resolved) = matched
                .paths
                .iter()
                .map(|rel| try_resolve_recorded_path(&output_dir, rel))
                .collect::<Option<Vec<PathBuf>>>()
            else {
                pre_skipped.push(RenameItem {
                    media_id: m.id,
                    bv_id: m.bv_id.clone(),
                    cid: None,
                    page: None,
                    old_path: matched.paths.first().cloned(),
                    new_path: None,
                    status: RenameItemStatus::SkippedAmbiguous,
                    two_phase: false,
                    detail: Some("rejected unsafe legacy path containing traversal".to_owned()),
                });
                continue;
            };
            resolved
        };

        // 2a. If `--fetch-missing-meta` returned `/view`, verify strict 1-to-1 correspondence!
        if let Some(info) = fetched_meta.get(&m.id) {
            if try_backfill_legacy_with_view(
                m,
                info,
                &full_paths,
                up_id,
                up_name,
                &mut candidates,
                &mut pre_skipped,
                &mut by_up_nested_hint_count,
            )
            .await
            {
                continue;
            }
            pre_skipped.push(RenameItem {
                media_id: m.id,
                bv_id: m.bv_id.clone(),
                cid: None,
                page: None,
                old_path: matched.paths.first().cloned(),
                new_path: None,
                status: RenameItemStatus::SkippedLegacyAmbiguous,
                two_phase: false,
                detail: Some(
                    "could not verify 1-to-1 correspondence between legacy files and Bilibili pages"
                        .to_owned(),
                ),
            });
            continue;
        }

        // 2b. Offline 0-page legacy path: reuse Phase 2's title+UP-masked canonical page extractor
        //     supporting BOTH `({page})[-{part}]` AND ` - P{page_pad}[ {part}] [BV...]` so
        //     repeated runs are 100% idempotent (`Unchanged`, Exit 0)!
        if full_paths.len() == 1 {
            let src_full = &full_paths[0];
            let extracted = extract_canonical_page_and_part(src_full, &m.title, up_name);
            let (page_num, total_pages, part_str) = match extracted {
                Some((p, part)) if p >= 1 => (p, (p as usize).max(2), part),
                _ => (1, 1, String::new()),
            };
            let ext = src_full
                .extension()
                .and_then(|e| e.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("mp4")
                .to_owned();
            let filename_ctx = FilenameContext {
                aid: m.id,
                bv_id: &m.bv_id,
                up_name,
                up_id,
                title: &m.title,
                cid: None,
                page: i64::from(page_num),
                total_pages,
                part: &part_str,
                ext: &ext,
            };
            let (dst_full, dst_db_local_path, nested_hint) = compute_target_paths(
                &output_dir,
                target_style,
                opts.subdirs,
                src_full,
                &filename_ctx,
                None,
            );
            if nested_hint {
                by_up_nested_hint_count += 1;
            }
            legacy_offline_medias.insert(m.id);
            candidates.push(CandidateMove {
                media_id: m.id,
                bv_id: m.bv_id.clone(),
                title: m.title.clone(),
                up_name: up_name.map(str::to_owned),
                up_id,
                cid: None,
                page: page_num,
                total_pages,
                part: part_str,
                ext,
                src_display: relative_local_path(&output_dir, src_full),
                src_full: src_full.clone(),
                dst_full,
                dst_db_local_path,
                db_target: DbUpdateTarget::LegacyOfflineOnly,
                needs_db_relink: false,
                is_case_only: false,
            });
        } else {
            // Multiple matched files for a 0-page legacy media: every file must yield a unique
            // canonical page number (both legacy `(k)` and readable `P0k` supported!).
            let mut parsed_entries: Vec<(PathBuf, i32, String)> = Vec::new();
            let mut seen_pages: HashSet<i32> = HashSet::new();
            let mut ok = true;
            for src_full in &full_paths {
                match extract_canonical_page_and_part(src_full, &m.title, up_name) {
                    Some((p, part)) if p >= 1 && seen_pages.insert(p) => {
                        parsed_entries.push((src_full.clone(), p, part));
                    }
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                pre_skipped.push(RenameItem {
                    media_id: m.id,
                    bv_id: m.bv_id.clone(),
                    cid: None,
                    page: None,
                    old_path: Some(matched.paths.join(", ")),
                    new_path: None,
                    status: RenameItemStatus::SkippedLegacyAmbiguous,
                    two_phase: false,
                    detail: Some(
                        "legacy v1.x multi-file media has non-unique or missing page markers; pass --fetch-missing-meta"
                            .to_owned(),
                    ),
                });
                continue;
            }

            let max_page = parsed_entries
                .iter()
                .map(|(_, p, _)| *p as usize)
                .max()
                .unwrap_or(parsed_entries.len());
            let total_pages = max_page.max(parsed_entries.len());
            legacy_offline_medias.insert(m.id);

            for (src_full, page_num, part_str) in parsed_entries {
                let ext = src_full
                    .extension()
                    .and_then(|e| e.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("mp4")
                    .to_owned();
                let filename_ctx = FilenameContext {
                    aid: m.id,
                    bv_id: &m.bv_id,
                    up_name,
                    up_id,
                    title: &m.title,
                    cid: None,
                    page: i64::from(page_num),
                    total_pages,
                    part: &part_str,
                    ext: &ext,
                };
                let (dst_full, dst_db_local_path, nested_hint) = compute_target_paths(
                    &output_dir,
                    target_style,
                    opts.subdirs,
                    &src_full,
                    &filename_ctx,
                    None,
                );
                if nested_hint {
                    by_up_nested_hint_count += 1;
                }
                candidates.push(CandidateMove {
                    media_id: m.id,
                    bv_id: m.bv_id.clone(),
                    title: m.title.clone(),
                    up_name: up_name.map(str::to_owned),
                    up_id,
                    cid: None,
                    page: page_num,
                    total_pages,
                    part: part_str,
                    ext,
                    src_display: relative_local_path(&output_dir, &src_full),
                    src_full,
                    dst_full,
                    dst_db_local_path,
                    db_target: DbUpdateTarget::LegacyOfflineOnly,
                    needs_db_relink: false,
                    is_case_only: false,
                });
            }
        }
    }

    // Record per-media `--fetch-missing-meta` errors that weren't otherwise surfaced.
    for (aid, err_msg) in &fetch_errors {
        warn!("Failed fetching metadata for av{aid}: {err_msg}");
    }

    // Build conflict-resolved, topologically ordered rename plan.
    let case_insensitive = detect_case_insensitive_fs(&output_dir, read_only_preflight);

    // F8 (defense-in-depth): quarantine any candidate whose source file is shared with another
    // candidate OR referenced by another completed page (even out-of-scope or under `--no-recheck`).
    let mut cand_canon_counts: HashMap<PathBuf, usize> = HashMap::new();
    let mut cand_norm_counts: HashMap<String, usize> = HashMap::new();
    for c in &candidates {
        *cand_canon_counts
            .entry(canonical_path_key(&c.src_full))
            .or_insert(0) += 1;
        *cand_norm_counts
            .entry(norm_path_key(&c.src_full, case_insensitive))
            .or_insert(0) += 1;
    }
    let mut filtered_candidates: Vec<CandidateMove> = Vec::with_capacity(candidates.len());
    for c in candidates {
        let canon_src = canonical_path_key(&c.src_full);
        let norm_src = norm_path_key(&c.src_full, case_insensitive);
        let dup_among_candidates = cand_canon_counts.get(&canon_src).copied().unwrap_or(0) > 1
            || cand_norm_counts.get(&norm_src).copied().unwrap_or(0) > 1;
        let other_db_owner = global_completed_owners.get(&canon_src).and_then(|owners| {
            owners
                .iter()
                .copied()
                .find(|&(oid, ocid)| oid != c.media_id || Some(ocid) != c.cid)
        });
        if dup_among_candidates || other_db_owner.is_some() {
            let detail = match other_db_owner {
                Some((oid, ocid)) => format!(
                    "DuplicateRecordedPath: source '{}' is also referenced by completed page (av{oid}, cid {ocid})",
                    c.src_display
                ),
                None => format!(
                    "DuplicateRecordedPath: multiple rename candidates reference the same source file '{}'",
                    c.src_display
                ),
            };
            pre_skipped.push(RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id,
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display),
                new_path: None,
                status: RenameItemStatus::SkippedAmbiguous,
                two_phase: false,
                detail: Some(detail),
            });
        } else {
            filtered_candidates.push(c);
        }
    }

    let plan = build_rename_plan_with_case_sensitivity(
        &output_dir,
        target_style,
        opts.on_conflict,
        opts.subdirs,
        filtered_candidates,
        case_insensitive,
    );

    if !plan.fatal_conflicts.is_empty() {
        return Err(AppError::runtime(anyhow!(
            "Aborted rename pre-flight due to {} conflict(s) (--on-conflict fail): {}",
            plan.fatal_conflicts.len(),
            plan.fatal_conflicts.join("; ")
        )));
    }

    // Assemble preview items for dry-run / interactive confirmation.
    let build_preview_items = || -> Vec<RenameItem> {
        let mut items = Vec::new();
        for &idx in &plan.unchanged_indices {
            let c = &plan.candidates[idx];
            items.push(RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::Unchanged,
                two_phase: false,
                detail: None,
            });
        }
        for &idx in &plan.relink_only_indices {
            let c = &plan.candidates[idx];
            items.push(RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::RelinkedOnly,
                two_phase: false,
                detail: Some("update DB tracking without moving file".to_owned()),
            });
        }
        for unit in &plan.units {
            for step in unit {
                let idx = match *step {
                    PlanStep::Direct(i) | PlanStep::FinalizeFromTemp { idx: i, .. } => i,
                    PlanStep::StageToTemp { .. } => continue,
                };
                let c = &plan.candidates[idx];
                items.push(RenameItem {
                    media_id: c.media_id,
                    bv_id: c.bv_id.clone(),
                    cid: c.cid,
                    page: Some(c.page),
                    old_path: Some(c.src_display.clone()),
                    new_path: Some(c.dst_db_local_path.clone()),
                    status: RenameItemStatus::Planned,
                    two_phase: plan.two_phase_indices.contains(&idx),
                    detail: None,
                });
            }
        }
        for (idx, reason) in &plan.conflict_skipped {
            let c = &plan.candidates[*idx];
            items.push(RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::SkippedConflict,
                two_phase: false,
                detail: Some(reason.clone()),
            });
        }
        items.extend(pre_skipped.clone());
        items.sort_by(|a, b| {
            (a.media_id, a.page, a.cid, &a.old_path).cmp(&(b.media_id, b.page, b.cid, &b.old_path))
        });
        items
    };

    if opts.dry_run {
        let preview_items = build_preview_items();
        let report = RenameReport::from_items(
            target_style,
            &output_dir,
            true,
            fetch_errors.len(),
            0,
            false,
            preview_items,
        );
        emit_hints(
            ctx,
            &opts,
            target_style,
            &missing_up_medias,
            &legacy_offline_medias,
            by_up_nested_hint_count,
            true,
        );
        return Ok(report);
    }

    // Prepare deferred UP/owner metadata updates BEFORE checking `has_mutations` so interactive
    // confirmation covers ALL pending DB writes even when 0 file moves are planned (F31).
    let mut ups_to_upsert: Vec<up::Model> = Vec::new();
    let mut owner_links: Vec<media_up::Model> = Vec::new();
    for (&aid, info) in &fetched_meta {
        if info.owner.mid > 0
            && let Some(owner_name) = real_up_name(info.owner.mid, &info.owner.name)
        {
            ups_to_upsert.push(up::Model {
                up_id: info.owner.mid,
                name: owner_name.to_owned(),
                state: UpState::Inactive.to_string(),
                sync_complete: false,
                resume_page: None,
            });
            owner_links.push(media_up::Model {
                id: aid,
                up_id: info.owner.mid,
                from_up_feed: false,
                is_owner: true,
            });
        }
    }

    let planned_move_count: usize = plan
        .units
        .iter()
        .flat_map(|u| u.iter())
        .filter(|s| matches!(s, PlanStep::Direct(_) | PlanStep::FinalizeFromTemp { .. }))
        .count();
    let mutation_summary = RenameMutationSummary {
        planned_moves: planned_move_count,
        relink_only: plan.relink_only_indices.len(),
        deferred_up_updates: owner_links.len(),
        deferred_expired_accounts: if read_only_preflight {
            expired_account_ids.len()
        } else {
            0
        },
        save_config: opts.save_config,
    };

    // Interactive confirmation / non-TTY guard when `--apply` / `--yes` was NOT passed.
    if mutation_summary.has_mutations() && !opts.apply {
        let preview_items = build_preview_items();
        let mut preview_report = RenameReport::from_items(
            target_style,
            &output_dir,
            true,
            fetch_errors.len(),
            0,
            false,
            preview_items,
        );
        let prompt_text = mutation_summary.confirmation_prompt();

        let confirmed = if let Some(confirm_cb) = confirm_override {
            confirm_cb(&prompt_text, &preview_report)?
        } else {
            let term = Term::stderr();
            if ctx.runtime.non_interactive || !term.is_term() {
                return Err(AppError::usage(anyhow!(
                    "Pass --apply (or --yes) to execute renames non-interactively, or --dry-run to preview."
                )));
            }
            let preview_table = render_rename_report(
                &preview_report,
                OutputFormat::Table,
                TableOptions::detect(opts.wide, ctx.runtime.color),
            )?;
            if !preview_table.is_empty() {
                eprintln!("{preview_table}");
            }
            eprint!("{prompt_text}");
            let _ = std::io::stderr().flush();
            let answer = term
                .read_line()
                .context("Failed reading confirmation from terminal")?;
            let normalized = answer.trim().to_ascii_lowercase();
            normalized == "y" || normalized == "yes"
        };

        if !confirmed {
            eprintln!("Aborted.");
            preview_report.aborted = true;
            return Ok(preview_report);
        }
    }

    // Persist deferred expired-account transitions & fetched UP ownership metadata ONLY after
    // interactive confirmation (or `--apply`).
    if read_only_preflight {
        for acct_id in &expired_account_ids {
            let _ = ctx
                .db
                .set_account_state(*acct_id, AccountState::Expired)
                .await;
        }
    }
    if !ups_to_upsert.is_empty() {
        ctx.db.upsert_ups(ups_to_upsert).await?;
    }
    if !owner_links.is_empty() {
        ctx.db.upsert_owner_media_ups(owner_links).await?;
    }

    // Spawn a lightweight Ctrl-C listener checked strictly BETWEEN atomic execution units.
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let ctrl_c_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_bg.cancel();
        }
    });

    let mut result_items: Vec<RenameItem> = Vec::new();
    let mut vacated_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut interrupted = false;

    for &idx in &plan.unchanged_indices {
        let c = &plan.candidates[idx];
        result_items.push(RenameItem {
            media_id: c.media_id,
            bv_id: c.bv_id.clone(),
            cid: c.cid,
            page: Some(c.page),
            old_path: Some(c.src_display.clone()),
            new_path: Some(c.dst_db_local_path.clone()),
            status: RenameItemStatus::Unchanged,
            two_phase: false,
            detail: None,
        });
    }

    // Apply DB-only relinks / legacy backfills where file is already at target path.
    for &idx in &plan.relink_only_indices {
        let c = &plan.candidates[idx];
        let (size, inode) = match std::fs::metadata(&c.dst_full) {
            Ok(meta) if meta.is_file() => {
                let (sz, ino) = metadata_size_and_inode(&meta);
                (
                    i64::try_from(sz).ok(),
                    ino.and_then(|v| i64::try_from(v).ok()),
                )
            }
            Ok(_) => {
                result_items.push(RenameItem {
                    media_id: c.media_id,
                    bv_id: c.bv_id.clone(),
                    cid: c.cid,
                    page: Some(c.page),
                    old_path: Some(c.src_display.clone()),
                    new_path: Some(c.dst_db_local_path.clone()),
                    status: RenameItemStatus::Failed,
                    two_phase: false,
                    detail: Some(format!(
                        "DB relink failed: '{}' is not a regular file",
                        c.dst_full.display()
                    )),
                });
                continue;
            }
            Err(e) => {
                result_items.push(RenameItem {
                    media_id: c.media_id,
                    bv_id: c.bv_id.clone(),
                    cid: c.cid,
                    page: Some(c.page),
                    old_path: Some(c.src_display.clone()),
                    new_path: Some(c.dst_db_local_path.clone()),
                    status: RenameItemStatus::Failed,
                    two_phase: false,
                    detail: Some(format!(
                        "DB relink failed: could not inspect '{}': {e}",
                        c.dst_full.display()
                    )),
                });
                continue;
            }
        };
        let db_res = match &c.db_target {
            DbUpdateTarget::TrackedPage { cid } => {
                ctx.db
                    .update_page_local_path(
                        c.media_id,
                        *cid,
                        c.dst_db_local_path.clone(),
                        size,
                        inode,
                    )
                    .await
            }
            DbUpdateTarget::BackfillLegacyPage {
                cid,
                page,
                part,
                plan: bf_plan,
            } => {
                persist_legacy_backfill_page_tx(
                    &ctx.db,
                    c.media_id,
                    *cid,
                    *page,
                    part,
                    c.dst_db_local_path.clone(),
                    size,
                    inode,
                    bf_plan,
                )
                .await
            }
            DbUpdateTarget::LegacyOfflineOnly => Ok(()),
        };
        match db_res {
            Ok(()) => result_items.push(RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::RelinkedOnly,
                two_phase: false,
                detail: None,
            }),
            Err(e) => result_items.push(RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::Failed,
                two_phase: false,
                detail: Some(format!("DB relink failed: {e:#}")),
            }),
        }
    }

    // Execute atomic rename units (disk rename -> immediate per-item DB update!).
    for unit in &plan.units {
        if cancel.is_cancelled() {
            interrupted = true;
            break;
        }

        let mut aborted_at: Option<usize> = None;
        let mut staged_breaker: Option<(usize, PathBuf)> = None;

        for (step_pos, step) in unit.iter().enumerate() {
            match step {
                PlanStep::StageToTemp { idx, temp_path } => {
                    let c = &plan.candidates[*idx];
                    match stage_file_to_unique_temp(&c.src_full, temp_path) {
                        Ok((actual_temp_path, outcome)) => {
                            let meta_res = verified_file_size_and_inode(&actual_temp_path);
                            let (sz, ino) = match meta_res {
                                Ok(pair) => pair,
                                Err(meta_err) => {
                                    let rollback_note = match &outcome {
                                        MoveOutcome::CrossDevicePendingUnlink(_) => {
                                            let _ = std::fs::remove_file(&actual_temp_path);
                                            "original source left untouched".to_owned()
                                        }
                                        MoveOutcome::Renamed => {
                                            if std::fs::symlink_metadata(&c.src_full).is_err()
                                                && move_file_safe(&actual_temp_path, &c.src_full)
                                                    .is_ok()
                                            {
                                                format!("rolled back to '{}'", c.src_display)
                                            } else {
                                                format!(
                                                    "staged file preserved at '{}'",
                                                    relative_local_path(
                                                        &output_dir,
                                                        &actual_temp_path
                                                    )
                                                )
                                            }
                                        }
                                    };
                                    result_items.push(RenameItem {
                                        media_id: c.media_id,
                                        bv_id: c.bv_id.clone(),
                                        cid: c.cid,
                                        page: Some(c.page),
                                        old_path: Some(c.src_display.clone()),
                                        new_path: Some(c.dst_db_local_path.clone()),
                                        status: RenameItemStatus::Failed,
                                        two_phase: true,
                                        detail: Some(format!(
                                            "2-phase stage metadata verification failed ({rollback_note}): {meta_err:#}"
                                        )),
                                    });
                                    aborted_at = Some(step_pos);
                                    break;
                                }
                            };

                            let tmp_rel = relative_local_path(&output_dir, &actual_temp_path);
                            let db_stage_res = match &c.db_target {
                                DbUpdateTarget::TrackedPage { cid } => {
                                    ctx.db
                                        .update_page_local_path(c.media_id, *cid, tmp_rel, sz, ino)
                                        .await
                                }
                                DbUpdateTarget::BackfillLegacyPage {
                                    cid,
                                    page,
                                    part,
                                    plan: bf_plan,
                                } => {
                                    persist_legacy_backfill_page_tx(
                                        &ctx.db, c.media_id, *cid, *page, part, tmp_rel, sz, ino,
                                        bf_plan,
                                    )
                                    .await
                                }
                                DbUpdateTarget::LegacyOfflineOnly => Ok(()),
                            };

                            // F6: if DB persistence fails on StageToTemp, immediately abort the
                            // cycle (NEVER run `B -> A_orig`!) and attempt best-effort rollback.
                            if let Err(e) = db_stage_res {
                                warn!(
                                    media_id = c.media_id,
                                    cid = ?c.cid,
                                    "Staged '{}' to temp '{}' but failed recording temp path in DB; aborting cycle: {e:#}",
                                    c.src_display,
                                    actual_temp_path.display()
                                );
                                let rollback_note = match &outcome {
                                    MoveOutcome::CrossDevicePendingUnlink(_) => {
                                        let _ = std::fs::remove_file(&actual_temp_path);
                                        "original source left untouched".to_owned()
                                    }
                                    MoveOutcome::Renamed => {
                                        if std::fs::symlink_metadata(&c.src_full).is_err()
                                            && move_file_safe(&actual_temp_path, &c.src_full)
                                                .is_ok()
                                        {
                                            format!("rolled back to '{}'", c.src_display)
                                        } else {
                                            format!(
                                                "staged file preserved at '{}'",
                                                relative_local_path(&output_dir, &actual_temp_path)
                                            )
                                        }
                                    }
                                };
                                result_items.push(RenameItem {
                                    media_id: c.media_id,
                                    bv_id: c.bv_id.clone(),
                                    cid: c.cid,
                                    page: Some(c.page),
                                    old_path: Some(c.src_display.clone()),
                                    new_path: Some(c.dst_db_local_path.clone()),
                                    status: RenameItemStatus::Failed,
                                    two_phase: true,
                                    detail: Some(format!(
                                        "2-phase stage DB update failed ({rollback_note}): {e:#}"
                                    )),
                                });
                                aborted_at = Some(step_pos);
                                break;
                            }

                            if let MoveOutcome::CrossDevicePendingUnlink(pending) = outcome
                                && let Err(unlink_err) =
                                    unlink_verified_cross_device_source(&pending)
                            {
                                warn!(
                                    media_id = c.media_id,
                                    cid = ?c.cid,
                                    "Cross-device stage unlink failed for '{}': {unlink_err:#}",
                                    c.src_display
                                );
                                result_items.push(RenameItem {
                                    media_id: c.media_id,
                                    bv_id: c.bv_id.clone(),
                                    cid: c.cid,
                                    page: Some(c.page),
                                    old_path: Some(c.src_display.clone()),
                                    new_path: Some(c.dst_db_local_path.clone()),
                                    status: RenameItemStatus::Failed,
                                    two_phase: true,
                                    detail: Some(format!(
                                        "2-phase stage copied to '{}' and updated DB, but removing original source failed (cycle aborted): {unlink_err:#}",
                                        relative_local_path(&output_dir, &actual_temp_path)
                                    )),
                                });
                                aborted_at = Some(step_pos);
                                break;
                            }
                            staged_breaker = Some((*idx, actual_temp_path));
                        }
                        Err(e) => {
                            result_items.push(RenameItem {
                                media_id: c.media_id,
                                bv_id: c.bv_id.clone(),
                                cid: c.cid,
                                page: Some(c.page),
                                old_path: Some(c.src_display.clone()),
                                new_path: Some(c.dst_db_local_path.clone()),
                                status: RenameItemStatus::Failed,
                                two_phase: true,
                                detail: Some(format!("2-phase stage failed: {e:#}")),
                            });
                            aborted_at = Some(step_pos);
                            break;
                        }
                    }
                }
                PlanStep::Direct(idx) => {
                    let c = &plan.candidates[*idx];
                    let res =
                        apply_single_move_and_db(ctx, c, &c.src_full, false, &mut vacated_dirs)
                            .await;
                    let is_err = res.status == RenameItemStatus::Failed;
                    result_items.push(res);
                    if is_err {
                        // F6: abort ALL remaining dependent steps in this chain or cycle on ANY
                        // disk or SQLite failure!
                        aborted_at = Some(step_pos);
                        break;
                    }
                }
                PlanStep::FinalizeFromTemp { idx, temp_path } => {
                    let c = &plan.candidates[*idx];
                    let actual_tmp = staged_breaker
                        .as_ref()
                        .filter(|(b_idx, _)| b_idx == idx)
                        .map(|(_, p)| p.as_path())
                        .unwrap_or(temp_path.as_path());
                    let res =
                        apply_single_move_and_db(ctx, c, actual_tmp, true, &mut vacated_dirs).await;
                    let is_err = res.status == RenameItemStatus::Failed;
                    result_items.push(res);
                    staged_breaker = None;
                    if is_err {
                        aborted_at = Some(step_pos);
                        break;
                    }
                }
            }
        }

        if let Some(fail_pos) = aborted_at {
            // Mark every remaining unexecuted step in the aborted chain/cycle as Failed so no node
            // is silently omitted or double-reported.
            let was_cycle = staged_breaker.is_some();
            for rem_step in &unit[fail_pos + 1..] {
                match rem_step {
                    PlanStep::Direct(rem_idx) => {
                        let c = &plan.candidates[*rem_idx];
                        result_items.push(RenameItem {
                            media_id: c.media_id,
                            bv_id: c.bv_id.clone(),
                            cid: c.cid,
                            page: Some(c.page),
                            old_path: Some(c.src_display.clone()),
                            new_path: Some(c.dst_db_local_path.clone()),
                            status: RenameItemStatus::Failed,
                            two_phase: false,
                            detail: Some(if was_cycle {
                                "cycle aborted after an earlier step in this rename cycle failed"
                                    .to_owned()
                            } else {
                                "dependent move aborted after an upstream move in this rename unit failed"
                                    .to_owned()
                            }),
                        });
                    }
                    PlanStep::StageToTemp { idx, .. } => {
                        let c = &plan.candidates[*idx];
                        result_items.push(RenameItem {
                            media_id: c.media_id,
                            bv_id: c.bv_id.clone(),
                            cid: c.cid,
                            page: Some(c.page),
                            old_path: Some(c.src_display.clone()),
                            new_path: Some(c.dst_db_local_path.clone()),
                            status: RenameItemStatus::Failed,
                            two_phase: true,
                            detail: Some(
                                "dependent 2-phase move aborted after an upstream move failed"
                                    .to_owned(),
                            ),
                        });
                    }
                    PlanStep::FinalizeFromTemp { idx, temp_path } => {
                        if let Some((breaker_idx, ref actual_tmp)) = staged_breaker
                            && breaker_idx == *idx
                        {
                            let c = &plan.candidates[*idx];
                            result_items.push(RenameItem {
                                media_id: c.media_id,
                                bv_id: c.bv_id.clone(),
                                cid: c.cid,
                                page: Some(c.page),
                                old_path: Some(c.src_display.clone()),
                                new_path: Some(c.dst_db_local_path.clone()),
                                status: RenameItemStatus::Failed,
                                two_phase: true,
                                detail: Some(format!(
                                    "cycle aborted after staging; file preserved safely at '{}'",
                                    relative_local_path(&output_dir, actual_tmp)
                                )),
                            });
                        } else {
                            let _ = temp_path;
                        }
                    }
                }
            }
        }
    }

    ctrl_c_task.abort();

    for (idx, reason) in &plan.conflict_skipped {
        let c = &plan.candidates[*idx];
        result_items.push(RenameItem {
            media_id: c.media_id,
            bv_id: c.bv_id.clone(),
            cid: c.cid,
            page: Some(c.page),
            old_path: Some(c.src_display.clone()),
            new_path: Some(c.dst_db_local_path.clone()),
            status: RenameItemStatus::SkippedConflict,
            two_phase: false,
            detail: Some(reason.clone()),
        });
    }
    result_items.extend(pre_skipped);
    result_items.sort_by(|a, b| {
        (a.media_id, a.page, a.cid, &a.old_path).cmp(&(b.media_id, b.page, b.cid, &b.old_path))
    });

    let pruned_dirs = if opts.prune_empty_dirs && !vacated_dirs.is_empty() {
        prune_vacated_empty_dirs(&output_dir, &vacated_dirs)
    } else {
        0
    };

    let mut config_saved = false;
    if opts.save_config && !interrupted {
        write_workspace_filename_style(&ctx.workspace.config_path(), target_style)?;
        config_saved = true;
        info!(
            "Saved filename_style = \"{target_style}\" to '{}'.",
            ctx.workspace.config_path().display()
        );
    }

    let report = RenameReport::from_items(
        target_style,
        &output_dir,
        false,
        fetch_errors.len(),
        pruned_dirs,
        config_saved,
        result_items,
    );

    if interrupted {
        return Err(AppError::runtime(anyhow!(
            "Rename interrupted by Ctrl-C (Renamed {}, Failed {}). Re-run `fav rename` to resume cleanly.",
            report.renamed,
            report.failed
        )));
    }

    emit_hints(
        ctx,
        &opts,
        target_style,
        &missing_up_medias,
        &legacy_offline_medias,
        by_up_nested_hint_count,
        false,
    );

    Ok(report)
}

async fn apply_single_move_and_db(
    ctx: &AppContext,
    c: &CandidateMove,
    actual_src: &Path,
    two_phase: bool,
    vacated_dirs: &mut BTreeSet<PathBuf>,
) -> RenameItem {
    let move_outcome = match move_file_safe(actual_src, &c.dst_full) {
        Ok(o) => o,
        Err(e) => {
            return RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::Failed,
                two_phase,
                detail: Some(format!("{:#}", e.into_anyhow())),
            };
        }
    };

    // F30: fail cleanly if post-move destination metadata inspection fails instead of recording
    // `(None, None)` while reporting `Renamed`.
    let (size, inode) = match verified_file_size_and_inode(&c.dst_full) {
        Ok(pair) => pair,
        Err(e) => {
            return RenameItem {
                media_id: c.media_id,
                bv_id: c.bv_id.clone(),
                cid: c.cid,
                page: Some(c.page),
                old_path: Some(c.src_display.clone()),
                new_path: Some(c.dst_db_local_path.clone()),
                status: RenameItemStatus::Failed,
                two_phase,
                detail: Some(format!(
                    "File moved on disk, but post-move destination verification failed: {e:#}"
                )),
            };
        }
    };

    let db_res = match &c.db_target {
        DbUpdateTarget::TrackedPage { cid } => {
            ctx.db
                .update_page_local_path(c.media_id, *cid, c.dst_db_local_path.clone(), size, inode)
                .await
        }
        DbUpdateTarget::BackfillLegacyPage {
            cid,
            page,
            part,
            plan: bf_plan,
        } => {
            persist_legacy_backfill_page_tx(
                &ctx.db,
                c.media_id,
                *cid,
                *page,
                part,
                c.dst_db_local_path.clone(),
                size,
                inode,
                bf_plan,
            )
            .await
        }
        DbUpdateTarget::LegacyOfflineOnly => Ok(()),
    };

    if let Err(e) = db_res {
        return RenameItem {
            media_id: c.media_id,
            bv_id: c.bv_id.clone(),
            cid: c.cid,
            page: Some(c.page),
            old_path: Some(c.src_display.clone()),
            new_path: Some(c.dst_db_local_path.clone()),
            status: RenameItemStatus::Failed,
            two_phase,
            detail: Some(format!(
                "File moved on disk, but SQLite update failed (re-run `fav rename` to heal DB): {e:#}"
            )),
        };
    }

    // F4: verify source identity before unlinking after EXDEV copy, and surface any unlink error
    // as a recoverable partial failure rather than claiming silent success.
    if let MoveOutcome::CrossDevicePendingUnlink(pending) = move_outcome
        && let Err(unlink_err) = unlink_verified_cross_device_source(&pending)
    {
        warn!(
            media_id = c.media_id,
            cid = ?c.cid,
            "Copied '{}' -> '{}' and updated DB, but removing original source failed: {unlink_err:#}",
            c.src_display,
            c.dst_db_local_path
        );
        return RenameItem {
            media_id: c.media_id,
            bv_id: c.bv_id.clone(),
            cid: c.cid,
            page: Some(c.page),
            old_path: Some(c.src_display.clone()),
            new_path: Some(c.dst_db_local_path.clone()),
            status: RenameItemStatus::Failed,
            two_phase,
            detail: Some(format!(
                "Copied to '{}' and updated DB, but removing original source failed (duplicate copy remains): {unlink_err:#}",
                c.dst_db_local_path
            )),
        };
    }

    if c.src_full.parent() != c.dst_full.parent()
        && let Some(parent) = c.src_full.parent()
    {
        vacated_dirs.insert(parent.to_path_buf());
    }

    RenameItem {
        media_id: c.media_id,
        bv_id: c.bv_id.clone(),
        cid: c.cid,
        page: Some(c.page),
        old_path: Some(c.src_display.clone()),
        new_path: Some(c.dst_db_local_path.clone()),
        status: RenameItemStatus::Renamed,
        two_phase,
        detail: None,
    }
}

fn emit_hints(
    ctx: &AppContext,
    opts: &RenameOptions,
    target_style: FilenameStyle,
    missing_up_medias: &BTreeSet<i64>,
    legacy_offline_medias: &BTreeSet<i64>,
    by_up_nested_hint_count: usize,
    dry_run: bool,
) {
    if !missing_up_medias.is_empty() && !opts.fetch_missing_meta {
        warn!(
            "{} media(s) lacked UP metadata in DB and were named without UP prefix; pass `--fetch-missing-meta` to backfill UP names.",
            missing_up_medias.len()
        );
    }
    if !legacy_offline_medias.is_empty() && !opts.fetch_missing_meta {
        warn!(
            "{} legacy v1.x media(s) have no `media_page` rows in DB; pass `--fetch-missing-meta` to backfill per-page tracking.",
            legacy_offline_medias.len()
        );
    }
    if by_up_nested_hint_count > 0 {
        ctx.hint(
            "Some files remain inside UP subdirectories (`<UP>/<UP> - ...`) because `--subdirs auto` preserves folders for flat styles. Pass `--subdirs flatten` to move them directly into the output directory.",
        );
    }
    if !dry_run
        && !opts.save_config
        && opts.style.is_some()
        && opts.style != Some(ctx.effective_filename_style(None))
    {
        ctx.hint(&format!(
            "Pass `--save-config` or set `filename_style = \"{target_style}\"` in '{}' so future `fav pull` uses this naming.",
            ctx.workspace.config_path().display()
        ));
    }
}

/// CLI entry point for `fav rename` (`mv` / `migrate`).
pub async fn rename(ctx: &AppContext, opts: RenameOptions) -> AppResult<()> {
    let format = opts.format;
    let wide = opts.wide;
    let ignore_errors = opts.ignore_errors;
    let dry_run = opts.dry_run;

    let report = rename_with_report(ctx, opts).await?;
    if report.aborted {
        return Ok(());
    }

    let table_opts = TableOptions::detect(wide, ctx.runtime.color);
    let rendered = render_rename_report(&report, format, table_opts)?;
    if !rendered.is_empty() || matches!(format, OutputFormat::Json) {
        write_stdout_line(&rendered).map_err(AppError::runtime)?;
    }

    if dry_run {
        info!(
            "[dry-run] Rename plan (style={}): {} planned, {} relink-only, {} unchanged, {} conflict, {} missing, {} unverified, {} ambiguous, {} legacy-ambiguous{}.",
            report.target_style,
            report.planned,
            report.relinked_only,
            report.unchanged,
            report.skipped_conflict,
            report.skipped_missing,
            report.skipped_unverified,
            report.skipped_ambiguous,
            report.skipped_legacy_ambiguous,
            if report.fetch_errors > 0 {
                format!(", {} metadata fetch error(s)", report.fetch_errors)
            } else {
                String::new()
            },
        );
        return Ok(());
    }

    info!(
        "Rename finished (style={}): {} renamed, {} relinked, {} unchanged, {} conflict, {} missing, {} unverified, {} ambiguous, {} failed{}{}.",
        report.target_style,
        report.renamed,
        report.relinked_only,
        report.unchanged,
        report.skipped_conflict,
        report.skipped_missing,
        report.skipped_unverified,
        report.skipped_ambiguous + report.skipped_legacy_ambiguous,
        report.failed,
        if report.fetch_errors > 0 {
            format!(", {} metadata fetch error(s)", report.fetch_errors)
        } else {
            String::new()
        },
        if report.pruned_dirs > 0 {
            format!(", {} empty dir(s) pruned", report.pruned_dirs)
        } else {
            String::new()
        },
    );

    if report.has_partial_issues() && !ignore_errors {
        return Err(AppError::partial(anyhow!(
            "Rename finished with partial skips/failures (renamed={}, conflict={}, missing={}, unverified={}, ambiguous={}, failed={}, fetch_errors={}).",
            report.renamed,
            report.skipped_conflict,
            report.skipped_missing,
            report.skipped_unverified,
            report.skipped_ambiguous + report.skipped_legacy_ambiguous,
            report.failed,
            report.fetch_errors,
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        api::BiliClientConfig,
        config::{Config, Workspace},
        db::Db,
        downloader::format_comment_tag,
        entity::{account, media, media_set, media_up, set, set_account, up},
        error::ExitKind,
        muxer::test_support::MockMuxer,
        reconcile::reconcile_completed_medias,
        state::{AccountState, MediaState, MediaType, SetKind, SetState, UpState},
    };

    async fn seed_workspace_db() -> (tempfile::TempDir, PathBuf, AppContext) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path().join("ws"));
        ws.ensure_dirs().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        db.upsert_account(account::Model {
            account_id: 1,
            name: "Alice".to_owned(),
            cookies: "SESSDATA=s".to_owned(),
            state: AccountState::Active.to_string(),
            refresh_token: None,
        })
        .await
        .unwrap();
        db.upsert_sets([
            set::Model {
                set_id: 10,
                name: "ActiveSet".to_owned(),
                count: 5,
                state: SetState::Active.to_string(),
                kind: SetKind::Created.to_string(),
                owner_mid: Some(1),
                sync_complete: true,
                resume_page: None,
            },
            set::Model {
                set_id: 20,
                name: "InactiveSet".to_owned(),
                count: 1,
                state: SetState::Inactive.to_string(),
                kind: SetKind::Created.to_string(),
                owner_mid: Some(1),
                sync_complete: true,
                resume_page: None,
            },
        ])
        .await
        .unwrap();
        db.upsert_set_accounts([
            set_account::Model {
                set_id: 10,
                account_id: 1,
            },
            set_account::Model {
                set_id: 20,
                account_id: 1,
            },
        ])
        .await
        .unwrap();
        db.upsert_ups([up::Model {
            up_id: 100,
            name: "影视飓风".to_owned(),
            state: UpState::Inactive.to_string(),
            sync_complete: false,
            resume_page: None,
        }])
        .await
        .unwrap();

        let ctx = AppContext::for_test(
            ws,
            Config::default(),
            db,
            Arc::new(MockMuxer::succeeding()),
            BiliClientConfig::default(),
        );
        (tmp, out_dir, ctx)
    }

    async fn add_completed_media(
        ctx: &AppContext,
        set_id: i64,
        aid: i64,
        bv_id: &str,
        title: &str,
        up_id: Option<i64>,
    ) {
        ctx.db
            .upsert_medias([media::Model {
                id: aid,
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
        ctx.db
            .upsert_media_sets([media_set::Model { id: aid, set_id }])
            .await
            .unwrap();
        if let Some(uid) = up_id {
            ctx.db
                .upsert_owner_media_ups([media_up::Model {
                    id: aid,
                    up_id: uid,
                    from_up_feed: false,
                    is_owner: true,
                }])
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn roundtrip_legacy_readable_by_up_legacy_and_idempotency_with_audio_extension() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "画质解析", Some(100)).await;
        add_completed_media(&ctx, 10, 455_017_605, "BV1Q541167Qg", "无损音频", Some(100)).await;

        let f1 = out_dir.join("170001-画质解析.mp4");
        let f2 = out_dir.join("455017605-无损音频(1)-第一首.flac");
        let f3 = out_dir.join("455017605-无损音频(2)-第二首.flac");
        std::fs::write(&f1, b"video-data").unwrap();
        std::fs::write(&f2, b"flac-p1").unwrap();
        std::fs::write(&f3, b"flac-p2").unwrap();

        let (s1, i1) = file_size_and_inode(&f1);
        let (s2, i2) = file_size_and_inode(&f2);
        let (s3, i3) = file_size_and_inode(&f3);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "P1".to_owned(),
                "170001-画质解析.mp4".to_owned(),
                s1,
                i1,
            )
            .await
            .unwrap();
        ctx.db
            .mark_page_completed(
                455_017_605,
                2001,
                1,
                "第一首".to_owned(),
                "455017605-无损音频(1)-第一首.flac".to_owned(),
                s2,
                i2,
            )
            .await
            .unwrap();
        ctx.db
            .mark_page_completed(
                455_017_605,
                2002,
                2,
                "第二首".to_owned(),
                "455017605-无损音频(2)-第二首.flac".to_owned(),
                s3,
                i3,
            )
            .await
            .unwrap();

        // 1. Legacy -> Readable (+ `--save-config` preserving comments in `.fav/config.toml`)
        std::fs::write(ctx.workspace.config_path(), "# keep comment\njobs = 3\n").unwrap();
        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                save_config: true,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep.renamed, 3);
        assert_eq!(rep.unchanged, 0);
        assert!(rep.config_saved);
        assert!(
            out_dir
                .join("影视飓风 - 画质解析 [BV17x411w7KC].mp4")
                .is_file()
        );
        assert!(
            out_dir
                .join("影视飓风 - 无损音频 - P01 第一首 [BV1Q541167Qg].flac")
                .is_file()
        );
        assert!(
            out_dir
                .join("影视飓风 - 无损音频 - P02 第二首 [BV1Q541167Qg].flac")
                .is_file()
        );
        let cfg_text = std::fs::read_to_string(ctx.workspace.config_path()).unwrap();
        assert!(cfg_text.contains("# keep comment"));
        assert!(cfg_text.contains("jobs = 3"));
        assert!(cfg_text.contains("filename_style = \"readable\""));

        // 2. Idempotent re-run -> 3 Unchanged, 0 Renamed
        let rep_idem = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_idem.renamed, 0);
        assert_eq!(rep_idem.unchanged, 3);

        // 3. Readable -> ByUp (moves into `影视飓风/`)
        let rep_by_up = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::ByUp),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_by_up.renamed, 3);
        assert!(
            out_dir
                .join("影视飓风")
                .join("画质解析 [BV17x411w7KC].mp4")
                .is_file()
        );
        assert_eq!(
            ctx.db.pages_for_media(170_001).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("影视飓风/画质解析 [BV17x411w7KC].mp4")
        );

        // 4. ByUp -> Legacy with `--subdirs flatten` prunes vacated `影视飓风/` directory!
        let rep_back = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Legacy),
                subdirs: SubdirPolicy::Flatten,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_back.renamed, 3);
        assert_eq!(rep_back.pruned_dirs, 1);
        assert!(!out_dir.join("影视飓风").exists());
        assert!(out_dir.join("170001-画质解析.mp4").is_file());
        assert!(out_dir.join("455017605-无损音频(1)-第一首.flac").is_file());
    }

    #[tokio::test]
    async fn subdirs_auto_preserves_custom_folders_sidecar_dirs_and_external_absolute_paths() {
        let (tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Song", Some(100)).await;
        add_completed_media(
            &ctx,
            10,
            455_017_605,
            "BV1Q541167Qg",
            "ExternalClip",
            Some(100),
        )
        .await;

        let music_dir = out_dir.join("music");
        std::fs::create_dir_all(&music_dir).unwrap();
        let f_music = music_dir.join("170001-Song.mp4");
        let sidecar = music_dir.join("cover.jpg");
        std::fs::write(&f_music, b"song").unwrap();
        std::fs::write(&sidecar, b"jpg").unwrap();

        let ext_dir = tmp.path().join("external_mount");
        std::fs::create_dir_all(&ext_dir).unwrap();
        let f_ext = ext_dir.join("455017605-ExternalClip.mp4");
        std::fs::write(&f_ext, b"ext").unwrap();

        let (s1, i1) = file_size_and_inode(&f_music);
        let (s2, i2) = file_size_and_inode(&f_ext);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "music/170001-Song.mp4".to_owned(),
                s1,
                i1,
            )
            .await
            .unwrap();
        ctx.db
            .mark_page_completed(
                455_017_605,
                2001,
                1,
                "".to_owned(),
                f_ext.to_string_lossy().into_owned(),
                s2,
                i2,
            )
            .await
            .unwrap();

        // `--subdirs auto` + `Readable` preserves BOTH `music/` and external absolute path!
        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                subdirs: SubdirPolicy::Auto,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep.renamed, 2);
        assert!(
            music_dir
                .join("影视飓风 - Song [BV17x411w7KC].mp4")
                .is_file()
        );
        let expected_ext = ext_dir.join("影视飓风 - ExternalClip [BV1Q541167Qg].mp4");
        assert!(expected_ext.is_file());
        assert_eq!(
            ctx.db.pages_for_media(455_017_605).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some(expected_ext.to_string_lossy().as_ref())
        );

        // Moving `music/` -> `by-up` must NOT delete `music/` because `cover.jpg` remains inside!
        let rep2 = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::ByUp),
                subdirs: SubdirPolicy::Auto,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep2.renamed, 2);
        assert_eq!(rep2.pruned_dirs, 0);
        assert!(music_dir.is_dir());
        assert!(sidecar.is_file());
    }

    #[tokio::test]
    async fn conflict_policies_skip_suffix_fail_and_phase2_reconciles_suffixed_file() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Video", Some(100)).await;

        let orig = out_dir.join("170001-Video.mp4");
        let blocker = out_dir.join("影视飓风 - Video [BV17x411w7KC].mp4");
        std::fs::write(&orig, b"tracked-video").unwrap();
        std::fs::write(&blocker, b"untracked-blocker").unwrap();

        let (sz, ino) = file_size_and_inode(&orig);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-Video.mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        // 1. `--on-conflict fail` aborts pre-flight with Runtime error (Exit 1), untouched disk.
        let err = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Fail,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), ExitKind::Runtime);
        assert!(orig.is_file());

        // 2. `--on-conflict skip` skips colliding item and CLI `rename` returns PartialFailure (Exit 4).
        let err_skip = rename(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Skip,
                output_dir: Some(out_dir.clone()),
                apply: true,
                format: OutputFormat::Ids,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err_skip.kind(), ExitKind::PartialFailure);
        assert!(orig.is_file());

        // 3. `--on-conflict suffix` renames to `... [BV17x411w7KC] (2).mp4` and Phase 2 reconcile
        //    cleanly recognizes the suffixed file!
        let rep_suffix = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Suffix,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_suffix.renamed, 1);
        let suffixed = out_dir.join("影视飓风 - Video [BV17x411w7KC] (2).mp4");
        assert!(suffixed.is_file());
        assert_eq!(std::fs::read(&blocker).unwrap(), b"untracked-blocker");

        let rec = reconcile_completed_medias(&ctx.db, ctx.muxer.as_ref(), &out_dir, true, None)
            .await
            .unwrap();
        assert_eq!(rec.verified_pages, 1);
        assert!(!rec.has_drift());
    }

    #[test]
    fn planner_orders_chains_breaks_2_cycles_and_stages_case_only_preserving_ext() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        std::fs::create_dir_all(&out_dir).unwrap();

        let mk = |id: i64, src: &str, dst: &str| CandidateMove {
            media_id: id,
            bv_id: format!("BV1test{id:06}"),
            title: "T".to_owned(),
            up_name: None,
            up_id: None,
            cid: Some(id * 10),
            page: 1,
            total_pages: 1,
            part: String::new(),
            ext: "m4a".to_owned(),
            src_full: out_dir.join(src),
            src_display: src.to_owned(),
            dst_full: out_dir.join(dst),
            dst_db_local_path: dst.to_owned(),
            db_target: DbUpdateTarget::TrackedPage { cid: id * 10 },
            needs_db_relink: false,
            is_case_only: false,
        };

        // Chain: A -> B, B -> C (no temp files; grouped into 1 ordered unit where B->C executes BEFORE A->B)
        let chain_plan = build_rename_plan_with_case_sensitivity(
            &out_dir,
            FilenameStyle::Readable,
            ConflictPolicy::Skip,
            SubdirPolicy::Auto,
            vec![mk(1, "a.m4a", "b.m4a"), mk(2, "b.m4a", "c.m4a")],
            false,
        );
        assert!(chain_plan.two_phase_indices.is_empty());
        assert_eq!(chain_plan.units.len(), 1);
        assert_eq!(chain_plan.units[0].len(), 2);
        assert!(matches!(chain_plan.units[0][0], PlanStep::Direct(1))); // b -> c first
        assert!(matches!(chain_plan.units[0][1], PlanStep::Direct(0))); // a -> b second

        // 2-cycle: A <-> B (1 atomic 3-step unit with `.fav-ren-*.m4a` preserving `.m4a` ext!)
        let cycle_plan = build_rename_plan_with_case_sensitivity(
            &out_dir,
            FilenameStyle::Readable,
            ConflictPolicy::Skip,
            SubdirPolicy::Auto,
            vec![mk(1, "a.m4a", "b.m4a"), mk(2, "b.m4a", "a.m4a")],
            false,
        );
        assert_eq!(cycle_plan.units.len(), 1);
        assert_eq!(cycle_plan.units[0].len(), 3);
        match &cycle_plan.units[0][0] {
            PlanStep::StageToTemp { idx: 0, temp_path } => {
                let name = temp_path.file_name().unwrap().to_string_lossy();
                assert!(name.starts_with(".fav-ren-"));
                assert!(name.ends_with(".m4a"), "temp must preserve ext: {name}");
            }
            other => panic!("expected StageToTemp, got {other:?}"),
        }
        assert!(matches!(cycle_plan.units[0][1], PlanStep::Direct(1)));
        assert!(matches!(
            cycle_plan.units[0][2],
            PlanStep::FinalizeFromTemp { idx: 0, .. }
        ));

        // Case-only rename on case-insensitive FS: `clip.m4a` -> `Clip.m4a` MUST use 2-phase!
        let case_plan = build_rename_plan_with_case_sensitivity(
            &out_dir,
            FilenameStyle::Readable,
            ConflictPolicy::Skip,
            SubdirPolicy::Auto,
            vec![mk(1, "clip.m4a", "Clip.m4a")],
            true,
        );
        assert_eq!(case_plan.units.len(), 1);
        assert_eq!(case_plan.units[0].len(), 2);
        assert!(case_plan.two_phase_indices.contains(&0));
        assert!(matches!(
            case_plan.units[0][0],
            PlanStep::StageToTemp { .. }
        ));
        assert!(matches!(
            case_plan.units[0][1],
            PlanStep::FinalizeFromTemp { .. }
        ));
    }

    #[tokio::test]
    async fn crash_recovery_from_staged_fav_ren_file_and_ambiguous_missing_invariants() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Recovered", Some(100)).await;
        add_completed_media(
            &ctx,
            10,
            455_017_605,
            "BV1Q541167Qg",
            "MissingVid",
            Some(100),
        )
        .await;
        add_completed_media(&ctx, 10, 2, "BV1xx411c7mD", "AmbigVid", Some(100)).await;

        // 1. Simulated mid-cycle crash BEFORE DB update: file is on disk as `.fav-ren-123-0.mp4`
        //    with embedded `fav:aid=170001;cid=1001` tag, while DB still holds old `170001-Recovered.mp4`!
        let staged = out_dir.join(".fav-ren-123-0.mp4");
        let payload = format!("mock-mp4\n{}\n", format_comment_tag(170_001, 1001));
        std::fs::write(&staged, payload.as_bytes()).unwrap();
        let (sz, ino) = file_size_and_inode(&staged);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-Recovered.mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        // 2. Missing video (must NOT reset `media.state` to Pending!)
        ctx.db
            .mark_page_completed(
                455_017_605,
                2001,
                1,
                "".to_owned(),
                "455017605-MissingVid.mp4".to_owned(),
                Some(99),
                None,
            )
            .await
            .unwrap();

        // 3. Ambiguous video: two identical copies on disk with `[BV1xx411c7mD]` -> MUST refuse!
        let amb_a = out_dir.join("copy_a_BV1xx411c7mD.mp4");
        let amb_b = out_dir.join("copy_b_BV1xx411c7mD.mp4");
        std::fs::write(&amb_a, b"aaa").unwrap();
        std::fs::write(&amb_b, b"bbb").unwrap();
        ctx.db
            .mark_page_completed(
                2,
                3001,
                1,
                "".to_owned(),
                "2-AmbigVid.mp4".to_owned(),
                Some(999),
                None,
            )
            .await
            .unwrap();

        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // Staged crash file recovered and renamed to final target with `.mp4` extension!
        assert_eq!(rep.renamed, 1);
        assert!(!staged.exists());
        assert!(
            out_dir
                .join("影视飓风 - Recovered [BV17x411w7KC].mp4")
                .is_file()
        );
        assert_eq!(
            ctx.db.pages_for_media(170_001).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("影视飓风 - Recovered [BV17x411w7KC].mp4")
        );

        // Missing video skipped AND remains Completed in DB!
        assert_eq!(rep.skipped_missing, 1);
        assert_eq!(
            ctx.db.get_media(455_017_605).await.unwrap().state,
            MediaState::Completed.as_str()
        );

        // Ambiguous video skipped AND neither copy touched!
        assert_eq!(rep.skipped_ambiguous, 1);
        assert!(amb_a.is_file());
        assert!(amb_b.is_file());
    }

    #[tokio::test]
    async fn legacy_zero_page_multipage_is_idempotent_across_repeated_runs() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        // 0 `media_page` rows (legacy v1.x Completed media!)
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Rust 课程", Some(100)).await;
        std::fs::write(out_dir.join("170001-Rust 课程(1)-入门.mp4"), b"p1").unwrap();
        std::fs::write(out_dir.join("170001-Rust 课程(2)-进阶.mp4"), b"p2").unwrap();

        // Run 1: Legacy -> Readable offline
        let rep1 = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep1.renamed, 2);
        assert!(!rep1.has_partial_issues());
        assert!(
            out_dir
                .join("影视飓风 - Rust 课程 - P01 入门 [BV17x411w7KC].mp4")
                .is_file()
        );
        assert!(
            out_dir
                .join("影视飓风 - Rust 课程 - P02 进阶 [BV17x411w7KC].mp4")
                .is_file()
        );

        // Run 2 (still 0 `media_page` rows): MUST be 100% idempotent (`Unchanged`, Exit 0)!
        let rep2 = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep2.renamed, 0);
        assert_eq!(rep2.unchanged, 2);
        assert!(!rep2.has_partial_issues());
    }

    #[tokio::test]
    async fn non_tty_without_apply_or_dry_run_exits_usage_and_output_formats_render() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Demo", Some(100)).await;
        let orig = out_dir.join("170001-Demo.mp4");
        std::fs::write(&orig, b"bytes").unwrap();
        let (sz, ino) = file_size_and_inode(&orig);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-Demo.mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        // Non-interactive without `--apply` or `--dry-run` -> ExitKind::Usage (2), disk untouched!
        let err = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: false,
                dry_run: false,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), ExitKind::Usage);
        assert!(orig.is_file());

        // Dry-run renders JSON, JSONL, TSV, IDs, and Table cleanly without moving files.
        let dry = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir),
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(dry.planned, 1);
        assert!(orig.is_file());

        let plain = TableOptions {
            wide: true,
            is_tty: false,
            colored: false,
            term_width: None,
        };
        let json = render_rename_report(&dry, OutputFormat::Json, plain).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["planned"], 1);
        assert_eq!(v["target_style"], "readable");

        let jsonl = render_rename_report(&dry, OutputFormat::Jsonl, plain).unwrap();
        assert_eq!(jsonl.lines().count(), 1);
        let tsv = render_rename_report(&dry, OutputFormat::Tsv, plain).unwrap();
        assert!(tsv.starts_with("media_id\tbv_id\tpage\tstatus\told_path\tnew_path\tdetail\n"));
        let ids = render_rename_report(&dry, OutputFormat::Ids, plain).unwrap();
        assert_eq!(ids, "BV17x411w7KC");
        let tbl = render_rename_report(&dry, OutputFormat::Table, plain).unwrap();
        assert!(tbl.contains("BV17x411w7KC"));
    }

    #[tokio::test]
    async fn crash_recovery_after_db_updated_to_staged_fav_ren_file() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "AudioTrack", Some(100)).await;

        // Crash Case 1: DB ALREADY points to `.fav-ren-999-0.m4a` (preserving `.m4a` ext)
        // after StageToTemp wrote DB, before FinalizeFromTemp ran.
        let staged = out_dir.join(".fav-ren-999-0.m4a");
        std::fs::write(&staged, b"m4a-audio-bytes").unwrap();
        let (sz, ino) = file_size_and_inode(&staged);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                ".fav-ren-999-0.m4a".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(rep.renamed, 1);
        assert!(!staged.exists());
        let final_path = out_dir.join("影视飓风 - AudioTrack [BV17x411w7KC].m4a");
        assert!(final_path.is_file());
        assert_eq!(std::fs::read(&final_path).unwrap(), b"m4a-audio-bytes");
        assert_eq!(
            ctx.db.pages_for_media(170_001).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("影视飓风 - AudioTrack [BV17x411w7KC].m4a")
        );
    }

    #[tokio::test]
    async fn actual_on_disk_chain_2_cycle_and_fixed_point_skip_propagation() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Alpha", Some(100)).await;
        add_completed_media(&ctx, 10, 455_017_605, "BV1Q541167Qg", "Beta", Some(100)).await;

        let alpha_path = out_dir.join("影视飓风 - Alpha [BV17x411w7KC].mp4");
        let beta_path = out_dir.join("影视飓风 - Beta [BV1Q541167Qg].mp4");

        // 1. Real 2-cycle on disk: media 1 currently lives at Beta's target; media 2 currently lives
        //    at Alpha's target -> must swap atomically via 2-phase `.fav-ren-*.mp4`!
        std::fs::write(&beta_path, b"payload-alpha").unwrap();
        std::fs::write(&alpha_path, b"payload-beta").unwrap();
        let (s1, i1) = file_size_and_inode(&beta_path);
        let (s2, i2) = file_size_and_inode(&alpha_path);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "影视飓风 - Beta [BV1Q541167Qg].mp4".to_owned(),
                s1,
                i1,
            )
            .await
            .unwrap();
        ctx.db
            .mark_page_completed(
                455_017_605,
                2001,
                1,
                "".to_owned(),
                "影视飓风 - Alpha [BV17x411w7KC].mp4".to_owned(),
                s2,
                i2,
            )
            .await
            .unwrap();

        let rep_cycle = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_cycle.renamed, 2);
        assert_eq!(rep_cycle.items.iter().filter(|i| i.two_phase).count(), 1);
        assert_eq!(std::fs::read(&alpha_path).unwrap(), b"payload-alpha");
        assert_eq!(std::fs::read(&beta_path).unwrap(), b"payload-beta");
        // No leftover `.fav-ren-*` temp files
        let leftovers: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".fav-ren-"))
            .collect();
        assert!(leftovers.is_empty());

        // 2. Real chain on disk: media 1 at `old.mp4` -> Alpha (`A->B`), media 2 at Alpha -> Beta (`B->C`).
        //    First put an external blocker at Beta (`C`) and verify fixed-point `--on-conflict skip`
        //    propagates upstream so NEITHER moves and nothing is clobbered!
        std::fs::remove_file(&alpha_path).unwrap();
        std::fs::remove_file(&beta_path).unwrap();
        let old_path = out_dir.join("old.mp4");
        std::fs::write(&old_path, b"chain-1").unwrap();
        std::fs::write(&alpha_path, b"chain-2").unwrap();
        std::fs::write(&beta_path, b"external-blocker").unwrap();
        let (sa, ia) = file_size_and_inode(&old_path);
        let (sb, ib) = file_size_and_inode(&alpha_path);
        ctx.db
            .update_page_local_path(170_001, 1001, "old.mp4".to_owned(), sa, ia)
            .await
            .unwrap();
        ctx.db
            .update_page_local_path(
                455_017_605,
                2001,
                "影视飓风 - Alpha [BV17x411w7KC].mp4".to_owned(),
                sb,
                ib,
            )
            .await
            .unwrap();

        let rep_blocked = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Skip,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_blocked.renamed, 0);
        assert_eq!(rep_blocked.skipped_conflict, 2);
        assert_eq!(std::fs::read(&old_path).unwrap(), b"chain-1");
        assert_eq!(std::fs::read(&alpha_path).unwrap(), b"chain-2");
        assert_eq!(std::fs::read(&beta_path).unwrap(), b"external-blocker");

        // 3. Remove external blocker at Beta -> chain `B->C` then `A->B` runs directly with 0 temp files!
        std::fs::remove_file(&beta_path).unwrap();
        let rep_chain = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_chain.renamed, 2);
        assert!(rep_chain.items.iter().all(|i| !i.two_phase));
        assert!(!old_path.exists());
        assert_eq!(std::fs::read(&alpha_path).unwrap(), b"chain-1");
        assert_eq!(std::fs::read(&beta_path).unwrap(), b"chain-2");
    }

    #[tokio::test]
    async fn duplicate_destination_movers_skip_all_or_suffix_deterministically() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "DupTitle", Some(100)).await;

        let f1 = out_dir.join("part_a.mp4");
        let f2 = out_dir.join("part_b.mp4");
        std::fs::write(&f1, b"first").unwrap();
        std::fs::write(&f2, b"second").unwrap();
        let (s1, i1) = file_size_and_inode(&f1);
        let (s2, i2) = file_size_and_inode(&f2);
        // Two distinct cids with identical `(page=1, part="Same")` map to the exact same target!
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "Same".to_owned(),
                "part_a.mp4".to_owned(),
                s1,
                i1,
            )
            .await
            .unwrap();
        ctx.db
            .mark_page_completed(
                170_001,
                1002,
                1,
                "Same".to_owned(),
                "part_b.mp4".to_owned(),
                s2,
                i2,
            )
            .await
            .unwrap();

        // `--on-conflict skip` must skip BOTH competing movers rather than picking arbitrarily.
        let rep_skip = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Skip,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_skip.renamed, 0);
        assert_eq!(rep_skip.skipped_conflict, 2);
        assert!(f1.is_file() && f2.is_file());

        // `--on-conflict suffix` gives base name to first and ` (2)` to second!
        let rep_suf = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Suffix,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_suf.renamed, 2);
        assert_eq!(rep_suf.skipped_conflict, 0);
        assert!(
            out_dir
                .join("影视飓风 - DupTitle - P01 Same [BV17x411w7KC].mp4")
                .is_file()
        );
        assert!(
            out_dir
                .join("影视飓风 - DupTitle - P01 Same [BV17x411w7KC] (2).mp4")
                .is_file()
        );
    }

    #[tokio::test]
    async fn scope_filtering_active_vs_all_no_recheck_preserve_and_relink_only() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        ctx.db
            .upsert_ups([up::Model {
                up_id: 101,
                name: "OtherUP".to_owned(),
                state: UpState::Active.to_string(),
                sync_complete: true,
                resume_page: None,
            }])
            .await
            .unwrap();

        // Active media 1 in Set 10 (UP 100), Active media 2 in Set 10 (UP 101), Inactive media 3 in Set 20 (UP 100)
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "ActiveOne", Some(100)).await;
        add_completed_media(
            &ctx,
            10,
            455_017_605,
            "BV1Q541167Qg",
            "ActiveTwo",
            Some(101),
        )
        .await;
        add_completed_media(&ctx, 20, 2, "BV1xx411c7mD", "InactiveThree", Some(100)).await;

        // Media 1 was manually renamed on disk already -> should RelinkOnly!
        let f1_relocated = out_dir.join("影视飓风 - ActiveOne [BV17x411w7KC].mp4");
        std::fs::write(&f1_relocated, b"one").unwrap();
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-ActiveOne.mp4".to_owned(),
                Some(3),
                None,
            )
            .await
            .unwrap();

        // Media 2 in custom subfolder `favs/`
        let custom_dir = out_dir.join("favs");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let f2 = custom_dir.join("455017605-ActiveTwo.mp4");
        std::fs::write(&f2, b"two").unwrap();
        let (s2, i2) = file_size_and_inode(&f2);
        ctx.db
            .mark_page_completed(
                455_017_605,
                2001,
                1,
                "".to_owned(),
                "favs/455017605-ActiveTwo.mp4".to_owned(),
                s2,
                i2,
            )
            .await
            .unwrap();

        // Media 3 in inactive Set 20
        let f3 = out_dir.join("2-InactiveThree.mp4");
        std::fs::write(&f3, b"three").unwrap();
        let (s3, i3) = file_size_and_inode(&f3);
        ctx.db
            .mark_page_completed(
                2,
                3001,
                1,
                "".to_owned(),
                "2-InactiveThree.mp4".to_owned(),
                s3,
                i3,
            )
            .await
            .unwrap();

        // 1. Targeting inactive `--set 20` without `--all` -> Usage error (Exit 2).
        let err_inact = rename_with_report(
            &ctx,
            RenameOptions {
                set_ids: vec![20],
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err_inact.kind(), ExitKind::Usage);

        // 2. `--no-recheck` skips relocated Media 1 as `SkippedMissing` (Layer 1 only).
        let rep_no_recheck = rename_with_report(
            &ctx,
            RenameOptions {
                targets: vec!["BV17x411w7KC".to_owned()],
                recheck: false,
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_no_recheck.skipped_missing, 1);
        assert_eq!(rep_no_recheck.relinked_only, 0);

        // 3. Default `recheck: true` discovers Media 1 at exact target and performs RelinkOnly!
        let rep_relink = rename_with_report(
            &ctx,
            RenameOptions {
                targets: vec!["BV17x411w7KC".to_owned()],
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_relink.relinked_only, 1);
        assert_eq!(rep_relink.renamed, 0);
        assert_eq!(
            ctx.db.pages_for_media(170_001).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("影视飓风 - ActiveOne [BV17x411w7KC].mp4")
        );

        // 4. `--subdirs preserve` with `by-up` renames Media 2 IN-PLACE inside `favs/` without moving to `OtherUP/`.
        let rep_preserve = rename_with_report(
            &ctx,
            RenameOptions {
                targets: vec!["BV1Q541167Qg".to_owned()],
                style: Some(FilenameStyle::ByUp),
                subdirs: SubdirPolicy::Preserve,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_preserve.renamed, 1);
        assert!(custom_dir.join("ActiveTwo [BV1Q541167Qg].mp4").is_file());
        assert!(!out_dir.join("OtherUP").exists());

        // 5. `--no-prune-empty-dirs` leaves `favs/` behind when flattening to `legacy`.
        let rep_keep_dir = rename_with_report(
            &ctx,
            RenameOptions {
                targets: vec!["BV1Q541167Qg".to_owned()],
                style: Some(FilenameStyle::Legacy),
                subdirs: SubdirPolicy::Flatten,
                prune_empty_dirs: false,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_keep_dir.renamed, 1);
        assert_eq!(rep_keep_dir.pruned_dirs, 0);
        assert!(custom_dir.is_dir());

        // 6. Inactive Media 3 was untouched by active-only calls, and renames when `--all --set 20` is passed!
        assert!(f3.is_file());
        let rep_all = rename_with_report(
            &ctx,
            RenameOptions {
                set_ids: vec![20],
                include_inactive: true,
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_all.renamed, 1);
        assert!(
            out_dir
                .join("影视飓风 - InactiveThree [BV1xx411c7mD].mp4")
                .is_file()
        );
    }

    #[tokio::test]
    async fn non_tty_without_apply_or_dry_run_fails_fast_even_with_zero_mutations() {
        let (tmp, out_dir, ctx) = seed_workspace_db().await;

        // 1. Empty workspace (0 files to move) -> STILL fails fast with ExitKind::Usage (2).
        let err_empty = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: false,
                dry_run: false,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err_empty.kind(), ExitKind::Usage);

        // 2. Nonexistent output_dir -> fails fast with ExitKind::Usage (2) BEFORE checking disk!
        let err_missing_dir = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(tmp.path().join("does-not-exist")),
                apply: false,
                dry_run: false,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err_missing_dir.kind(), ExitKind::Usage);

        // 3. Tracked file already at exact target (0 mutations) -> STILL fails fast with Usage (2)
        //    and creates no `.fav-case-probe-*` files in `output_dir`.
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "AlreadyDone", Some(100)).await;
        let already = out_dir.join("影视飓风 - AlreadyDone [BV17x411w7KC].mp4");
        std::fs::write(&already, b"ok").unwrap();
        let (sz, ino) = file_size_and_inode(&already);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "影视飓风 - AlreadyDone [BV17x411w7KC].mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        let err_unchanged = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: false,
                dry_run: false,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err_unchanged.kind(), ExitKind::Usage);

        let probes: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".fav-case-probe-")
            })
            .collect();
        assert!(probes.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_literal_backslash_filename_and_canonical_prune_never_escape_output_dir() {
        let (tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Demo", Some(100)).await;

        // Reproduces F1: existing `x/` subdir + external `sibling/Demo [BV17x411w7KC].mp4` +
        // literal Unix filename `x\..\..\sibling\Demo [BV17x411w7KC].mp4` inside `output_dir`.
        std::fs::create_dir_all(out_dir.join("x")).unwrap();
        let sibling_dir = tmp.path().join("sibling");
        std::fs::create_dir_all(&sibling_dir).unwrap();
        let external_file = sibling_dir.join("Demo [BV17x411w7KC].mp4");
        std::fs::write(&external_file, b"external-do-not-touch").unwrap();

        let literal_name = r"x\..\..\sibling\Demo [BV17x411w7KC].mp4";
        let literal_file = out_dir.join(literal_name);
        std::fs::write(&literal_file, b"internal-literal-backslash").unwrap();
        // Tracked page with stale path so reconcile relocates via native `new_full_path`!
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-Demo.mp4".to_owned(),
                Some(26),
                None,
            )
            .await
            .unwrap();

        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                subdirs: SubdirPolicy::Flatten,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep.renamed, 1);
        assert!(!literal_file.exists());
        assert_eq!(
            std::fs::read(out_dir.join("影视飓风 - Demo [BV17x411w7KC].mp4")).unwrap(),
            b"internal-literal-backslash"
        );
        // External sibling file MUST remain untouched!
        assert_eq!(
            std::fs::read(&external_file).unwrap(),
            b"external-do-not-touch"
        );

        // Verify `prune_vacated_empty_dirs` rejects both symlinked dirs pointing outside
        // `output_dir` AND lexical `..` escape paths!
        let ext_empty_1 = tmp.path().join("ext_empty_symlink_target");
        let ext_empty_2 = tmp.path().join("ext_empty_lexical");
        std::fs::create_dir_all(&ext_empty_1).unwrap();
        std::fs::create_dir_all(&ext_empty_2).unwrap();
        let sym_inside = out_dir.join("symlink_escape");
        std::os::unix::fs::symlink(&ext_empty_1, &sym_inside).unwrap();
        let lexical_escape = out_dir
            .join("x")
            .join("..")
            .join("..")
            .join("ext_empty_lexical");

        let mut vacated = BTreeSet::new();
        vacated.insert(sym_inside.clone());
        vacated.insert(lexical_escape);
        let pruned = prune_vacated_empty_dirs(&out_dir, &vacated);
        assert_eq!(pruned, 0);
        assert!(
            ext_empty_1.is_dir(),
            "external symlink target must NOT be pruned"
        );
        assert!(
            ext_empty_2.is_dir(),
            "lexical traversal target must NOT be pruned"
        );
        assert!(std::fs::symlink_metadata(&sym_inside).is_ok());
    }

    #[test]
    fn move_file_safe_refuses_overwrite_and_stage_retries_collision_without_clobbering() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.mp4");
        let dst = tmp.path().join("dst.mp4");
        std::fs::write(&src, b"source-bytes").unwrap();
        std::fs::write(&dst, b"existing-dst-bytes").unwrap();

        // F2: atomic hard_link refuses overwrite with `AlreadyExists`, leaving both intact.
        let err = move_file_safe(&src, &dst).unwrap_err();
        assert!(matches!(err, MoveError::AlreadyExists(_)));
        assert_eq!(std::fs::read(&src).unwrap(), b"source-bytes");
        assert_eq!(std::fs::read(&dst).unwrap(), b"existing-dst-bytes");

        // F2: `stage_file_to_unique_temp` retries cleanly on concurrent collision without clobbering
        // pre-existing `.fav-ren-*` file!
        let colliding_stage = tmp.path().join(".fav-ren-99999-0.mp4");
        std::fs::write(&colliding_stage, b"other-process-staged-video").unwrap();
        let (actual_tmp, outcome) = stage_file_to_unique_temp(&src, &colliding_stage).unwrap();
        assert!(matches!(outcome, MoveOutcome::Renamed));
        assert_ne!(actual_tmp, colliding_stage);
        assert!(!src.exists());
        assert_eq!(
            std::fs::read(&colliding_stage).unwrap(),
            b"other-process-staged-video"
        );
        assert_eq!(std::fs::read(&actual_tmp).unwrap(), b"source-bytes");
    }

    #[test]
    fn exdev_copy_uses_part_staging_preserves_colliding_files_and_verifies_source_identity() {
        use crate::reconcile::{MediaClass, classify_media_extension};

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source.mp4");
        let dst = tmp.path().join("dest.mp4");
        std::fs::write(&src, b"video-payload-12345").unwrap();

        // F5: `.part` staging files are excluded by `DiskIndex::scan` (`MediaClass::NonMedia`).
        assert_eq!(
            classify_media_extension(Path::new(".fav-ren-copy-123-0.part")),
            MediaClass::NonMedia
        );

        // F3: pre-create the NEXT `.fav-ren-copy-{pid}-{seq}.part` path to force an `AlreadyExists`
        // collision and verify it is NOT deleted and copy retries to the next sequence number!
        let pid = std::process::id();
        let peek_seq = RENAME_TEMP_COUNTER.load(Ordering::Relaxed);
        let pre_existing_part = tmp
            .path()
            .join(format!(".fav-ren-copy-{pid}-{peek_seq}.part"));
        std::fs::write(&pre_existing_part, b"pre-existing-do-not-delete").unwrap();

        let src_meta = std::fs::symlink_metadata(&src).unwrap();
        let pending = copy_file_cross_device_safe(&src, &dst, &src_meta).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"video-payload-12345");
        assert_eq!(
            std::fs::read(&pre_existing_part).unwrap(),
            b"pre-existing-do-not-delete",
            "F3: colliding pre-existing .part file MUST NOT be deleted"
        );

        // F3: open failure (src removed before copy) MUST NOT delete any pre-existing `.part` file.
        let missing_src = tmp.path().join("gone.mp4");
        let err_open =
            copy_file_cross_device_safe(&missing_src, &tmp.path().join("d2.mp4"), &src_meta)
                .unwrap_err();
        assert!(matches!(err_open, MoveError::Other(_)));
        assert_eq!(
            std::fs::read(&pre_existing_part).unwrap(),
            b"pre-existing-do-not-delete"
        );

        // F2/F5: copying onto an existing `dst` fails with `AlreadyExists` and leaves 0 new `.part` leftovers.
        let err_exists = copy_file_cross_device_safe(&src, &dst, &src_meta).unwrap_err();
        assert!(matches!(err_exists, MoveError::AlreadyExists(_)));
        assert_eq!(std::fs::read(&dst).unwrap(), b"video-payload-12345");
        let remaining_parts: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .collect();
        assert_eq!(remaining_parts.len(), 1);
        assert_eq!(remaining_parts[0].path(), pre_existing_part);

        // F4: if `src` is replaced by a different file (new inode) before unlink, refuse to delete
        // the replacement file and surface an error!
        #[cfg(unix)]
        {
            let replacement_tmp = tmp.path().join("replacement.tmp");
            std::fs::write(&replacement_tmp, b"brand-new-replacement-file").unwrap();
            std::fs::rename(&replacement_tmp, &src).unwrap();
            let err_replaced = unlink_verified_cross_device_source(&pending).unwrap_err();
            assert!(
                err_replaced.to_string().contains("identity changed"),
                "unexpected error: {err_replaced:#}"
            );
            assert_eq!(
                std::fs::read(&src).unwrap(),
                b"brand-new-replacement-file",
                "F4: replacement file at old_src must NOT be deleted!"
            );
        }

        // F4: missing source surfaces an error instead of silently succeeding.
        std::fs::remove_file(&src).unwrap();
        let err_missing = unlink_verified_cross_device_source(&pending).unwrap_err();
        assert!(err_missing.to_string().contains("disappeared"));
    }

    #[tokio::test]
    async fn chain_and_cycle_db_persistence_failures_abort_dependents_and_rollback_staged() {
        use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};

        // 1. Dependency chain `B -> C`, `A -> B`: inject SQLite failure on `B`'s DB update (cid 2001)
        //    and verify downstream `A -> B` (cid 1001) is IMMEDIATELY aborted as `Failed` without
        //    moving `A` on disk!
        {
            let (_tmp, out_dir, ctx) = seed_workspace_db().await;
            add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Alpha", Some(100)).await;
            add_completed_media(&ctx, 10, 455_017_605, "BV1Q541167Qg", "Beta", Some(100)).await;

            let old_a = out_dir.join("old_a.mp4");
            let alpha_path = out_dir.join("影视飓风 - Alpha [BV17x411w7KC].mp4");
            let beta_path = out_dir.join("影视飓风 - Beta [BV1Q541167Qg].mp4");
            std::fs::write(&old_a, b"payload-a").unwrap();
            std::fs::write(&alpha_path, b"payload-b").unwrap();
            let (sa, ia) = file_size_and_inode(&old_a);
            let (sb, ib) = file_size_and_inode(&alpha_path);
            ctx.db
                .mark_page_completed(
                    170_001,
                    1001,
                    1,
                    "".to_owned(),
                    "old_a.mp4".to_owned(),
                    sa,
                    ia,
                )
                .await
                .unwrap();
            ctx.db
                .mark_page_completed(
                    455_017_605,
                    2001,
                    1,
                    "".to_owned(),
                    "影视飓风 - Alpha [BV17x411w7KC].mp4".to_owned(),
                    sb,
                    ib,
                )
                .await
                .unwrap();

            ctx.db
                .conn
                .execute(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "CREATE TRIGGER fail_cid_2001 BEFORE UPDATE ON media_page \
                     WHEN NEW.cid = 2001 BEGIN SELECT RAISE(ABORT, 'injected chain DB failure'); END;",
                ))
                .await
                .unwrap();

            let rep = rename_with_report(
                &ctx,
                RenameOptions {
                    style: Some(FilenameStyle::Readable),
                    output_dir: Some(out_dir.clone()),
                    apply: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(rep.renamed, 0);
            assert_eq!(rep.failed, 2);
            // Downstream `A` MUST NOT have moved into `alpha_path`!
            assert_eq!(std::fs::read(&old_a).unwrap(), b"payload-a");
            assert!(!alpha_path.exists());
            assert_eq!(std::fs::read(&beta_path).unwrap(), b"payload-b");
            let a_item = rep.items.iter().find(|i| i.cid == Some(1001)).unwrap();
            assert_eq!(a_item.status, RenameItemStatus::Failed);
            assert!(
                a_item
                    .detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("upstream move"),
                "expected upstream abort detail, got: {:?}",
                a_item.detail
            );
        }

        // 2. 2-cycle `A <-> B`: inject SQLite failure on `StageToTemp` of `A` (cid 1001) -> MUST
        //    immediately abort the cycle (NEVER execute `B -> A_orig`!), roll back `tmp -> A_orig`,
        //    and mark BOTH `A` and `B` as `Failed`!
        {
            let (_tmp, out_dir, ctx) = seed_workspace_db().await;
            add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "Alpha", Some(100)).await;
            add_completed_media(&ctx, 10, 455_017_605, "BV1Q541167Qg", "Beta", Some(100)).await;

            let alpha_path = out_dir.join("影视飓风 - Alpha [BV17x411w7KC].mp4");
            let beta_path = out_dir.join("影视飓风 - Beta [BV1Q541167Qg].mp4");
            // Media 170001 (A) currently lives at `beta_path`; Media 455017605 (B) lives at `alpha_path`.
            std::fs::write(&beta_path, b"payload-alpha").unwrap();
            std::fs::write(&alpha_path, b"payload-beta").unwrap();
            let (s1, i1) = file_size_and_inode(&beta_path);
            let (s2, i2) = file_size_and_inode(&alpha_path);
            ctx.db
                .mark_page_completed(
                    170_001,
                    1001,
                    1,
                    "".to_owned(),
                    "影视飓风 - Beta [BV1Q541167Qg].mp4".to_owned(),
                    s1,
                    i1,
                )
                .await
                .unwrap();
            ctx.db
                .mark_page_completed(
                    455_017_605,
                    2001,
                    1,
                    "".to_owned(),
                    "影视飓风 - Alpha [BV17x411w7KC].mp4".to_owned(),
                    s2,
                    i2,
                )
                .await
                .unwrap();

            ctx.db
                .conn
                .execute(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "CREATE TRIGGER fail_stage_1001 BEFORE UPDATE ON media_page \
                     WHEN NEW.cid = 1001 BEGIN SELECT RAISE(ABORT, 'injected stage DB failure'); END;",
                ))
                .await
                .unwrap();

            let rep = rename_with_report(
                &ctx,
                RenameOptions {
                    style: Some(FilenameStyle::Readable),
                    output_dir: Some(out_dir.clone()),
                    apply: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(rep.renamed, 0);
            assert_eq!(rep.failed, 2);
            // `A` was rolled back to `beta_path`, `B` never moved out of `alpha_path`, 0 temp files left!
            assert_eq!(std::fs::read(&beta_path).unwrap(), b"payload-alpha");
            assert_eq!(std::fs::read(&alpha_path).unwrap(), b"payload-beta");
            let leftovers: Vec<_> = std::fs::read_dir(&out_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with(".fav-ren-"))
                .collect();
            assert!(
                leftovers.is_empty(),
                "expected rollback to leave 0 .fav-ren-* files"
            );
            let a_item = rep.items.iter().find(|i| i.cid == Some(1001)).unwrap();
            assert!(
                a_item
                    .detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("rolled back"),
                "expected rollback detail, got: {:?}",
                a_item.detail
            );
        }
    }

    #[tokio::test]
    async fn duplicate_recorded_path_refuses_move_with_and_without_recheck() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        // Active media 170001 (in-scope) AND inactive media 2 (out-of-scope) both point to `shared.mp4`!
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "InScope", Some(100)).await;
        add_completed_media(&ctx, 20, 2, "BV1xx411c7mD", "OutOfScope", Some(100)).await;

        let shared = out_dir.join("shared.mp4");
        std::fs::write(&shared, b"shared-payload").unwrap();
        let (sz, ino) = file_size_and_inode(&shared);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "shared.mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();
        ctx.db
            .mark_page_completed(2, 3001, 1, "".to_owned(), "shared.mp4".to_owned(), sz, ino)
            .await
            .unwrap();

        for recheck in [true, false] {
            let rep = rename_with_report(
                &ctx,
                RenameOptions {
                    style: Some(FilenameStyle::Readable),
                    recheck,
                    output_dir: Some(out_dir.clone()),
                    apply: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            assert_eq!(
                rep.renamed, 0,
                "recheck={recheck} must NOT move shared file"
            );
            assert_eq!(rep.skipped_ambiguous, 1, "recheck={recheck}");
            assert!(
                shared.is_file(),
                "shared file must stay untouched (recheck={recheck})"
            );
            assert!(
                rep.items[0]
                    .detail
                    .as_deref()
                    .unwrap_or("")
                    .contains("DuplicateRecordedPath"),
                "expected DuplicateRecordedPath detail, got: {:?}",
                rep.items[0].detail
            );
        }
    }

    #[tokio::test]
    async fn budget_capped_unverified_pages_and_legacy_report_skipped_unverified_not_missing() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(
            &ctx,
            10,
            170_001,
            "BV17x411w7KC",
            "CappedTracked",
            Some(100),
        )
        .await;
        add_completed_media(
            &ctx,
            10,
            455_017_605,
            "BV1Q541167Qg",
            "CappedLegacy",
            Some(100),
        )
        .await;

        // Create 135 unrelated `.mp4` files (exceeding default `max_tag_probes = 128`) so Layer 4
        // hits the probe cap!
        for i in 0..135 {
            std::fs::write(out_dir.join(format!("unrelated_{i:03}.mp4")), b"noise").unwrap();
        }
        // Create two relocated files whose filenames have NO IDs and sort AFTER the first 128
        // unrelated files, carrying valid `fav:aid;cid` tags.
        let tracked_hidden = out_dir.join("zzz_mystery_a.mp4");
        let tracked_payload = format!("mock-mp4\n{}\n", format_comment_tag(170_001, 1001));
        std::fs::write(&tracked_hidden, tracked_payload.as_bytes()).unwrap();
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-CappedTracked.mp4".to_owned(),
                None,
                None,
            )
            .await
            .unwrap();

        let legacy_hidden = out_dir.join("zzz_mystery_b.mp4");
        let legacy_payload = format!("mock-mp4\n{}\n", format_comment_tag(455_017_605, 2001));
        std::fs::write(&legacy_hidden, legacy_payload.as_bytes()).unwrap();

        // 1. Default (non-deep): probe cap is hit -> BOTH tracked page and legacy media reported as
        //    `SkippedUnverified` with `--deep` advice, NEVER as `SkippedMissing`!
        let capped = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                deep: false,
                output_dir: Some(out_dir.clone()),
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            capped.skipped_missing, 0,
            "capped items must NOT be Missing"
        );
        assert_eq!(
            capped.skipped_unverified, 2,
            "expected both tracked and legacy items to be SkippedUnverified, got: {capped:?}"
        );
        assert!(capped.has_partial_issues());
        for item in capped
            .items
            .iter()
            .filter(|i| i.status == RenameItemStatus::SkippedUnverified)
        {
            assert!(
                item.detail.as_deref().unwrap_or("").contains("--deep"),
                "expected --deep advice in detail: {:?}",
                item.detail
            );
        }

        // 2. `--deep`: probes exhaustively and recovers BOTH files cleanly!
        let deep_rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                deep: true,
                output_dir: Some(out_dir),
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(deep_rep.skipped_unverified, 0);
        assert_eq!(deep_rep.skipped_missing, 0);
        assert_eq!(deep_rep.planned, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_distinct_hardlinks_trigger_conflict_policy_not_case_only() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "HardlinkVid", Some(100)).await;

        let orig = out_dir.join("170001-HardlinkVid.mp4");
        let dst = out_dir.join("影视飓风 - HardlinkVid [BV17x411w7KC].mp4");
        std::fs::write(&orig, b"shared-inode-payload").unwrap();
        std::fs::hard_link(&orig, &dst).unwrap();

        let (sz, ino) = file_size_and_inode(&orig);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-HardlinkVid.mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        // 1. `--on-conflict fail` MUST abort pre-flight with Runtime error (NOT treat as case-only
        //    and NOT stage `.fav-ren-*`!).
        let err = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Fail,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), ExitKind::Runtime);
        assert!(orig.is_file() && dst.is_file());
        let leftovers: Vec<_> = std::fs::read_dir(&out_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".fav-ren-"))
            .collect();
        assert!(leftovers.is_empty());

        // 2. `--on-conflict skip` skips cleanly without moving either hardlink.
        let rep_skip = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Skip,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_skip.renamed, 0);
        assert_eq!(rep_skip.skipped_conflict, 1);
        assert!(orig.is_file() && dst.is_file());

        // 3. `--on-conflict suffix` renames `orig` to `... (2).mp4` while preserving `dst`!
        let rep_suf = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                on_conflict: ConflictPolicy::Suffix,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep_suf.renamed, 1);
        assert!(!orig.exists());
        assert!(dst.is_file());
        assert!(
            out_dir
                .join("影视飓风 - HardlinkVid [BV17x411w7KC] (2).mp4")
                .is_file()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_relative_symlink_is_refused_on_same_device_move() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "SymDemo", Some(100)).await;

        let raw_dir = out_dir.join("raw");
        std::fs::create_dir_all(&raw_dir).unwrap();
        let target_real = raw_dir.join("video.mp4");
        std::fs::write(&target_real, b"real-video-bytes").unwrap();

        let sym_path = out_dir.join("170001-SymDemo.mp4");
        std::os::unix::fs::symlink(Path::new("raw/video.mp4"), &sym_path).unwrap();
        let (sz, ino) = file_size_and_inode(&sym_path);
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-SymDemo.mp4".to_owned(),
                sz,
                ino,
            )
            .await
            .unwrap();

        // Moving to `by-up` crosses into `影视飓风/` on the same device: MUST refuse the symlink
        // uniformly rather than moving it into a dangling relative link!
        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::ByUp),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep.renamed, 0);
        assert_eq!(rep.failed, 1);
        assert!(
            rep.items[0]
                .detail
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
                .contains("symlink"),
            "expected symlink refusal detail, got: {:?}",
            rep.items[0].detail
        );
        // Symlink remains intact and resolvable at its original path, DB untouched!
        assert!(
            std::fs::symlink_metadata(&sym_path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&sym_path).unwrap(), b"real-video-bytes");
        assert!(!out_dir.join("影视飓风").exists());
        assert_eq!(
            ctx.db.pages_for_media(170_001).await.unwrap()[0]
                .local_path
                .as_deref(),
            Some("170001-SymDemo.mp4")
        );
    }

    #[tokio::test]
    async fn interactive_decline_writes_zero_deferred_up_or_expired_account_updates() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // Tiny local HTTP mock for `/x/web-interface/nav`, `/x/frontend/finger/spi`, and
        // `/x/web-interface/wbi/view`: `SESSDATA=expired` returns `-101`, `SESSDATA=ok` returns UP 777.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let is_expired_cookie = req.contains("SESSDATA=expired");
                    let body = if path.starts_with("/x/web-interface/nav") {
                        r#"{"code":0,"message":"0","data":{"isLogin":true,"mid":2,"uname":"Bob","wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#
                            .to_owned()
                    } else if path.starts_with("/x/frontend/finger/spi") {
                        r#"{"code":0,"message":"0","data":{"b_3":"B3","b_4":"B4"}}"#.to_owned()
                    } else if path.starts_with("/x/web-interface/wbi/view") {
                        if is_expired_cookie {
                            r#"{"code":-101,"message":"not logged in"}"#.to_owned()
                        } else {
                            r#"{"code":0,"message":"0","data":{"aid":170001,"bvid":"BV17x411w7KC","title":"MissingFileVid","owner":{"mid":777,"name":"FetchedOwner"},"pages":[{"cid":1001,"page":1,"part":"P1"}]}}"#
                                .to_owned()
                        }
                    } else {
                        r#"{"code":0,"message":"0","data":{}}"#.to_owned()
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let ws = Workspace::new(tmp.path().join("ws"));
        ws.ensure_dirs().unwrap();
        let out_dir = tmp.path().join("videos");
        std::fs::create_dir_all(&out_dir).unwrap();

        let db = Db::open_in_memory().await.unwrap();
        // Account 1 returns `-101` (deferred expired update); Account 2 succeeds returning UP 777!
        db.upsert_account(account::Model {
            account_id: 1,
            name: "ExpiredAcct".to_owned(),
            cookies: "SESSDATA=expired".to_owned(),
            state: AccountState::Active.to_string(),
            refresh_token: None,
        })
        .await
        .unwrap();
        db.upsert_account(account::Model {
            account_id: 2,
            name: "GoodAcct".to_owned(),
            cookies: "SESSDATA=ok".to_owned(),
            state: AccountState::Active.to_string(),
            refresh_token: None,
        })
        .await
        .unwrap();
        db.upsert_sets([set::Model {
            set_id: 10,
            name: "ActiveSet".to_owned(),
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

        let base_url = reqwest::Url::parse(&format!("http://{addr}")).unwrap();
        let api_cfg = BiliClientConfig {
            api_base_url: base_url.clone(),
            passport_base_url: base_url,
            connect_timeout: std::time::Duration::from_secs(5),
            read_timeout: std::time::Duration::from_secs(5),
            api_request_timeout: std::time::Duration::from_secs(5),
            max_retries: 0,
            base_backoff: std::time::Duration::from_millis(5),
            max_backoff: std::time::Duration::from_millis(10),
            min_request_interval: std::time::Duration::ZERO,
            wbi_ttl: std::time::Duration::from_secs(3600),
        };
        let ctx = AppContext::for_test(
            ws,
            Config::default(),
            db,
            Arc::new(MockMuxer::succeeding()),
            api_cfg,
        );

        // Media 170001 has NO UP in DB and its file is MISSING on disk -> 0 file moves, 0 relinks,
        // yet deferred UP metadata (1) + deferred expired account (1) ARE pending!
        add_completed_media(&ctx, 10, 170_001, "BV17x411w7KC", "MissingFileVid", None).await;
        ctx.db
            .mark_page_completed(
                170_001,
                1001,
                1,
                "".to_owned(),
                "170001-MissingFileVid.mp4".to_owned(),
                Some(123),
                None,
            )
            .await
            .unwrap();

        // 1. Declining `[y/N]` MUST be prompted (showing both deferred DB writes!) and write
        //    NOTHING to SQLite!
        let seen_prompt = Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_prompt_cb = Arc::clone(&seen_prompt);
        let declined = rename_with_report_inner(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                fetch_missing_meta: true,
                output_dir: Some(out_dir.clone()),
                apply: false,
                dry_run: false,
                ..Default::default()
            },
            Some(Box::new(move |prompt, _preview| {
                *seen_prompt_cb.lock().unwrap() = Some(prompt.to_owned());
                Ok(false)
            })),
        )
        .await
        .unwrap();

        assert!(declined.aborted, "declining prompt must abort");
        let prompt_str = seen_prompt
            .lock()
            .unwrap()
            .clone()
            .expect("interactive confirmation MUST be prompted for deferred DB mutations");
        assert!(
            prompt_str.contains("1 UP metadata update(s)"),
            "prompt missing UP update summary: {prompt_str}"
        );
        assert!(
            prompt_str.contains("1 expired account update(s)"),
            "prompt missing expired account summary: {prompt_str}"
        );
        assert!(
            ctx.db
                .primary_up_infos_for_media_ids(&[170_001])
                .await
                .unwrap()
                .is_empty(),
            "declined interactive rename MUST NOT persist fetched UP metadata"
        );
        assert_eq!(
            ctx.db.get_account(1).await.unwrap().state,
            AccountState::Active.as_str(),
            "declined interactive rename MUST NOT mark account Expired"
        );

        // 2. Confirming `[y/N]` DOES persist BOTH deferred DB mutations!
        let confirmed = rename_with_report_inner(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                fetch_missing_meta: true,
                output_dir: Some(out_dir),
                apply: false,
                dry_run: false,
                ..Default::default()
            },
            Some(Box::new(|_prompt, _preview| Ok(true))),
        )
        .await
        .unwrap();
        assert!(!confirmed.aborted);
        let ups = ctx
            .db
            .primary_up_infos_for_media_ids(&[170_001])
            .await
            .unwrap();
        assert_eq!(
            ups.get(&170_001).map(|u| u.name.as_str()),
            Some("FetchedOwner")
        );
        assert_eq!(ups.get(&170_001).map(|u| u.is_owner), Some(true));
        assert_eq!(
            ctx.db.get_account(1).await.unwrap().state,
            AccountState::Expired.as_str()
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn rename_resumes_completed_pages_of_partial_pending_failed_and_downloading_medias() {
        let (_tmp, out_dir, ctx) = seed_workspace_db().await;

        let cases = [
            (170_001, "BV17x411w7KC", "PartialPend", MediaState::Pending),
            (
                455_017_605,
                "BV1Q541167Qg",
                "PartialFail",
                MediaState::Failed,
            ),
            (2, "BV1xx411c7mD", "PartialDl", MediaState::Downloading),
        ];

        for (aid, bvid, title, state) in cases {
            ctx.db
                .upsert_medias([media::Model {
                    id: aid,
                    bv_id: bvid.to_owned(),
                    title: title.to_owned(),
                    r#type: MediaType::Video.to_string(),
                    state: state.to_string(),
                    retry_count: 0,
                    last_error: None,
                    updated_at: None,
                }])
                .await
                .unwrap();
            ctx.db
                .upsert_media_sets([media_set::Model {
                    id: aid,
                    set_id: 10,
                }])
                .await
                .unwrap();
            ctx.db
                .upsert_owner_media_ups([media_up::Model {
                    id: aid,
                    up_id: 100,
                    from_up_feed: false,
                    is_owner: true,
                }])
                .await
                .unwrap();

            let p1_name = format!("{aid}-{title}(1)-One.mp4");
            let p1_path = out_dir.join(&p1_name);
            std::fs::write(&p1_path, b"completed-p1").unwrap();
            let (sz, ino) = file_size_and_inode(&p1_path);
            ctx.db
                .mark_page_completed(aid, aid * 10 + 1, 1, "One".to_owned(), p1_name, sz, ino)
                .await
                .unwrap();
            // P2 is still Failed/Pending with no file on disk -> must remain untouched!
            ctx.db
                .mark_page_failed(aid, aid * 10 + 2, 2, "Two".to_owned())
                .await
                .unwrap();
        }

        let report = rename_with_report(
            &ctx,
            RenameOptions {
                style: Some(FilenameStyle::Readable),
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        assert_eq!(report.renamed, 3, "report: {report:?}");
        assert_eq!(report.skipped_missing, 0);
        assert_eq!(report.failed, 0);

        for (aid, bvid, title, expected_state) in cases {
            let expected_name = format!("影视飓风 - {title} - P01 One [{bvid}].mp4");
            assert!(
                out_dir.join(&expected_name).is_file(),
                "missing renamed P1 '{expected_name}'"
            );
            assert_eq!(
                ctx.db.get_media(aid).await.unwrap().state,
                expected_state.as_str(),
                "partial parent media state must remain unchanged"
            );
            let pages = ctx.db.pages_for_media(aid).await.unwrap();
            assert_eq!(pages.len(), 2);
            assert_eq!(pages[0].state, MediaPageState::Completed.as_str());
            assert_eq!(pages[0].local_path.as_deref(), Some(expected_name.as_str()));
            assert_eq!(pages[1].state, MediaPageState::Failed.as_str());
            assert_eq!(pages[1].local_path, None);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prune_vacated_empty_dirs_skips_internal_directory_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("output");
        let real_dir = out_dir.join("real");
        let nested_real = real_dir.join("sub");
        std::fs::create_dir_all(&nested_real).unwrap();
        let alias = out_dir.join("alias");
        std::os::unix::fs::symlink(&real_dir, &alias).unwrap();

        // Both direct symlink (`output/alias`) and child-through-symlink (`output/alias/sub`)
        // must be skipped BEFORE canonicalizing so `output/real` is NOT deleted and `output/alias`
        // never becomes dangling!
        let mut vacated = BTreeSet::new();
        vacated.insert(alias.clone());
        vacated.insert(alias.join("sub"));

        let pruned = prune_vacated_empty_dirs(&out_dir, &vacated);
        assert_eq!(
            pruned, 0,
            "must not prune through internal directory symlink"
        );
        assert!(real_dir.is_dir(), "symlink target output/real must survive");
        assert!(
            nested_real.is_dir(),
            "nested target output/real/sub must survive"
        );
        assert!(
            std::fs::metadata(&alias).is_ok(),
            "output/alias symlink must not become dangling"
        );

        // Real non-symlink empty dirs strictly inside `output` still prune normally.
        let real_vacated = BTreeSet::from([nested_real.clone()]);
        let pruned_real = prune_vacated_empty_dirs(&out_dir, &real_vacated);
        assert_eq!(pruned_real, 2);
        assert!(!real_dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn file_identity_detects_in_place_edit_and_hardlink_tolerates_nlink_ctime_bump() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.mp4");
        std::fs::write(&src, b"original-16-byte").unwrap();
        let before_meta = std::fs::symlink_metadata(&src).unwrap();
        let before_id = FileIdentity::from_metadata(&before_meta);

        // 1. P2-4: `hard_link` bumps Unix `st_nlink`/`ctime`, so `matches_same_hardlink` still
        //    recognizes the linked inode while rejecting a replaced `dst`.
        let linked = tmp.path().join("linked.mp4");
        std::fs::hard_link(&src, &linked).unwrap();
        let linked_meta = std::fs::symlink_metadata(&linked).unwrap();
        let linked_id = FileIdentity::from_metadata(&linked_meta);
        assert!(linked_id.matches_same_hardlink(&before_id));

        let replacement = tmp.path().join("replacement.mp4");
        std::fs::write(&replacement, b"original-16-byte").unwrap();
        let repl_id =
            FileIdentity::from_metadata(&std::fs::symlink_metadata(&replacement).unwrap());
        assert!(!repl_id.matches_same_hardlink(&before_id));
        assert!(!repl_id.matches_same_source(&linked_id));
        std::fs::remove_file(&linked).unwrap();

        // 2. P2-5: In-place edit preserving inode AND exact byte length updates mtime/ctime ->
        //    `unlink_verified_cross_device_source` refuses to unlink the modified original!
        let snap_id = FileIdentity::from_metadata(&std::fs::symlink_metadata(&src).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
        {
            use std::io::Seek as _;
            let mut f = OpenOptions::new().write(true).open(&src).unwrap();
            f.seek(std::io::SeekFrom::Start(0)).unwrap();
            f.write_all(b"MODIFIED-16-byte").unwrap();
            f.sync_all().unwrap();
        }
        let edited_id = FileIdentity::from_metadata(&std::fs::symlink_metadata(&src).unwrap());
        assert_eq!(edited_id.dev, snap_id.dev);
        assert_eq!(edited_id.ino, snap_id.ino);
        assert_eq!(edited_id.len, snap_id.len);
        assert!(
            !edited_id.matches_same_source(&snap_id),
            "same-inode same-len in-place edit must fail matches_same_source"
        );

        let err = unlink_verified_cross_device_source(&PendingCrossDeviceUnlink {
            src_path: src.clone(),
            expected_identity: snap_id,
        })
        .unwrap_err();
        assert!(err.to_string().contains("file identity changed"));
        assert_eq!(std::fs::read(&src).unwrap(), b"MODIFIED-16-byte");
    }

    #[tokio::test]
    async fn legacy_backfill_rejects_mismatched_bvid_and_guards_unique_bvid_collision() {
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpListener,
        };

        let (_tmp, out_dir, mut ctx) = seed_workspace_db().await;

        // 1. Direct transactional test for `persist_legacy_backfill_page_tx`: another media row
        //    (`id = 9999`) already occupies `BV17x411w7KC` -> must NOT roll back on UNIQUE error;
        //    commits `media_page` and `media.title` cleanly while skipping `bv_id` update!
        add_completed_media(&ctx, 10, 9_999, "BV17x411w7KC", "OtherHolder", Some(100)).await;
        add_completed_media(&ctx, 10, 170_001, "av170001", "OldTitle", Some(100)).await;

        let bf_plan = BackfillMediaPlan {
            pages: vec![BackfillPageSeed {
                cid: 5001,
                page: 1,
                part: "P1".to_owned(),
                matched_pre_move: Some(("170001-OldTitle.mp4".to_owned(), Some(10), None)),
            }],
            has_unmatched_pages: false,
            refreshed_title: Some("UpdatedTitle".to_owned()),
            refreshed_bvid: Some("BV17x411w7KC".to_owned()),
        };
        persist_legacy_backfill_page_tx(
            &ctx.db,
            170_001,
            5001,
            1,
            "P1",
            "影视飓风 - UpdatedTitle [BV17x411w7KC].mp4".to_owned(),
            Some(10),
            None,
            &bf_plan,
        )
        .await
        .expect("UNIQUE bv_id collision must not roll back legacy backfill transaction");

        let m1 = ctx.db.get_media(170_001).await.unwrap();
        assert_eq!(m1.title, "UpdatedTitle");
        assert_eq!(
            m1.bv_id, "av170001",
            "colliding bv_id must be skipped safely"
        );
        assert_eq!(ctx.db.pages_for_media(170_001).await.unwrap().len(), 1);

        // 2. End-to-end `rename --fetch-missing-meta`:
        //    - Media 455017605 (`av455017605`): `/view` returns a MISMATCHED BVID (`BV1xx411c7mD`,
        //      which decodes to aid=2 != 455017605) -> MUST NOT overwrite `media.bv_id` or put
        //      `BV1xx411c7mD` into filename!
        //    - Media 2 (`av2`): `/view` returns valid `BV1xx411c7mD`, ALREADY occupied by row 8888
        //      -> MUST succeed cleanly, update `media.title` and `media_page`, and skip `bv_id`!
        add_completed_media(
            &ctx,
            10,
            455_017_605,
            "av455017605",
            "StaleMismatch",
            Some(100),
        )
        .await;
        add_completed_media(&ctx, 10, 8_888, "BV1xx411c7mD", "HolderTwo", Some(100)).await;
        add_completed_media(&ctx, 10, 2, "av2", "StaleCollide", Some(100)).await;

        std::fs::write(out_dir.join("455017605-StaleMismatch.mp4"), b"mismatched").unwrap();
        std::fs::write(out_dir.join("2-StaleCollide.mp4"), b"colliding").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    let body = if path == "/x/web-interface/nav" {
                        r#"{"code":0,"data":{"isLogin":true,"mid":1,"uname":"Alice","wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png","sub_url":"https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png"}}}"#
                    } else if path == "/x/web-interface/wbi/view" {
                        if query.contains("aid=455017605") {
                            r#"{"code":0,"message":"0","data":{"aid":455017605,"bvid":"BV1xx411c7mD","title":"FreshMismatch","owner":{"mid":100,"name":"影视飓风"},"pages":[{"cid":7001,"page":1,"part":"P1"}]}}"#
                        } else {
                            r#"{"code":0,"message":"0","data":{"aid":2,"bvid":"BV1xx411c7mD","title":"FreshCollide","owner":{"mid":100,"name":"影视飓风"},"pages":[{"cid":7002,"page":1,"part":"P1"}]}}"#
                        }
                    } else {
                        r#"{"code":0,"data":{}}"#
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let origin_url = reqwest::Url::parse(&format!("http://{addr}")).unwrap();
        ctx.api_config = BiliClientConfig {
            api_base_url: origin_url.clone(),
            passport_base_url: origin_url,
            min_request_interval: std::time::Duration::ZERO,
            ..Default::default()
        };

        let rep = rename_with_report(
            &ctx,
            RenameOptions {
                targets: vec!["455017605".to_owned(), "2".to_owned()],
                style: Some(FilenameStyle::Readable),
                fetch_missing_meta: true,
                output_dir: Some(out_dir.clone()),
                apply: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(rep.renamed, 2, "report: {rep:?}");
        assert_eq!(rep.failed, 0);

        let m_mis = ctx.db.get_media(455_017_605).await.unwrap();
        assert_eq!(m_mis.title, "FreshMismatch");
        assert_eq!(
            m_mis.bv_id, "av455017605",
            "mismatched remote BVID must be rejected"
        );
        assert!(
            out_dir
                .join("影视飓风 - FreshMismatch [BV1Q541167Qg].mp4")
                .is_file(),
            "filename must use aid_to_bvid(455017605), NOT mismatched BV1xx411c7mD"
        );

        let m_col = ctx.db.get_media(2).await.unwrap();
        assert_eq!(m_col.title, "FreshCollide");
        assert_eq!(
            m_col.bv_id, "av2",
            "conflicting BVID owned by row 8888 must be skipped cleanly"
        );
        assert!(
            out_dir
                .join("影视飓风 - FreshCollide [BV1xx411c7mD].mp4")
                .is_file()
        );
        assert_eq!(ctx.db.pages_for_media(2).await.unwrap().len(), 1);

        server_task.abort();
    }
}
