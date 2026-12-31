use std::{
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context as _, Result, anyhow};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use sanitize_filename::{Options as SanitizeOptions, sanitize_with_options};
use tokio_util::sync::CancellationToken;

use crate::{
    api::{BiliClient, DownloadOptions, DownloadProgress},
    muxer::{MuxRequest, Muxer},
    naming::{FilenameContext, FilenameStyle, build_media_path},
    payload::DashPayload,
    response::{DashData, DashStream, select_best_audio, select_video_stream},
    state::{AudioFormat, VideoClarity, VideoCodec},
    table::head,
};

const BAR_TEMPLATE: &str = "{msg} {spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})";
const SPINNER_TEMPLATE: &str =
    "{msg} {spinner:.green} [{elapsed_precise}] {bytes} ({bytes_per_sec})";
pub const MAX_FILENAME_BYTES: usize = 240;

static STAGING_PART_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Stream-selection and transfer parameters shared by `fav pull` and `fav download`.
#[derive(Debug, Clone)]
pub struct StreamDownloadParams {
    pub sound_only: bool,
    pub audio_format: AudioFormat,
    pub clarity: VideoClarity,
    pub codec: Option<VideoCodec>,
    pub limit_rate: Option<u64>,
    pub try_look: bool,
    /// When `true` (used by untracked `fav download`), staging `.part` filenames include
    /// PID + atomic sequence number to avoid collisions across concurrent processes and are
    /// always removed on drop (success, error, mux failure, or cancellation).
    pub ephemeral_staging: bool,
    pub filename_style: FilenameStyle,
    /// When `true`, refuse to overwrite an already-existing destination file (defaults to `false`).
    pub no_overwrite: bool,
}

impl Default for StreamDownloadParams {
    fn default() -> Self {
        Self {
            sound_only: false,
            audio_format: AudioFormat::Copy,
            clarity: VideoClarity::Best,
            codec: None,
            limit_rate: None,
            try_look: false,
            ephemeral_staging: false,
            filename_style: FilenameStyle::Legacy,
            no_overwrite: false,
        }
    }
}

/// RAII guard that removes ephemeral staging `.part` files on drop (success, error, mux failure,
/// cancellation, or panic unwind) when `ephemeral_staging` is enabled.
struct EphemeralPartGuard {
    paths: Vec<PathBuf>,
}

impl EphemeralPartGuard {
    fn new(ephemeral: bool, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            paths: if ephemeral {
                paths.into_iter().collect()
            } else {
                Vec::new()
            },
        }
    }
}

impl Drop for EphemeralPartGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn build_staging_part_path(
    tmp_dir: &Path,
    aid: i64,
    cid: i64,
    kind: &str,
    stream_id: Option<u32>,
    ephemeral: bool,
) -> PathBuf {
    let base = match stream_id {
        Some(id) => format!("{aid}_{cid}_{kind}_{id}"),
        None => format!("{aid}_{cid}_{kind}"),
    };
    if ephemeral {
        let pid = std::process::id();
        let seq = STAGING_PART_COUNTER.fetch_add(1, Ordering::Relaxed);
        tmp_dir.join(format!("{base}_{pid}_{seq}.part"))
    } else {
        tmp_dir.join(format!("{base}.part"))
    }
}

/// Metadata identifying a single page to download and mux.
#[derive(Debug, Clone)]
pub struct PageTarget<'a> {
    pub aid: i64,
    pub bv_id: &'a str,
    pub up_name: Option<&'a str>,
    pub up_id: Option<i64>,
    pub title: &'a str,
    pub cid: i64,
    pub page: i64,
    pub total_pages: usize,
    pub part: &'a str,
}

impl<'a> PageTarget<'a> {
    pub fn only_one_page(&self) -> bool {
        self.total_pages <= 1 && self.page <= 1
    }

    pub fn filename_context(&self, ext: &'a str) -> FilenameContext<'a> {
        FilenameContext {
            aid: self.aid,
            bv_id: self.bv_id,
            up_name: self.up_name,
            up_id: self.up_id,
            title: self.title,
            cid: Some(self.cid),
            page: self.page,
            total_pages: self.total_pages,
            part: self.part,
            ext,
        }
    }

    pub fn progress_label(&self) -> String {
        if self.only_one_page() {
            self.title.to_string()
        } else if self.part.trim().is_empty() {
            format!("{} (P{})", self.title, self.page)
        } else {
            format!("{} (P{}: {})", self.title, self.page, self.part)
        }
    }
}

/// Result metadata for a successfully downloaded & muxed page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedPageInfo {
    pub file_name: String,
    pub full_path: PathBuf,
    pub file_size: u64,
    pub file_inode: Option<u64>,
}

fn video_codec_hint(stream: &DashStream) -> Option<String> {
    let trimmed = stream.codecs.trim();
    if !trimmed.is_empty() {
        Some(trimmed.to_string())
    } else {
        match stream.codecid {
            7 => Some("avc".to_string()),
            // Bilibili Dolby Vision (`id == 126`) also reports `codecid == 12`; avoid
            // forcing `hvc1` when `codecs` is missing so `dvh1`/`dvhe` tags are preserved.
            12 if stream.id != 126 => Some("hevc".to_string()),
            13 => Some("av1".to_string()),
            _ => None,
        }
    }
}

/// Format the embedded container metadata comment tag used for cross-disk rename reconciliation.
pub fn format_comment_tag(aid: i64, cid: i64) -> String {
    format!("fav:aid={aid};cid={cid}")
}

/// Parse a `fav:aid=<aid>;cid=<cid>` container comment tag.
pub fn parse_comment_tag(raw: &str) -> Option<(i64, i64)> {
    for line in raw.lines() {
        let trimmed = line.trim();
        let Some(pos) = trimmed.find("fav:") else {
            continue;
        };
        let body = trimmed[pos + 4..]
            .split_whitespace()
            .next()
            .unwrap_or_default();
        let mut aid: Option<i64> = None;
        let mut cid: Option<i64> = None;
        for part in body.split(';') {
            if let Some((k, v)) = part.split_once('=') {
                match k.trim() {
                    "aid" => aid = v.trim().parse::<i64>().ok().filter(|&n| n > 0),
                    "cid" => cid = v.trim().parse::<i64>().ok().filter(|&n| n > 0),
                    _ => {}
                }
            }
        }
        if let (Some(a), Some(c)) = (aid, cid) {
            return Some((a, c));
        }
    }
    None
}

/// Extract `(file_size, file_inode)` from an on-disk path (`inode` is `None` on non-Unix).
pub fn file_size_and_inode(path: &Path) -> (Option<i64>, Option<i64>) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (None, None);
    };
    let (size, inode) = metadata_size_and_inode(&meta);
    (
        i64::try_from(size).ok(),
        inode.and_then(|ino| i64::try_from(ino).ok()),
    )
}

pub fn metadata_size_and_inode(meta: &std::fs::Metadata) -> (u64, Option<u64>) {
    let size = meta.len();
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt as _;
        Some(meta.ino())
    };
    #[cfg(not(unix))]
    let inode = None;
    (size, inode)
}

fn push_safe_relative_segments(
    output_dir: &Path,
    segments: impl Iterator<Item = impl AsRef<str>>,
) -> Option<PathBuf> {
    let mut out = output_dir.to_path_buf();
    let mut pushed_any = false;
    for raw_seg in segments {
        let seg = raw_seg.as_ref();
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return None;
        }
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => {
                out.push(seg);
                pushed_any = true;
            }
            _ => return None,
        }
    }
    pushed_any.then_some(out)
}

/// Safely resolve a recorded `local_path` (relative to `output_dir` or absolute), rejecting any
/// parent-directory traversal (`..`) segments.
///
/// On Unix, if `recorded` contains literal `\` characters and the exact native path under
/// `output_dir` exists on disk, that native path is returned without splitting `\`; otherwise
/// legacy Windows `\` separators are split only after verifying no `..` traversal occurs.
pub fn try_resolve_recorded_path(output_dir: &Path, recorded: &str) -> Option<PathBuf> {
    if recorded.is_empty() {
        return None;
    }
    let p = Path::new(recorded);
    if p.is_absolute() {
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        return Some(p.to_path_buf());
    }
    let bytes = recorded.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        if recorded.split(['/', '\\']).any(|seg| seg == "..") {
            return None;
        }
        return Some(p.to_path_buf());
    }

    // On Unix, prefer a literal native filename containing `\` when it actually exists under
    // `output_dir`, without splitting `\` into subdirectories.
    #[cfg(unix)]
    if recorded.contains('\\') {
        let native = push_safe_relative_segments(output_dir, recorded.split('/'))?;
        if std::fs::symlink_metadata(&native).is_ok() {
            return Some(native);
        }
    }

    push_safe_relative_segments(output_dir, recorded.split(['/', '\\']))
}

/// Resolve a recorded `local_path` (relative to `output_dir` or absolute), handling both POSIX `/`
/// and legacy Windows `\` separators while rejecting `..` parent traversal (returns an empty
/// [`PathBuf`] if rejected so callers can never traverse outside `output_dir`).
pub fn resolve_recorded_path(output_dir: &Path, recorded: &str) -> PathBuf {
    try_resolve_recorded_path(output_dir, recorded).unwrap_or_default()
}

/// Predict the dry-run output filename extension given audio extraction settings.
pub fn preview_extension(sound_only: bool, audio_format: AudioFormat) -> &'static str {
    if sound_only {
        audio_format.extension().unwrap_or("m4a")
    } else {
        "mp4"
    }
}

/// Fetch playurl streams for a page using the configured clarity `qn` and `try_look` flag.
pub async fn fetch_page_playurl(
    client: &BiliClient,
    aid: i64,
    cid: i64,
    params: &StreamDownloadParams,
) -> Result<DashData> {
    let payload = DashPayload::new(aid, cid)
        .with_qn(params.clarity.request_qn())
        .with_try_look(params.try_look);
    client.dash_playurl_with(&payload).await
}

/// Resolve the exact final output path that [`download_and_mux_page`] will write for `target`
/// and `dash_data` (returns `None` if `dash_data` has no playable streams).
pub(crate) fn resolve_download_output_path(
    target: &PageTarget<'_>,
    dash_data: &DashData,
    output_dir: &Path,
    params: &StreamDownloadParams,
) -> Option<PathBuf> {
    let ext = if let Some(ref dash) = dash_data.dash {
        if params.sound_only {
            let best_audio = select_best_audio(dash)?;
            params
                .audio_format
                .extension()
                .unwrap_or_else(|| best_audio.preferred_audio_extension())
        } else {
            let best_video = select_video_stream(
                &dash.video,
                params.clarity,
                params.codec.map(|c| c.codecid()),
            );
            let best_audio = select_best_audio(dash);
            if best_video.is_some() {
                "mp4"
            } else {
                best_audio?.preferred_audio_extension()
            }
        }
    } else if !dash_data.durl.is_empty() {
        if params.sound_only {
            params.audio_format.extension().unwrap_or("m4a")
        } else {
            "mp4"
        }
    } else {
        return None;
    };
    let rendered = build_media_path(params.filename_style, &target.filename_context(ext));
    Some(output_dir.join(rendered.rel_path))
}

fn is_empty_regular_file(meta: &std::fs::Metadata) -> bool {
    !meta.file_type().is_symlink() && meta.file_type().is_file() && meta.len() == 0
}

async fn ensure_destination_not_occupied(output_path: &Path) -> Result<()> {
    match tokio::fs::symlink_metadata(output_path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(meta) if is_empty_regular_file(&meta) => Ok(()),
        Ok(_) => Err(anyhow!(
            "Refusing to overwrite existing output file '{}' (pass --force to overwrite)",
            output_path.display()
        )),
        Err(e) => Err(anyhow!(
            "Failed inspecting output destination '{}': {e}",
            output_path.display()
        )),
    }
}

/// Download stream(s) for a single page into `tmp_dir` (never `/tmp`), mux atomically into
/// `output_dir`, embed `fav:aid=...;cid=...` metadata, clean up `.part` files, and return file info.
#[allow(clippy::too_many_arguments)]
pub async fn download_and_mux_page(
    client: &BiliClient,
    muxer: &dyn Muxer,
    target: &PageTarget<'_>,
    dash_data: DashData,
    output_dir: &Path,
    tmp_dir: &Path,
    params: &StreamDownloadParams,
    multi_progress: Option<&MultiProgress>,
    cancel: CancellationToken,
) -> Result<DownloadedPageInfo> {
    let referer = format!("https://www.bilibili.com/video/{}/", target.bv_id);
    let dl_opts = DownloadOptions {
        limit_rate: params.limit_rate,
        referer: Some(referer),
        cancel: Some(cancel),
    };
    let label = target.progress_label();
    let comment_tag = Some(format_comment_tag(target.aid, target.cid));

    if let Some(dash) = dash_data.dash {
        if params.sound_only {
            let best_audio = select_best_audio(&dash).cloned().ok_or_else(|| {
                anyhow!("DASH response contained no audio stream for --sound-only download")
            })?;
            let ext = params
                .audio_format
                .extension()
                .unwrap_or_else(|| best_audio.preferred_audio_extension());
            let rendered = build_media_path(params.filename_style, &target.filename_context(ext));
            let output_path = output_dir.join(&rendered.rel_path);
            if params.no_overwrite {
                ensure_destination_not_occupied(&output_path).await?;
            }
            let a_part = build_staging_part_path(
                tmp_dir,
                target.aid,
                target.cid,
                "a",
                Some(best_audio.id),
                params.ephemeral_staging,
            );
            let _staging_guard =
                EphemeralPartGuard::new(params.ephemeral_staging, [a_part.clone()]);

            let pb = make_progress_bar(multi_progress, &label);
            let pb_c = pb.clone();
            let res = client
                .download_to_part(&best_audio.all_urls(), &a_part, &dl_opts, move |p| {
                    update_single_pb(&pb_c, p);
                })
                .await;
            finish_pb(pb);
            res?;

            muxer
                .mux(MuxRequest {
                    video: None,
                    audio: Some(a_part.clone()),
                    output: output_path.clone(),
                    audio_format: Some(params.audio_format),
                    source_video_codec: None,
                    source_audio_codec: Some(best_audio.codecs.clone()),
                    metadata_comment: comment_tag,
                    no_overwrite: params.no_overwrite,
                })
                .await?;

            let _ = tokio::fs::remove_file(&a_part).await;
            return finalize_page_info(rendered.db_local_path, output_path).await;
        }

        let best_video = select_video_stream(
            &dash.video,
            params.clarity,
            params.codec.map(|c| c.codecid()),
        )
        .cloned();
        let best_audio = select_best_audio(&dash).cloned();

        if best_video.is_none() && best_audio.is_none() {
            return Err(anyhow!(
                "DASH response contained neither video nor audio streams"
            ));
        }

        let ext = if best_video.is_some() {
            "mp4"
        } else {
            best_audio
                .as_ref()
                .map(|a| a.preferred_audio_extension())
                .unwrap_or("m4a")
        };

        let rendered = build_media_path(params.filename_style, &target.filename_context(ext));
        let output_path = output_dir.join(&rendered.rel_path);
        if params.no_overwrite {
            ensure_destination_not_occupied(&output_path).await?;
        }

        let v_part = best_video.as_ref().map(|v| {
            build_staging_part_path(
                tmp_dir,
                target.aid,
                target.cid,
                "v",
                Some(v.id),
                params.ephemeral_staging,
            )
        });
        let a_part = best_audio.as_ref().map(|a| {
            build_staging_part_path(
                tmp_dir,
                target.aid,
                target.cid,
                "a",
                Some(a.id),
                params.ephemeral_staging,
            )
        });
        let _staging_guard = EphemeralPartGuard::new(
            params.ephemeral_staging,
            v_part.iter().chain(a_part.iter()).cloned(),
        );

        let pb = make_progress_bar(multi_progress, &label);

        // Download video and audio streams cleanly; NEVER drop audio if `best_audio` is present.
        match (
            best_video.as_ref(),
            v_part.as_ref(),
            best_audio.as_ref(),
            a_part.as_ref(),
        ) {
            (Some(v), Some(vp), Some(a), Some(ap)) => {
                let v_urls = v.all_urls();
                let a_urls = a.all_urls();
                let pb_v = pb.clone();
                let pb_a = pb.clone();
                let v_total = Arc::new(AtomicU64::new(0));
                let a_total = Arc::new(AtomicU64::new(0));
                let v_done = Arc::new(AtomicU64::new(0));
                let a_done = Arc::new(AtomicU64::new(0));

                let vt1 = v_total.clone();
                let at1 = a_total.clone();
                let vd1 = v_done.clone();
                let ad1 = a_done.clone();
                let v_fut = client.download_to_part(&v_urls, vp, &dl_opts, move |p| {
                    vd1.store(p.downloaded, Ordering::Relaxed);
                    if let Some(t) = p.total {
                        vt1.store(t, Ordering::Relaxed);
                    }
                    update_combined_pb(&pb_v, &vt1, &at1, &vd1, &ad1);
                });

                let vt2 = v_total.clone();
                let at2 = a_total.clone();
                let vd2 = v_done.clone();
                let ad2 = a_done.clone();
                let a_fut = client.download_to_part(&a_urls, ap, &dl_opts, move |p| {
                    ad2.store(p.downloaded, Ordering::Relaxed);
                    if let Some(t) = p.total {
                        at2.store(t, Ordering::Relaxed);
                    }
                    update_combined_pb(&pb_a, &vt2, &at2, &vd2, &ad2);
                });

                let res = tokio::try_join!(v_fut, a_fut);
                finish_pb(pb);
                res?;
            }
            (Some(v), Some(vp), None, None) => {
                let pb_c = pb.clone();
                let res = client
                    .download_to_part(&v.all_urls(), vp, &dl_opts, move |p| {
                        update_single_pb(&pb_c, p);
                    })
                    .await;
                finish_pb(pb);
                res?;
            }
            (None, None, Some(a), Some(ap)) => {
                let pb_c = pb.clone();
                let res = client
                    .download_to_part(&a.all_urls(), ap, &dl_opts, move |p| {
                        update_single_pb(&pb_c, p);
                    })
                    .await;
                finish_pb(pb);
                res?;
            }
            _ => unreachable!("stream and part path options are constructed together"),
        }

        muxer
            .mux(MuxRequest {
                video: v_part.clone(),
                audio: a_part.clone(),
                output: output_path.clone(),
                audio_format: None,
                source_video_codec: best_video.as_ref().and_then(video_codec_hint),
                source_audio_codec: best_audio.as_ref().map(|a| a.codecs.clone()),
                metadata_comment: comment_tag,
                no_overwrite: params.no_overwrite,
            })
            .await?;

        // Clean up staging stream `.part` files only after atomic mux succeeds.
        if let Some(vp) = v_part {
            let _ = tokio::fs::remove_file(vp).await;
        }
        if let Some(ap) = a_part {
            let _ = tokio::fs::remove_file(ap).await;
        }

        return finalize_page_info(rendered.db_local_path, output_path).await;
    }

    // Legacy non-DASH `durl` fallback.
    if let Some(durl) = dash_data.durl.first() {
        let (ext, audio_format) = if params.sound_only {
            (
                params.audio_format.extension().unwrap_or("m4a"),
                Some(params.audio_format),
            )
        } else {
            ("mp4", None)
        };

        let rendered = build_media_path(params.filename_style, &target.filename_context(ext));
        let output_path = output_dir.join(&rendered.rel_path);
        if params.no_overwrite {
            ensure_destination_not_occupied(&output_path).await?;
        }

        let part_path = build_staging_part_path(
            tmp_dir,
            target.aid,
            target.cid,
            "durl",
            None,
            params.ephemeral_staging,
        );
        let _staging_guard = EphemeralPartGuard::new(params.ephemeral_staging, [part_path.clone()]);
        let pb = make_progress_bar(multi_progress, &label);
        let pb_c = pb.clone();
        let res = client
            .download_to_part(&durl.all_urls(), &part_path, &dl_opts, move |p| {
                update_single_pb(&pb_c, p);
            })
            .await;
        finish_pb(pb);
        res?;

        muxer
            .mux(MuxRequest {
                video: Some(part_path.clone()),
                audio: None,
                output: output_path.clone(),
                audio_format,
                source_video_codec: None,
                source_audio_codec: None,
                metadata_comment: comment_tag,
                no_overwrite: params.no_overwrite,
            })
            .await?;
        let _ = tokio::fs::remove_file(part_path).await;
        return finalize_page_info(rendered.db_local_path, output_path).await;
    }

    Err(anyhow!(
        "Playurl response contained neither DASH nor durl streams"
    ))
}

/// Convenience wrapper fetching playurl and downloading/muxing a single page.
#[allow(clippy::too_many_arguments)]
pub async fn download_media_page(
    client: &BiliClient,
    muxer: &dyn Muxer,
    target: &PageTarget<'_>,
    output_dir: &Path,
    tmp_dir: &Path,
    params: &StreamDownloadParams,
    multi_progress: Option<&MultiProgress>,
    cancel: CancellationToken,
) -> Result<DownloadedPageInfo> {
    let dash_data = fetch_page_playurl(client, target.aid, target.cid, params).await?;
    download_and_mux_page(
        client,
        muxer,
        target,
        dash_data,
        output_dir,
        tmp_dir,
        params,
        multi_progress,
        cancel,
    )
    .await
}

async fn finalize_page_info(file_name: String, full_path: PathBuf) -> Result<DownloadedPageInfo> {
    let meta = tokio::fs::metadata(&full_path).await.with_context(|| {
        format!(
            "Muxed output '{}' missing after completion",
            full_path.display()
        )
    })?;
    let (file_size, file_inode) = metadata_size_and_inode(&meta);
    Ok(DownloadedPageInfo {
        file_name,
        full_path,
        file_size,
        file_inode,
    })
}

/// Build a cross-OS-safe filename strictly `<= 240` UTF-8 bytes that NEVER truncates away the
/// media `id`, multi-page `({page})` index, or container `.{ext}` extension.
pub fn build_safe_filename(
    media_id: i64,
    title: &str,
    page: i64,
    part: &str,
    only_one_page: bool,
    ext: &str,
) -> String {
    let sanitize_opts = SanitizeOptions {
        windows: true,
        truncate: false,
        replacement: "_",
    };

    let clean_ext = sanitize_with_options(ext, sanitize_opts.clone())
        .trim_matches(|c| c == '.' || c == ' ')
        .to_string();
    let clean_ext = if clean_ext.is_empty() {
        "mp4".to_string()
    } else {
        clean_ext
    };

    let clean_title = sanitize_component(title, &sanitize_opts);
    let clean_part = sanitize_component(part, &sanitize_opts);

    let prefix = format!("{media_id}-");
    let suffix = format!(".{clean_ext}");

    if only_one_page {
        let fixed_len = prefix.len() + suffix.len();
        let budget = MAX_FILENAME_BYTES.saturating_sub(fixed_len);
        let trunc_title = truncate_utf8_bytes(&clean_title, budget);
        let stem = if trunc_title.is_empty() {
            format!("{media_id}")
        } else {
            format!("{prefix}{trunc_title}")
        };
        let stem = stem.trim_end_matches(['.', ' ']);
        return format!("{stem}{suffix}");
    }

    let page_marker = format!("({page})");
    if clean_part.is_empty() {
        let fixed_len = prefix.len() + page_marker.len() + suffix.len();
        let budget = MAX_FILENAME_BYTES.saturating_sub(fixed_len);
        let trunc_title = truncate_utf8_bytes(&clean_title, budget);
        let stem = format!("{prefix}{trunc_title}{page_marker}");
        let stem = stem.trim_end_matches(['.', ' ']);
        return format!("{stem}{suffix}");
    }

    // Multi-page with part title: preserve `{id}-`, `({page})-`, and `.{ext}`, splitting remaining
    // UTF-8 byte budget proportionally between `title` and `part`.
    let fixed_len = prefix.len() + page_marker.len() + 1 + suffix.len(); // +1 for '-'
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

    let trunc_title = truncate_utf8_bytes(&clean_title, title_budget);
    let trunc_part = truncate_utf8_bytes(&clean_part, part_budget);
    let stem = if trunc_part.is_empty() {
        format!("{prefix}{trunc_title}{page_marker}")
    } else {
        format!("{prefix}{trunc_title}{page_marker}-{trunc_part}")
    };
    let stem = stem.trim_end_matches(['.', ' ']);
    format!("{stem}{suffix}")
}

fn sanitize_component(raw: &str, opts: &SanitizeOptions<'_>) -> String {
    let cleaned = sanitize_with_options(raw.trim(), opts.clone());
    cleaned.trim().trim_end_matches(['.', ' ']).to_string()
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end_matches(['.', ' '])
}

pub fn make_progress_bar(
    multi_progress: Option<&MultiProgress>,
    label: &str,
) -> Option<ProgressBar> {
    let mp = multi_progress?;
    let pb = mp.add(ProgressBar::new_spinner());
    pb.set_message(head(label, 24));
    if let Ok(style) = ProgressStyle::with_template(SPINNER_TEMPLATE) {
        pb.set_style(style);
    }
    Some(pb)
}

pub fn update_single_pb(pb: &Option<ProgressBar>, p: DownloadProgress) {
    let Some(pb) = pb else {
        return;
    };
    if let Some(total) = p.total
        && pb.length() != Some(total)
    {
        pb.set_length(total);
        if let Ok(style) = ProgressStyle::with_template(BAR_TEMPLATE) {
            pb.set_style(style.progress_chars("#>-"));
        }
    }
    pb.set_position(p.downloaded);
}

pub fn update_combined_pb(
    pb: &Option<ProgressBar>,
    v_total: &AtomicU64,
    a_total: &AtomicU64,
    v_done: &AtomicU64,
    a_done: &AtomicU64,
) {
    let Some(pb) = pb else {
        return;
    };
    let vt = v_total.load(Ordering::Relaxed);
    let at = a_total.load(Ordering::Relaxed);
    if vt > 0 && at > 0 {
        let total = vt + at;
        if pb.length() != Some(total) {
            pb.set_length(total);
            if let Ok(style) = ProgressStyle::with_template(BAR_TEMPLATE) {
                pb.set_style(style.progress_chars("#>-"));
            }
        }
    }
    let pos = v_done.load(Ordering::Relaxed) + a_done.load(Ordering::Relaxed);
    pb.set_position(pos);
}

pub fn finish_pb(pb: Option<ProgressBar>) {
    if let Some(pb) = pb {
        pb.finish_and_clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_tag_format_and_parse_roundtrip() {
        let tag = format_comment_tag(170_001, 279_786);
        assert_eq!(tag, "fav:aid=170001;cid=279786");
        assert_eq!(parse_comment_tag(&tag), Some((170_001, 279_786)));
        assert_eq!(
            parse_comment_tag("user note\nfav:aid=42;cid=99 extra"),
            Some((42, 99))
        );
        assert_eq!(parse_comment_tag("fav:cid=99;aid=42"), Some((42, 99)));
        assert_eq!(parse_comment_tag(""), None);
        assert_eq!(parse_comment_tag("unrelated comment"), None);
        assert_eq!(parse_comment_tag("fav:aid=0;cid=99"), None);
        assert_eq!(parse_comment_tag("fav:aid=abc;cid=99"), None);
        assert_eq!(parse_comment_tag("fav:aid=42"), None);
    }

    #[test]
    fn file_size_and_inode_reads_existing_and_handles_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("sample.mp4");
        std::fs::write(&file, b"hello world").unwrap();

        let (size, inode) = file_size_and_inode(&file);
        assert_eq!(size, Some(11));
        #[cfg(unix)]
        assert!(inode.is_some_and(|i| i > 0));
        #[cfg(not(unix))]
        assert_eq!(inode, None);

        assert_eq!(
            file_size_and_inode(&tmp.path().join("missing.mp4")),
            (None, None)
        );
    }

    #[test]
    fn long_cjk_multipage_filenames_stay_under_240_bytes_and_never_collide() {
        let long_title = "这是一个非常非常长的中文视频标题用来测试文件名字节长度截断以及多P视频分集编号绝对不会被截断导致互相覆盖的情况".repeat(3);
        let long_part = "分集名称也非常长包含各种说明文字和课程章节信息".repeat(4);

        let p1 = build_safe_filename(123456789, &long_title, 1, &long_part, false, "mp4");
        let p2 = build_safe_filename(123456789, &long_title, 2, &long_part, false, "mp4");

        assert!(
            p1.len() <= MAX_FILENAME_BYTES,
            "p1 byte len {} > {MAX_FILENAME_BYTES}: {p1}",
            p1.len()
        );
        assert!(
            p2.len() <= MAX_FILENAME_BYTES,
            "p2 byte len {} > {MAX_FILENAME_BYTES}: {p2}",
            p2.len()
        );
        assert!(p1.starts_with("123456789-"));
        assert!(p1.contains("(1)"));
        assert!(p2.contains("(2)"));
        assert!(p1.ends_with(".mp4"));
        assert!(p2.ends_with(".mp4"));
        assert_ne!(
            p1, p2,
            "different pages must never collide after truncation"
        );
    }

    #[test]
    fn windows_unsafe_chars_and_trailing_dots_are_sanitized_on_all_platforms() {
        let name = build_safe_filename(42, "A/B:C*D?\"<E>|... ", 1, "", true, "m4a");
        assert!(!name.contains('/'));
        assert!(!name.contains(':'));
        assert!(!name.contains('*'));
        assert!(!name.contains('?'));
        assert!(!name.contains('<'));
        assert!(!name.contains('>'));
        assert!(!name.contains('|'));
        assert!(name.ends_with(".m4a"));
        assert!(!name.ends_with("..m4a"));
        assert!(name.len() <= MAX_FILENAME_BYTES);
    }

    #[test]
    fn ephemeral_staging_paths_are_distinct_and_resumable_paths_are_deterministic() {
        let dir = Path::new("/tmp/stage");
        let pid = std::process::id();

        // Deterministic paths (`ephemeral = false`, used by `fav pull`) stay stable across calls.
        assert_eq!(
            build_staging_part_path(dir, 100, 200, "v", Some(80), false),
            dir.join("100_200_v_80.part")
        );
        assert_eq!(
            build_staging_part_path(dir, 100, 200, "v", Some(80), false),
            dir.join("100_200_v_80.part")
        );
        assert_eq!(
            build_staging_part_path(dir, 100, 200, "a", Some(30280), false),
            dir.join("100_200_a_30280.part")
        );
        assert_eq!(
            build_staging_part_path(dir, 100, 200, "durl", None, false),
            dir.join("100_200_durl.part")
        );

        // Ephemeral paths (`ephemeral = true`, used by `fav download`) include PID + unique seq.
        let p1 = build_staging_part_path(dir, 100, 200, "v", Some(80), true);
        let p2 = build_staging_part_path(dir, 100, 200, "v", Some(80), true);
        let p3 = build_staging_part_path(dir, 100, 200, "a", Some(30280), true);
        let p4 = build_staging_part_path(dir, 100, 200, "durl", None, true);
        assert_ne!(p1, p2);
        assert!(
            p1.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("100_200_v_80_{pid}_"))
        );
        assert!(p2.file_name().unwrap().to_string_lossy().ends_with(".part"));
        assert!(
            p3.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("100_200_a_30280_{pid}_"))
        );
        assert!(
            p4.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&format!("100_200_durl_{pid}_"))
        );

        // Concurrent threads generating paths for the same (aid, cid, stream) never collide.
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    (0..32)
                        .map(|_| {
                            build_staging_part_path(
                                Path::new("/tmp/stage"),
                                42,
                                99,
                                "v",
                                Some(80),
                                true,
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut all_paths = std::collections::HashSet::new();
        for h in handles {
            for p in h.join().unwrap() {
                assert!(all_paths.insert(p), "ephemeral staging path collided");
            }
        }
        assert_eq!(all_paths.len(), 8 * 32);
    }

    #[test]
    fn ephemeral_part_guard_removes_only_when_ephemeral() {
        let tmp = tempfile::tempdir().unwrap();
        let ephem_v = tmp.path().join("1_2_v_80_123_0.part");
        let ephem_a = tmp.path().join("1_2_a_30280_123_1.part");
        let resumable = tmp.path().join("1_2_v_80.part");
        std::fs::write(&ephem_v, b"v").unwrap();
        std::fs::write(&ephem_a, b"a").unwrap();
        std::fs::write(&resumable, b"r").unwrap();

        {
            let _g1 = EphemeralPartGuard::new(true, [ephem_v.clone(), ephem_a.clone()]);
            let _g2 = EphemeralPartGuard::new(false, [resumable.clone()]);
        }

        assert!(!ephem_v.exists(), "ephemeral video .part must be deleted");
        assert!(!ephem_a.exists(), "ephemeral audio .part must be deleted");
        assert!(
            resumable.exists(),
            "non-ephemeral .part must be preserved for fav pull resume"
        );
    }

    #[test]
    fn video_codec_hint_prefers_codecs_and_falls_back_to_codecid() {
        let mk = |id: u32, codecs: &str, codecid: u32| DashStream {
            id,
            base_url: url::Url::parse("https://cdn.example/v.m4s").unwrap(),
            backup_url: vec![],
            mime_type: "video/mp4".to_string(),
            codecs: codecs.to_string(),
            bandwidth: 1_000_000,
            width: 1920,
            height: 1080,
            codecid,
        };

        assert_eq!(
            video_codec_hint(&mk(80, "hev1.1.6.L120.90", 12)).as_deref(),
            Some("hev1.1.6.L120.90")
        );
        assert_eq!(video_codec_hint(&mk(80, "", 12)).as_deref(), Some("hevc"));
        assert_eq!(
            video_codec_hint(&mk(126, "dvh1.05.06", 12)).as_deref(),
            Some("dvh1.05.06")
        );
        // Dolby Vision (`id == 126`) with empty `codecs` must not fall back to `hevc`.
        assert_eq!(video_codec_hint(&mk(126, "", 12)), None);
        assert_eq!(video_codec_hint(&mk(126, "  ", 12)), None);
        assert_eq!(video_codec_hint(&mk(80, "", 7)).as_deref(), Some("avc"));
        assert_eq!(video_codec_hint(&mk(80, "", 13)).as_deref(), Some("av1"));
        assert_eq!(video_codec_hint(&mk(80, "  ", 99)), None);
    }

    #[tokio::test]
    async fn download_and_mux_page_wires_source_video_codec_to_muxer() {
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpListener,
        };

        use crate::{
            api::BiliClientConfig,
            muxer::test_support::MockMuxer,
            response::{Dash, Durl},
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let payload = b"fake-stream-bytes";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(payload).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let tmp_dir = tmp.path().join("stage");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let client = BiliClient::with_config("", BiliClientConfig::default()).unwrap();
        let muxer = MockMuxer::succeeding();
        let target = PageTarget {
            aid: 42,
            bv_id: "BV1xx411c7mD",
            up_name: Some("Tester"),
            up_id: Some(7),
            title: "Codec Wiring Test",
            cid: 1001,
            page: 1,
            total_pages: 1,
            part: "",
        };
        let mk_stream = |id: u32, path: &str, mime: &str, codecs: &str, codecid: u32| DashStream {
            id,
            base_url: url::Url::parse(&format!("http://{addr}{path}")).unwrap(),
            backup_url: vec![],
            mime_type: mime.to_string(),
            codecs: codecs.to_string(),
            bandwidth: 1_000_000,
            width: 1920,
            height: 1080,
            codecid,
        };
        let audio = mk_stream(30280, "/a.m4s", "audio/mp4", "mp4a.40.2", 0);

        let default_params = StreamDownloadParams {
            ephemeral_staging: true,
            ..Default::default()
        };

        // 1. DASH HEVC with explicit codecs string.
        download_and_mux_page(
            &client,
            &muxer,
            &target,
            DashData {
                quality: 80,
                dash: Some(Dash {
                    video: vec![mk_stream(
                        80,
                        "/v1.m4s",
                        "video/mp4",
                        "hev1.1.6.L120.90",
                        12,
                    )],
                    audio: vec![audio.clone()],
                    ..Default::default()
                }),
                durl: vec![],
                accept_quality: vec![],
                accept_description: vec![],
            },
            &out_dir,
            &tmp_dir,
            &default_params,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // 2. DASH HEVC with empty codecs falls back via codecid == 12.
        download_and_mux_page(
            &client,
            &muxer,
            &target,
            DashData {
                quality: 80,
                dash: Some(Dash {
                    video: vec![mk_stream(80, "/v2.m4s", "video/mp4", "", 12)],
                    audio: vec![audio.clone()],
                    ..Default::default()
                }),
                durl: vec![],
                accept_quality: vec![],
                accept_description: vec![],
            },
            &out_dir,
            &tmp_dir,
            &default_params,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // 3. DASH Dolby Vision (id == 126) with empty codecs does NOT fall back to "hevc".
        download_and_mux_page(
            &client,
            &muxer,
            &target,
            DashData {
                quality: 126,
                dash: Some(Dash {
                    video: vec![mk_stream(126, "/v3.m4s", "video/mp4", "", 12)],
                    audio: vec![audio.clone()],
                    ..Default::default()
                }),
                durl: vec![],
                accept_quality: vec![],
                accept_description: vec![],
            },
            &out_dir,
            &tmp_dir,
            &default_params,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // 4. DASH --sound-only omits video and source_video_codec.
        let sound_only_params = StreamDownloadParams {
            sound_only: true,
            ephemeral_staging: true,
            ..Default::default()
        };
        download_and_mux_page(
            &client,
            &muxer,
            &target,
            DashData {
                quality: 80,
                dash: Some(Dash {
                    video: vec![mk_stream(
                        80,
                        "/v4.m4s",
                        "video/mp4",
                        "hev1.1.6.L120.90",
                        12,
                    )],
                    audio: vec![audio],
                    ..Default::default()
                }),
                durl: vec![],
                accept_quality: vec![],
                accept_description: vec![],
            },
            &out_dir,
            &tmp_dir,
            &sound_only_params,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // 5. Legacy durl fallback leaves source_video_codec as None.
        download_and_mux_page(
            &client,
            &muxer,
            &target,
            DashData {
                quality: 80,
                dash: None,
                durl: vec![Durl {
                    url: url::Url::parse(&format!("http://{addr}/durl.mp4")).unwrap(),
                    backup_url: vec![],
                    size: 17,
                }],
                accept_quality: vec![],
                accept_description: vec![],
            },
            &out_dir,
            &tmp_dir,
            &default_params,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        server.abort();

        let reqs = muxer.requests();
        assert_eq!(reqs.len(), 5);
        assert_eq!(
            reqs[0].source_video_codec.as_deref(),
            Some("hev1.1.6.L120.90")
        );
        assert_eq!(reqs[0].source_audio_codec.as_deref(), Some("mp4a.40.2"));
        assert_eq!(reqs[1].source_video_codec.as_deref(), Some("hevc"));
        assert_eq!(reqs[2].source_video_codec, None);
        assert_eq!(reqs[3].video, None);
        assert_eq!(reqs[3].source_video_codec, None);
        assert_eq!(reqs[4].source_video_codec, None);
    }

    #[test]
    fn dash_prefixed_titles_produce_safe_filenames_without_leading_dash() {
        for (title, part, only_one) in [
            ("-50℃极限挑战", "", true),
            ("---", "-P1", false),
            ("-P1", "-part", false),
        ] {
            let name = build_safe_filename(42, title, 1, part, only_one, "mp4");
            assert!(name.starts_with("42-"), "name: {name}");
            assert!(
                !name.starts_with('-'),
                "name must not start with '-': {name}"
            );
            assert!(name.ends_with(".mp4"), "name: {name}");
            assert!(name.len() <= MAX_FILENAME_BYTES, "name too long: {name}");
            if !only_one {
                assert!(name.contains("(1)"), "missing page marker: {name}");
            }
        }
    }

    #[test]
    fn resolve_recorded_path_handles_posix_and_windows_separators() {
        let base = Path::new("/archive/videos");
        assert_eq!(
            resolve_recorded_path(base, "UP主/clip [BV17x411w7KC].mp4"),
            base.join("UP主").join("clip [BV17x411w7KC].mp4")
        );
        assert_eq!(
            resolve_recorded_path(base, r"UP主\nested\clip [BV17x411w7KC].mp4"),
            base.join("UP主")
                .join("nested")
                .join("clip [BV17x411w7KC].mp4")
        );
        assert_eq!(
            resolve_recorded_path(base, "/abs/path/video.mp4"),
            PathBuf::from("/abs/path/video.mp4")
        );

        // Parent traversal segments MUST be rejected (both `/` and `\` forms).
        assert_eq!(try_resolve_recorded_path(base, "../outside.mp4"), None);
        assert_eq!(try_resolve_recorded_path(base, "x/../../outside.mp4"), None);
        assert_eq!(
            try_resolve_recorded_path(base, r"x\..\..\sibling\Demo [BV17x411w7KC].mp4"),
            None
        );
        assert_eq!(
            resolve_recorded_path(base, "../outside.mp4"),
            PathBuf::new()
        );

        // On Unix, an existing file whose literal basename contains `\` (even with `\..\`)
        // resolves directly to the native file inside `output_dir` without splitting `\`.
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let out_dir = tmp.path().join("out");
            let sibling_dir = tmp.path().join("sibling");
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::create_dir_all(&sibling_dir).unwrap();

            let tricky_name = r"x\..\..\sibling\Demo [BV17x411w7KC].mp4";
            let native_file = out_dir.join(tricky_name);
            let external_file = sibling_dir.join("Demo [BV17x411w7KC].mp4");
            std::fs::write(&native_file, b"inside").unwrap();
            std::fs::write(&external_file, b"outside").unwrap();

            assert_eq!(
                try_resolve_recorded_path(&out_dir, tricky_name),
                Some(native_file.clone())
            );
            // Once the literal native file is gone, it MUST NOT traverse to `external_file`!
            std::fs::remove_file(&native_file).unwrap();
            assert_eq!(try_resolve_recorded_path(&out_dir, tricky_name), None);
        }
    }

    #[tokio::test]
    async fn download_and_mux_page_applies_readable_and_by_up_filename_styles() {
        use tokio::{
            io::{AsyncReadExt as _, AsyncWriteExt as _},
            net::TcpListener,
        };

        use crate::{api::BiliClientConfig, muxer::test_support::MockMuxer, response::Dash};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = stream.read(&mut buf).await;
                    let payload = b"fake-stream-bytes";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.write_all(payload).await;
                    let _ = stream.flush().await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let out_dir = tmp.path().join("out");
        let tmp_dir = tmp.path().join("stage");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::create_dir_all(&tmp_dir).unwrap();

        let client = BiliClient::with_config("", BiliClientConfig::default()).unwrap();
        let muxer = MockMuxer::succeeding();
        let target = PageTarget {
            aid: 170_001,
            bv_id: "BV17x411w7KC",
            up_name: Some("影视飓风"),
            up_id: Some(946_974),
            title: "摄影教程",
            cid: 279_786,
            page: 2,
            total_pages: 12,
            part: "构图基础",
        };
        let mk_dash = || DashData {
            quality: 80,
            dash: Some(Dash {
                video: vec![DashStream {
                    id: 80,
                    base_url: url::Url::parse(&format!("http://{addr}/v.m4s")).unwrap(),
                    backup_url: vec![],
                    mime_type: "video/mp4".to_owned(),
                    codecs: "avc1.640028".to_owned(),
                    bandwidth: 1_000_000,
                    width: 1920,
                    height: 1080,
                    codecid: 7,
                }],
                audio: vec![DashStream {
                    id: 30280,
                    base_url: url::Url::parse(&format!("http://{addr}/a.m4s")).unwrap(),
                    backup_url: vec![],
                    mime_type: "audio/mp4".to_owned(),
                    codecs: "mp4a.40.2".to_owned(),
                    bandwidth: 192_000,
                    width: 0,
                    height: 0,
                    codecid: 0,
                }],
                ..Default::default()
            }),
            durl: vec![],
            accept_quality: vec![],
            accept_description: vec![],
        };

        let readable_info = download_and_mux_page(
            &client,
            &muxer,
            &target,
            mk_dash(),
            &out_dir,
            &tmp_dir,
            &StreamDownloadParams {
                ephemeral_staging: true,
                filename_style: FilenameStyle::Readable,
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            readable_info.file_name,
            "影视飓风 - 摄影教程 - P02 构图基础 [BV17x411w7KC].mp4"
        );
        assert!(readable_info.full_path.is_file());

        let by_up_info = download_and_mux_page(
            &client,
            &muxer,
            &target,
            mk_dash(),
            &out_dir,
            &tmp_dir,
            &StreamDownloadParams {
                ephemeral_staging: true,
                filename_style: FilenameStyle::ByUp,
                ..Default::default()
            },
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            by_up_info.file_name,
            "影视飓风/摄影教程 - P02 构图基础 [BV17x411w7KC].mp4"
        );
        assert_eq!(
            by_up_info.full_path,
            out_dir
                .join("影视飓风")
                .join("摄影教程 - P02 构图基础 [BV17x411w7KC].mp4")
        );
        assert!(by_up_info.full_path.is_file());

        server.abort();
    }
}
