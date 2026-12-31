use std::{
    borrow::Cow,
    ffi::OsString,
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    process::{Child, Command},
};
use tracing::debug;

use crate::state::AudioFormat;

const MAX_STDERR_BYTES: usize = 8 * 1024;
const MAX_PROBE_STDOUT_BYTES: usize = 4 * 1024;
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

static PART_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MuxRequest {
    pub video: Option<PathBuf>,
    pub audio: Option<PathBuf>,
    pub output: PathBuf,
    pub audio_format: Option<AudioFormat>,
    pub source_video_codec: Option<String>,
    pub source_audio_codec: Option<String>,
    pub metadata_comment: Option<String>,
    /// When `true`, refuse to overwrite an already-existing file at `output` (publishing
    /// atomically without replacement and cleaning up the `.part` file on collision).
    pub no_overwrite: bool,
}

pub trait Muxer: Send + Sync {
    fn mux<'a>(&'a self, req: MuxRequest) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

    fn probe<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

    fn read_comment_tag<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>>;
}

/// RAII guard that removes a staging `.part` file unless explicitly disarmed after atomic rename.
struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// RAII guard that kills and best-effort reaps a spawned child process on error, cancellation, or
/// panic unwind. Always declare this AFTER `PartFileGuard` so the child exits (releasing file
/// handles on Windows) before `PartFileGuard` deletes the `.part` file.
struct ChildKillGuard {
    child: Option<Child>,
}

impl ChildKillGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let child = self
            .child
            .as_mut()
            .expect("ChildKillGuard::wait called more than once");
        let status = child.wait().await?;
        self.child = None;
        Ok(status)
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.start_kill();
            // Best-effort synchronous reap so file handles are closed before PartFileGuard runs.
            for _ in 0..20 {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct FfmpegMuxer {
    ffmpeg_path: PathBuf,
    probe_timeout: Duration,
}

impl Default for FfmpegMuxer {
    fn default() -> Self {
        Self::new(None)
    }
}

impl FfmpegMuxer {
    pub fn new(ffmpeg_path: Option<PathBuf>) -> Self {
        Self {
            ffmpeg_path: ffmpeg_path.unwrap_or_else(|| PathBuf::from("ffmpeg")),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
        }
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    pub fn ffmpeg_path(&self) -> &Path {
        &self.ffmpeg_path
    }

    fn ffprobe_path(&self) -> PathBuf {
        let exe_name = if cfg!(windows) {
            "ffprobe.exe"
        } else {
            "ffprobe"
        };
        if let Some(parent) = self.ffmpeg_path.parent()
            && !parent.as_os_str().is_empty()
        {
            let sibling = parent.join(exe_name);
            if sibling.exists() {
                return sibling;
            }
        }
        PathBuf::from(exe_name)
    }

    async fn run_mux(&self, req: MuxRequest) -> Result<()> {
        if req.video.is_none() && req.audio.is_none() {
            return Err(anyhow!(
                "MuxRequest must contain at least one video or audio input"
            ));
        }

        if let Some(parent) = req.output.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await.with_context(|| {
                format!(
                    "Failed to create output directory '{}'",
                    parent.to_string_lossy()
                )
            })?;
        }

        if req.no_overwrite {
            ensure_output_absent(&req.output).await?;
        }

        let part_path = make_part_path(&req.output);
        // Declared first so it drops AFTER `child_guard` kills/reaps ffmpeg.
        let mut part_guard = PartFileGuard::new(part_path.clone());

        let mut cmd = Command::new(&self.ffmpeg_path);
        cmd.args(build_mux_args(&req, &part_path));
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!(
                    "ffmpeg not found on PATH (tried '{}'): install ffmpeg or set `ffmpeg_path`",
                    self.ffmpeg_path.display()
                )
            } else {
                anyhow!(
                    "Failed to spawn ffmpeg '{}': {e}",
                    self.ffmpeg_path.display()
                )
            }
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut child_guard = ChildKillGuard::new(child);

        let stdout_fut = async move {
            match stdout {
                Some(r) => drain_bounded(r, 0).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let stderr_fut = async move {
            match stderr {
                Some(r) => drain_bounded(r, MAX_STDERR_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };

        let (status, _, (stderr_bytes, _)) =
            tokio::try_join!(child_guard.wait(), stdout_fut, stderr_fut)
                .context("Error while running ffmpeg subprocess")?;

        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        if !stderr_text.trim().is_empty() {
            debug!(
                output = %req.output.display(),
                stderr = %stderr_text.trim(),
                "ffmpeg stderr output"
            );
        }

        if !status.success() {
            let code_desc = status
                .code()
                .map(|c| format!("code {c}"))
                .unwrap_or_else(|| "signal".to_string());
            let excerpt = stderr_excerpt(&stderr_text);
            return Err(anyhow!(
                "ffmpeg mux failed ({code_desc}) for '{}': {excerpt}",
                req.output.display()
            ));
        }

        if req.no_overwrite {
            publish_mux_output_no_overwrite(&part_path, &req.output).await?;
        } else {
            tokio::fs::rename(&part_path, &req.output)
                .await
                .with_context(|| {
                    format!(
                        "Failed to atomically move muxed output '{}' -> '{}'",
                        part_path.display(),
                        req.output.display()
                    )
                })?;
        }
        part_guard.disarm();
        Ok(())
    }

    async fn run_probe(&self) -> Result<String> {
        let mut cmd = Command::new(&self.ffmpeg_path);
        cmd.args(["-hide_banner", "-version"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow!(
                    "ffmpeg not found on PATH (tried '{}'): install ffmpeg or set `ffmpeg_path`",
                    self.ffmpeg_path.display()
                )
            } else {
                anyhow!(
                    "Failed to spawn ffmpeg '{}': {e}",
                    self.ffmpeg_path.display()
                )
            }
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut child_guard = ChildKillGuard::new(child);

        let probe_fut = async {
            let stdout_fut = async move {
                match stdout {
                    Some(r) => drain_bounded(r, MAX_PROBE_STDOUT_BYTES).await,
                    None => Ok((Vec::new(), false)),
                }
            };
            let stderr_fut = async move {
                match stderr {
                    Some(r) => drain_bounded(r, MAX_STDERR_BYTES).await,
                    None => Ok((Vec::new(), false)),
                }
            };
            tokio::try_join!(child_guard.wait(), stdout_fut, stderr_fut)
        };

        let (status, (stdout_bytes, _), (stderr_bytes, _)) =
            tokio::time::timeout(self.probe_timeout, probe_fut)
                .await
                .map_err(|_| {
                    anyhow!(
                        "Timed out waiting for '{}' -version after {:?}",
                        self.ffmpeg_path.display(),
                        self.probe_timeout
                    )
                })?
                .context("Failed while probing ffmpeg version")?;

        let stdout_text = String::from_utf8_lossy(&stdout_bytes);
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        if !status.success() {
            return Err(anyhow!(
                "ffmpeg -version exited with {}: {}",
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                stderr_excerpt(&stderr_text)
            ));
        }

        let first_line = stdout_text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("ffmpeg (unknown version)");
        Ok(first_line.to_string())
    }

    async fn run_read_comment_tag(&self, path: &Path) -> Result<Option<String>> {
        let mut fast_fallback: Option<String> = None;
        if is_mp4_or_m4a(path) {
            let owned = path.to_path_buf();
            if let Ok(Some(tag)) =
                tokio::task::spawn_blocking(move || read_mp4_comment_tag_fast(&owned)).await
            {
                if crate::downloader::parse_comment_tag(&tag).is_some() {
                    return Ok(Some(tag));
                }
                fast_fallback = Some(tag);
            }
        }
        let ffprobe = self.ffprobe_path();
        match run_read_comment_tag_with_bin(&ffprobe, path, self.probe_timeout).await? {
            Some(tag) => Ok(Some(tag)),
            None => Ok(fast_fallback),
        }
    }
}

const MAX_MP4_BOX_DEPTH: usize = 8;
const MAX_MP4_COMMENT_BYTES: usize = 4 * 1024;
const MAX_MP4_BOXES_VISITED: usize = 512;

fn is_mp4_or_m4a(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "m4a"))
}

fn select_comment_line(text: &str) -> Option<String> {
    let mut first_non_empty: Option<&str> = None;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if crate::downloader::parse_comment_tag(line).is_some() {
            return Some(line.to_string());
        }
        if first_non_empty.is_none() {
            first_non_empty = Some(line);
        }
    }
    first_non_empty.map(str::to_string)
}

/// Select a comment line from bounded `ffprobe` stdout. When `truncated` is `true`, discard the
/// potentially incomplete trailing line (everything after the last `\n`, or the entire buffer if
/// no newline was captured) so a mid-tag truncation (`cid=1307` -> `cid=13`) can never parse as a
/// different CID.
fn select_comment_line_bounded(stdout_bytes: &[u8], truncated: bool) -> Option<String> {
    let complete_bytes = if truncated {
        let last_nl = stdout_bytes.iter().rposition(|&b| b == b'\n')?;
        &stdout_bytes[..last_nl]
    } else {
        stdout_bytes
    };
    let stdout_text = String::from_utf8_lossy(complete_bytes);
    select_comment_line(&stdout_text)
}

/// Pure-Rust bounded ISO-BMFF box reader extracting `moov -> udta -> meta(4B flags) -> ilst -> ©cmt -> data(8B hdr)`
/// from `.mp4`/`.m4a` files in ~0.1ms without spawning `ffprobe`.
/// Returns `None` on missing tag, oversized comment (> 4 KiB), or corrupt/truncated boxes so callers
/// can safely fall back to `ffprobe`.
fn read_mp4_comment_tag_fast(path: &Path) -> Option<String> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    fn read_box_header(
        file: &mut std::fs::File,
        pos: u64,
        limit: u64,
    ) -> Option<(u64, u64, [u8; 4])> {
        let remaining = limit.checked_sub(pos)?;
        if remaining < 8 {
            return None;
        }
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 8];
        file.read_exact(&mut hdr).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        match size32 {
            0 => Some((8, limit, kind)),
            1 => {
                if remaining < 16 {
                    return None;
                }
                let mut ext = [0u8; 8];
                file.read_exact(&mut ext).ok()?;
                let size64 = u64::from_be_bytes(ext);
                if size64 < 16 {
                    return None;
                }
                let box_end = pos.checked_add(size64)?;
                if box_end > limit {
                    return None;
                }
                Some((16, box_end, kind))
            }
            2..=7 => None,
            n => {
                let box_end = pos.checked_add(u64::from(n))?;
                if box_end > limit {
                    return None;
                }
                Some((8, box_end, kind))
            }
        }
    }

    const TARGET_PATH: [([u8; 4], u64); 5] = [
        (*b"moov", 0),
        (*b"udta", 0),
        (*b"meta", 4), // ISO-BMFF FullBox: 4-byte version + flags
        (*b"ilst", 0),
        ([0xA9, b'c', b'm', b't'], 0),
    ];

    fn scan_container(
        file: &mut std::fs::File,
        start: u64,
        end: u64,
        step: usize,
        depth: usize,
        visited: &mut usize,
        fallback: &mut Option<String>,
    ) -> Option<String> {
        if depth >= MAX_MP4_BOX_DEPTH {
            return None;
        }
        let mut pos = start;
        while pos < end {
            if *visited >= MAX_MP4_BOXES_VISITED {
                return None;
            }
            *visited += 1;
            let Some((hdr_len, box_end, kind)) = read_box_header(file, pos, end) else {
                break;
            };
            if box_end <= pos {
                break;
            }
            let body_start = pos.checked_add(hdr_len)?;

            if step < TARGET_PATH.len() {
                let (want_kind, skip_bytes) = TARGET_PATH[step];
                if kind == want_kind
                    && let Some(child_start) = body_start.checked_add(skip_bytes)
                    && child_start <= box_end
                    && let Some(found) = scan_container(
                        file,
                        child_start,
                        box_end,
                        step + 1,
                        depth + 1,
                        visited,
                        fallback,
                    )
                {
                    return Some(found);
                }
            } else if kind == *b"data" {
                // MP4 ilst `data` atom has an 8-byte header (4-byte type indicator + 4-byte locale).
                if let Some(text_start) = body_start.checked_add(8)
                    && text_start < box_end
                {
                    let text_len = box_end - text_start;
                    if text_len <= MAX_MP4_COMMENT_BYTES as u64
                        && file.seek(SeekFrom::Start(text_start)).is_ok()
                    {
                        let mut buf = vec![0u8; text_len as usize];
                        if file.read_exact(&mut buf).is_ok()
                            && let Ok(text) = std::str::from_utf8(&buf)
                            && let Some(selected) = select_comment_line(text)
                        {
                            if crate::downloader::parse_comment_tag(&selected).is_some() {
                                return Some(selected);
                            }
                            if fallback.is_none() {
                                *fallback = Some(selected);
                            }
                        }
                    }
                }
            }
            pos = box_end;
        }
        None
    }

    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    if file_len < 8 {
        return None;
    }
    let mut visited = 0usize;
    let mut fallback = None;
    scan_container(&mut file, 0, file_len, 0, 0, &mut visited, &mut fallback).or(fallback)
}

async fn run_read_comment_tag_with_bin(
    ffprobe_bin: &Path,
    path: &Path,
    timeout: Duration,
) -> Result<Option<String>> {
    let mut cmd = Command::new(ffprobe_bin);
    cmd.args(build_ffprobe_args(path))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            debug!(
                ffprobe = %ffprobe_bin.display(),
                path = %path.display(),
                error = %e,
                "ffprobe unavailable for comment tag inspection; skipping"
            );
            return Ok(None);
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let mut child_guard = ChildKillGuard::new(child);

    let probe_fut = async {
        let stdout_fut = async move {
            match stdout {
                Some(r) => drain_bounded(r, MAX_PROBE_STDOUT_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        let stderr_fut = async move {
            match stderr {
                Some(r) => drain_bounded(r, MAX_STDERR_BYTES).await,
                None => Ok((Vec::new(), false)),
            }
        };
        tokio::try_join!(child_guard.wait(), stdout_fut, stderr_fut)
    };

    let Ok(Ok((status, (stdout_bytes, stdout_truncated), _stderr_bytes))) =
        tokio::time::timeout(timeout, probe_fut).await
    else {
        debug!(
            path = %path.display(),
            "ffprobe comment tag read timed out or failed; skipping"
        );
        return Ok(None);
    };

    if !status.success() {
        return Ok(None);
    }

    Ok(select_comment_line_bounded(&stdout_bytes, stdout_truncated))
}

impl Muxer for FfmpegMuxer {
    fn mux<'a>(&'a self, req: MuxRequest) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(self.run_mux(req))
    }

    fn probe<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
        Box::pin(self.run_probe())
    }

    fn read_comment_tag<'a>(
        &'a self,
        path: &'a Path,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>> {
        Box::pin(self.run_read_comment_tag(path))
    }
}

/// Normalize a relative path starting with a normal component by prefixing `./`.
/// This prevents `ffmpeg`/`ffprobe` from interpreting leading `-` as CLI options or
/// `:` / `,` as URL protocol / subfile syntax, while keeping the argument a valid
/// filesystem path for shells and wrappers.
fn ffmpeg_safe_path(path: &Path) -> Cow<'_, Path> {
    if matches!(path.components().next(), Some(Component::Normal(_))) {
        Cow::Owned(Path::new(".").join(path))
    } else {
        Cow::Borrowed(path)
    }
}

fn build_ffprobe_args(path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("-v"),
        OsString::from("error"),
        OsString::from("-show_entries"),
        OsString::from("format_tags=comment:stream_tags=comment"),
        OsString::from("-of"),
        OsString::from("default=nw=1:nk=1"),
        OsString::from("-i"),
        ffmpeg_safe_path(path).into_owned().into_os_string(),
    ]
}

fn is_hevc_codec(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| {
        let lc = c.trim().to_ascii_lowercase();
        lc.starts_with("hev1")
            || lc.starts_with("hvc1")
            || lc == "hevc"
            || lc.starts_with("hevc.")
            || lc == "h265"
            || lc == "h.265"
    })
}

fn is_aac_codec(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| {
        let lc = c.to_ascii_lowercase();
        lc.contains("mp4a") || lc.contains("aac")
    })
}

fn is_flac_codec(codec: Option<&str>) -> bool {
    codec.is_some_and(|c| c.to_ascii_lowercase().contains("flac"))
}

fn uses_hvc1_video_tag(output: &Path) -> bool {
    output
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "mov"))
}

fn build_mux_args(req: &MuxRequest, part_path: &Path) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("-hide_banner"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-nostats"),
        OsString::from("-y"),
    ];
    if let Some(video) = &req.video {
        args.push(OsString::from("-i"));
        args.push(ffmpeg_safe_path(video).into_owned().into_os_string());
    }
    if let Some(audio) = &req.audio {
        args.push(OsString::from("-i"));
        args.push(ffmpeg_safe_path(audio).into_owned().into_os_string());
    }

    if let Some(audio_fmt) = req.audio_format {
        args.push(OsString::from("-vn"));
        match audio_fmt {
            AudioFormat::Copy => {
                args.extend(["-c:a", "copy"].into_iter().map(OsString::from));
                if uses_faststart(&req.output) {
                    args.extend(["-movflags", "+faststart"].into_iter().map(OsString::from));
                }
                if let Some(fmt) = ffmpeg_format_for_output(&req.output) {
                    args.extend(["-f", fmt].into_iter().map(OsString::from));
                }
            }
            AudioFormat::M4a => {
                if is_aac_codec(req.source_audio_codec.as_deref()) {
                    args.extend(["-c:a", "copy"].into_iter().map(OsString::from));
                } else {
                    args.extend(
                        ["-c:a", "aac", "-b:a", "192k"]
                            .into_iter()
                            .map(OsString::from),
                    );
                }
                args.extend(
                    ["-movflags", "+faststart", "-f", "mp4"]
                        .into_iter()
                        .map(OsString::from),
                );
            }
            AudioFormat::Mp3 => {
                args.extend(
                    ["-c:a", "libmp3lame", "-q:a", "2", "-f", "mp3"]
                        .into_iter()
                        .map(OsString::from),
                );
            }
            AudioFormat::Flac => {
                if is_flac_codec(req.source_audio_codec.as_deref()) {
                    args.extend(["-c:a", "copy"].into_iter().map(OsString::from));
                } else {
                    args.extend(["-c:a", "flac"].into_iter().map(OsString::from));
                }
                args.extend(["-f", "flac"].into_iter().map(OsString::from));
            }
            AudioFormat::Opus => {
                args.extend(
                    ["-c:a", "libopus", "-b:a", "160k", "-f", "opus"]
                        .into_iter()
                        .map(OsString::from),
                );
            }
        }
    } else {
        args.extend(["-c", "copy"].into_iter().map(OsString::from));
        if req.video.is_some()
            && uses_hvc1_video_tag(&req.output)
            && is_hevc_codec(req.source_video_codec.as_deref())
        {
            args.extend(["-tag:v", "hvc1"].into_iter().map(OsString::from));
        }
        if uses_faststart(&req.output) {
            args.extend(["-movflags", "+faststart"].into_iter().map(OsString::from));
        }
        if let Some(fmt) = ffmpeg_format_for_output(&req.output) {
            args.extend(["-f", fmt].into_iter().map(OsString::from));
        }
    }

    if let Some(comment) = &req.metadata_comment
        && !comment.is_empty()
    {
        args.push(OsString::from("-metadata"));
        args.push(OsString::from(format!("comment={comment}")));
    }

    args.push(ffmpeg_safe_path(part_path).into_owned().into_os_string());
    args
}

fn make_part_path(output: &Path) -> PathBuf {
    let parent = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let seq = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".fav-mux-{pid}-{seq}.part"))
}

fn is_empty_regular_file(meta: &std::fs::Metadata) -> bool {
    !meta.file_type().is_symlink() && meta.file_type().is_file() && meta.len() == 0
}

async fn ensure_output_absent(output: &Path) -> Result<()> {
    match tokio::fs::symlink_metadata(output).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(meta) if is_empty_regular_file(&meta) => Ok(()),
        Ok(_) => Err(anyhow!(
            "Refusing to overwrite existing output file '{}' (pass --force to overwrite)",
            output.display()
        )),
        Err(e) => Err(anyhow!(
            "Failed inspecting output destination '{}': {e}",
            output.display()
        )),
    }
}

async fn publish_mux_output_no_overwrite(part_path: &Path, output: &Path) -> Result<()> {
    match tokio::fs::hard_link(part_path, output).await {
        Ok(()) => {
            let _ = tokio::fs::remove_file(part_path).await;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            // Reconcile/pull treat 0-byte regular files as missing/invalid; allow replacing an
            // empty non-symlink regular file atomically while refusing non-empty files, dirs,
            // and all symlinks (even symlinks to 0-byte files).
            match tokio::fs::symlink_metadata(output).await {
                Ok(meta) if is_empty_regular_file(&meta) => {
                    tokio::fs::rename(part_path, output).await.with_context(|| {
                        format!(
                            "Failed to atomically replace empty output '{}' -> '{}'",
                            part_path.display(),
                            output.display()
                        )
                    })
                }
                Ok(_) => Err(anyhow!(
                    "Refusing to overwrite existing output file '{}' (pass --force to overwrite)",
                    output.display()
                )),
                Err(me) => Err(anyhow!(
                    "Failed inspecting output destination '{}': {me}",
                    output.display()
                )),
            }
        }
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            ensure_output_absent(output).await?;
            tokio::fs::rename(part_path, output).await.with_context(|| {
                format!(
                    "Failed to atomically move muxed output '{}' -> '{}'",
                    part_path.display(),
                    output.display()
                )
            })
        }
        Err(e) => Err(anyhow!(
            "Failed to atomically publish muxed output '{}' -> '{}': {e}",
            part_path.display(),
            output.display()
        )),
    }
}

fn uses_faststart(output: &Path) -> bool {
    output
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mp4" | "m4a" | "mov"))
}

fn ffmpeg_format_for_output(output: &Path) -> Option<&'static str> {
    let ext = output.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4a" => Some("mp4"),
        "mov" => Some("mov"),
        "mkv" => Some("matroska"),
        "webm" => Some("webm"),
        "flac" => Some("flac"),
        "mp3" => Some("mp3"),
        "ogg" => Some("ogg"),
        "opus" => Some("opus"),
        "aac" => Some("adts"),
        _ => None,
    }
}

async fn drain_bounded<R: AsyncRead + Unpin>(
    mut reader: R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut collected = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if collected.len() < limit {
            let remaining = limit - collected.len();
            let take = n.min(remaining);
            collected.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    Ok((collected, truncated))
}

fn stderr_excerpt(stderr: &str) -> String {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return "(no stderr output)".to_string();
    }
    const MAX_EXCERPT: usize = 512;
    if trimmed.len() <= MAX_EXCERPT {
        trimmed.to_string()
    } else {
        let mut end = MAX_EXCERPT;
        while end > 0 && !trimmed.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &trimmed[..end])
    }
}

pub mod test_support {
    use std::{
        collections::HashMap,
        future::Future,
        path::{Path, PathBuf},
        pin::Pin,
        sync::{Arc, Mutex},
    };

    use anyhow::{Result, anyhow};

    use super::{MuxRequest, Muxer};

    const MOCK_STUB_PREFIX: &str = "mock-mp4\n";

    #[derive(Clone)]
    pub struct MockMuxer {
        requests: Arc<Mutex<Vec<MuxRequest>>>,
        fail_message: Option<String>,
        probe_result: Arc<Mutex<Result<String, String>>>,
        comment_tags: Arc<Mutex<HashMap<PathBuf, String>>>,
        write_stub_output: bool,
    }

    impl Default for MockMuxer {
        fn default() -> Self {
            Self::succeeding()
        }
    }

    impl MockMuxer {
        pub fn succeeding() -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                fail_message: None,
                probe_result: Arc::new(Mutex::new(Ok("ffmpeg version mock-1.0".to_string()))),
                comment_tags: Arc::new(Mutex::new(HashMap::new())),
                write_stub_output: true,
            }
        }

        pub fn failing(msg: impl Into<String>) -> Self {
            Self {
                requests: Arc::new(Mutex::new(Vec::new())),
                fail_message: Some(msg.into()),
                probe_result: Arc::new(Mutex::new(Ok("ffmpeg version mock-1.0".to_string()))),
                comment_tags: Arc::new(Mutex::new(HashMap::new())),
                write_stub_output: false,
            }
        }

        pub fn with_probe_error(self, err: impl Into<String>) -> Self {
            *self.probe_result.lock().unwrap() = Err(err.into());
            self
        }

        pub fn with_comment_tag(self, path: impl Into<PathBuf>, tag: impl Into<String>) -> Self {
            self.set_comment_tag(path, tag);
            self
        }

        pub fn set_comment_tag(&self, path: impl Into<PathBuf>, tag: impl Into<String>) {
            self.comment_tags
                .lock()
                .unwrap()
                .insert(path.into(), tag.into());
        }

        pub fn requests(&self) -> Vec<MuxRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Muxer for MockMuxer {
        fn mux<'a>(
            &'a self,
            req: MuxRequest,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
            let requests = self.requests.clone();
            let fail = self.fail_message.clone();
            let write_stub = self.write_stub_output;
            let comment_tags = self.comment_tags.clone();
            Box::pin(async move {
                requests.lock().unwrap().push(req.clone());
                if let Some(msg) = fail {
                    return Err(anyhow!(msg));
                }
                if req.no_overwrite {
                    super::ensure_output_absent(&req.output).await?;
                }
                if write_stub {
                    if let Some(parent) = req.output.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        tokio::fs::create_dir_all(parent).await?;
                    }
                    let payload = match &req.metadata_comment {
                        Some(comment) => format!("{MOCK_STUB_PREFIX}{comment}\n").into_bytes(),
                        None => b"mock-mp4".to_vec(),
                    };
                    if req.no_overwrite {
                        use tokio::io::AsyncWriteExt as _;
                        match tokio::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&req.output)
                            .await
                        {
                            Ok(mut f) => {
                                f.write_all(&payload).await?;
                                f.flush().await?;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                                match tokio::fs::symlink_metadata(&req.output).await {
                                    Ok(meta) if super::is_empty_regular_file(&meta) => {
                                        tokio::fs::write(&req.output, &payload).await?;
                                    }
                                    Ok(_) => {
                                        return Err(anyhow!(
                                            "Refusing to overwrite existing output file '{}' (pass --force to overwrite)",
                                            req.output.display()
                                        ));
                                    }
                                    Err(me) => {
                                        return Err(anyhow!(
                                            "Failed inspecting output destination '{}': {me}",
                                            req.output.display()
                                        ));
                                    }
                                }
                            }
                            Err(e) => return Err(e.into()),
                        }
                    } else {
                        tokio::fs::write(&req.output, payload).await?;
                    }
                }
                if let Some(ref comment) = req.metadata_comment {
                    comment_tags
                        .lock()
                        .unwrap()
                        .insert(req.output.clone(), comment.clone());
                }
                Ok(())
            })
        }

        fn probe<'a>(&'a self) -> Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>> {
            let probe_result = self.probe_result.clone();
            Box::pin(async move {
                match &*probe_result.lock().unwrap() {
                    Ok(v) => Ok(v.clone()),
                    Err(e) => Err(anyhow!("{e}")),
                }
            })
        }

        fn read_comment_tag<'a>(
            &'a self,
            path: &'a Path,
        ) -> Pin<Box<dyn Future<Output = Result<Option<String>>> + Send + 'a>> {
            let comment_tags = self.comment_tags.clone();
            let requests = self.requests.clone();
            Box::pin(async move {
                if let Some(tag) = comment_tags.lock().unwrap().get(path).cloned() {
                    return Ok(Some(tag));
                }
                if let Ok(canon) = std::fs::canonicalize(path) {
                    let guard = comment_tags.lock().unwrap();
                    for (k, v) in guard.iter() {
                        if std::fs::canonicalize(k).ok().as_deref() == Some(canon.as_path()) {
                            return Ok(Some(v.clone()));
                        }
                    }
                }
                if let Some(tag) = requests
                    .lock()
                    .unwrap()
                    .iter()
                    .rev()
                    .find(|r| r.output == path)
                    .and_then(|r| r.metadata_comment.clone())
                {
                    return Ok(Some(tag));
                }
                // Also support reading mock stub payload across file copies/renames.
                if let Ok(bytes) = tokio::fs::read(path).await
                    && let Ok(text) = std::str::from_utf8(&bytes)
                    && let Some(rest) = text.strip_prefix(MOCK_STUB_PREFIX)
                {
                    let line = rest.lines().next().map(str::trim).unwrap_or_default();
                    if !line.is_empty() {
                        return Ok(Some(line.to_string()));
                    }
                }
                Ok(None)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn list_part_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("part"))
            .collect()
    }

    async fn has_ffmpeg() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .is_ok()
    }

    async fn generate_synthetic_streams(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
        let vid = dir.join("v.mp4");
        let aud = dir.join("a.m4a");
        let durl = dir.join("durl.mp4");

        let v_ok = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=0.2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&vid)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .ok()?
            .success();
        if !v_ok {
            return None;
        }

        let a_ok = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=mono",
                "-t",
                "0.2",
                "-c:a",
                "aac",
            ])
            .arg(&aud)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .ok()?
            .success();
        if !a_ok {
            return None;
        }

        let d_ok = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
            .arg(&vid)
            .arg("-i")
            .arg(&aud)
            .args(["-c", "copy"])
            .arg(&durl)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .ok()?
            .success();
        if !d_ok {
            return None;
        }

        Some((vid, aud, durl))
    }

    async fn ffprobe_stream_types(path: &Path) -> Vec<String> {
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type",
                "-of",
                "default=nw=1:nk=1",
            ])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .await
            .expect("ffprobe should run");
        assert!(out.status.success(), "ffprobe failed on {}", path.display());
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    #[tokio::test]
    async fn probe_succeeds_or_reports_missing_binary() {
        let missing = FfmpegMuxer::new(Some(PathBuf::from("nonexistent-ffmpeg-binary-xyz-123")));
        let err = missing.probe().await.unwrap_err();
        assert!(
            err.to_string().contains("ffmpeg not found on PATH"),
            "unexpected error: {err}"
        );

        // Missing ffprobe returns Ok(None) gracefully without crashing.
        let dir = TempDir::new().unwrap();
        let dummy = dir.path().join("x.mp4");
        std::fs::write(&dummy, b"abc").unwrap();
        let tag = run_read_comment_tag_with_bin(
            Path::new("nonexistent-ffprobe-binary-xyz-123"),
            &dummy,
            DEFAULT_PROBE_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(tag, None);

        // If system ffmpeg is installed, verify probe captures a clean single-line version.
        if has_ffmpeg().await {
            let muxer = FfmpegMuxer::new(None);
            let ver = muxer.probe().await.expect("ffmpeg probe should succeed");
            assert!(ver.contains("ffmpeg"), "unexpected version line: {ver}");
            assert!(!ver.contains('\n'));
        }
    }

    #[tokio::test]
    async fn ffmpeg_failure_cleans_up_part_and_returns_error() {
        if !has_ffmpeg().await {
            return;
        }

        let dir = TempDir::new().unwrap();
        let bad_video = dir.path().join("corrupt.m4s");
        std::fs::write(&bad_video, b"not a valid media stream").unwrap();
        let output = dir.path().join("out.mp4");

        let muxer = FfmpegMuxer::new(None);
        let err = muxer
            .mux(MuxRequest {
                video: Some(bad_video),
                audio: None,
                output: output.clone(),
                ..Default::default()
            })
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("ffmpeg mux failed"),
            "expected ffmpeg failure error, got: {err}"
        );
        assert!(!output.exists(), "final output must not exist on failure");
        assert!(
            list_part_files(dir.path()).is_empty(),
            "all .part files must be removed on failure"
        );
    }

    #[tokio::test]
    async fn ffmpeg_mux_valid_video_and_audio_succeeds_atomically_with_comment_tag() {
        if !has_ffmpeg().await {
            return;
        }

        let dir = TempDir::new().unwrap();
        let Some((vid, aud, _)) = generate_synthetic_streams(dir.path()).await else {
            return;
        };
        let out = dir.path().join("muxed.mp4");
        let comment = "fav:aid=170001;cid=279786";

        let muxer = FfmpegMuxer::new(None);
        muxer
            .mux(MuxRequest {
                video: Some(vid),
                audio: Some(aud),
                output: out.clone(),
                metadata_comment: Some(comment.to_string()),
                ..Default::default()
            })
            .await
            .expect("mux should succeed");

        assert!(out.exists(), "muxed output should exist");
        assert!(std::fs::metadata(&out).unwrap().len() > 0);
        assert!(
            list_part_files(dir.path()).is_empty(),
            "no leftover .part files after success"
        );

        assert_eq!(
            read_mp4_comment_tag_fast(&out).as_deref(),
            Some(comment),
            "fast MP4 box reader should extract comment directly from real ffmpeg .mp4"
        );
        let read_back = muxer.read_comment_tag(&out).await.unwrap();
        assert_eq!(read_back.as_deref(), Some(comment));
    }

    #[tokio::test]
    async fn ffmpeg_audio_only_formats_durl_strip_and_comment_roundtrip() {
        if !has_ffmpeg().await {
            return;
        }

        let dir = TempDir::new().unwrap();
        let Some((_vid, aud, durl)) = generate_synthetic_streams(dir.path()).await else {
            return;
        };
        let muxer = FfmpegMuxer::new(None);

        let cases: &[(&str, AudioFormat, Option<&str>, &str)] = &[
            (
                "dash_copy.m4a",
                AudioFormat::Copy,
                Some("mp4a.40.2"),
                "fav:aid=10;cid=101",
            ),
            (
                "dash_m4a.m4a",
                AudioFormat::M4a,
                Some("mp4a.40.2"),
                "fav:aid=10;cid=102",
            ),
            (
                "dash_mp3.mp3",
                AudioFormat::Mp3,
                Some("mp4a.40.2"),
                "fav:aid=10;cid=103",
            ),
            (
                "dash_flac.flac",
                AudioFormat::Flac,
                Some("mp4a.40.2"),
                "fav:aid=10;cid=104",
            ),
            (
                "dash_opus.opus",
                AudioFormat::Opus,
                Some("mp4a.40.2"),
                "fav:aid=10;cid=105",
            ),
        ];

        for (file_name, fmt, src_codec, tag) in cases {
            let out = dir.path().join(file_name);
            muxer
                .mux(MuxRequest {
                    video: None,
                    audio: Some(aud.clone()),
                    output: out.clone(),
                    audio_format: Some(*fmt),
                    source_video_codec: None,
                    source_audio_codec: src_codec.map(str::to_string),
                    metadata_comment: Some((*tag).to_string()),
                    ..Default::default()
                })
                .await
                .unwrap_or_else(|e| panic!("audio mux failed for {file_name}: {e:#}"));

            assert!(out.is_file(), "missing output {file_name}");
            assert!(std::fs::metadata(&out).unwrap().len() > 0);
            let stream_types = ffprobe_stream_types(&out).await;
            assert!(
                !stream_types.iter().any(|s| s == "video"),
                "{file_name} must have 0 video streams, got: {stream_types:?}"
            );
            assert!(
                stream_types.iter().any(|s| s == "audio"),
                "{file_name} must have an audio stream, got: {stream_types:?}"
            );
            if file_name.ends_with(".m4a") {
                assert_eq!(
                    read_mp4_comment_tag_fast(&out).as_deref(),
                    Some(*tag),
                    "fast MP4 box reader should extract comment directly from real ffmpeg {file_name}"
                );
            }
            let read_back = muxer.read_comment_tag(&out).await.unwrap();
            assert_eq!(
                read_back.as_deref(),
                Some(*tag),
                "metadata comment roundtrip failed for {file_name}"
            );
        }

        // Legacy durl audio extraction: video+audio input with audio_format=Some(M4a) strips video (-vn)
        let durl_audio_out = dir.path().join("durl_audio.m4a");
        let durl_tag = "fav:aid=99;cid=991";
        muxer
            .mux(MuxRequest {
                video: Some(durl),
                audio: None,
                output: durl_audio_out.clone(),
                audio_format: Some(AudioFormat::M4a),
                source_video_codec: None,
                source_audio_codec: None,
                metadata_comment: Some(durl_tag.to_string()),
                ..Default::default()
            })
            .await
            .expect("durl audio extraction should succeed");

        let durl_streams = ffprobe_stream_types(&durl_audio_out).await;
        assert!(
            !durl_streams.iter().any(|s| s == "video"),
            "durl audio extraction must produce 0 video streams, got: {durl_streams:?}"
        );
        assert!(
            durl_streams.iter().any(|s| s == "audio"),
            "durl audio extraction must contain an audio stream, got: {durl_streams:?}"
        );
        assert_eq!(
            muxer
                .read_comment_tag(&durl_audio_out)
                .await
                .unwrap()
                .as_deref(),
            Some(durl_tag)
        );
        assert!(list_part_files(dir.path()).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn future_cancellation_kills_child_and_deletes_part_file() {
        let dir = TempDir::new().unwrap();
        let pid_file = dir.path().join("child.pid");
        let fake_ffmpeg = dir.path().join("fake-ffmpeg.sh");
        // Script records its PID, writes to the final arg (the .part file), prints noise to
        // stdout/stderr (testing isolation), then sleeps long enough to be cancelled.
        // Written via a short-lived `/bin/sh` child so no write FD is ever opened in the test
        // process (preventing Linux ETXTBSY races with concurrent `fork`/`exec` tests).
        let script = format!(
            "#!/bin/sh\necho $$ > \"{}\"\nfor last; do true; done\necho partial-bytes > \"$last\"\necho stdout-noise\necho stderr-noise >&2\nexec sleep 30\n",
            pid_file.display()
        );
        let write_status = Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"",
                "--",
            ])
            .arg(&script)
            .arg(&fake_ffmpeg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap();
        assert!(write_status.success());

        let dummy_in = dir.path().join("in.m4s");
        std::fs::write(&dummy_in, b"data").unwrap();
        let output = dir.path().join("cancelled.mp4");

        let muxer = FfmpegMuxer::new(Some(fake_ffmpeg));
        let mut fut = muxer.mux(MuxRequest {
            video: Some(dummy_in),
            audio: None,
            output: output.clone(),
            ..Default::default()
        });

        // Poll the mux future concurrently while waiting until the child creates the .part file.
        let wait_ready = async {
            for _ in 0..100 {
                if pid_file.exists() && !list_part_files(dir.path()).is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("fake ffmpeg did not start or create .part file in time");
        };

        tokio::select! {
            res = &mut fut => panic!("fake ffmpeg should not finish early: {res:?}"),
            _ = wait_ready => {}
        }

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(!list_part_files(dir.path()).is_empty());

        // Drop the in-flight future (simulating Ctrl-C / task cancellation).
        drop(fut);

        // Give OS a brief moment if needed, then confirm .part is gone and PID is dead.
        assert!(
            list_part_files(dir.path()).is_empty(),
            ".part file must be deleted when mux future is cancelled"
        );
        assert!(!output.exists(), "final output must not exist");

        // Verify process is no longer alive (kill -0 returns non-zero when dead).
        let mut dead = false;
        for _ in 0..20 {
            let alive = std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                dead = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(dead, "child process {pid} should be killed on future drop");
    }

    #[test]
    fn part_file_guard_cleans_up_on_panic_unwind() {
        let dir = TempDir::new().unwrap();
        let part = dir.path().join("unwound.part");
        std::fs::write(&part, b"partial").unwrap();

        let part_clone = part.clone();
        let result = std::panic::catch_unwind(move || {
            let _guard = PartFileGuard::new(part_clone);
            panic!("simulated panic during mux");
        });
        assert!(result.is_err());
        assert!(!part.exists(), ".part file must be removed on panic unwind");
    }

    #[tokio::test]
    async fn mock_muxer_records_requests_and_reads_comment_tags() {
        let dir = TempDir::new().unwrap();
        let out = dir.path().join("mock.mp4");
        let mock = test_support::MockMuxer::succeeding();
        mock.mux(MuxRequest {
            video: Some(dir.path().join("v.m4s")),
            audio: Some(dir.path().join("a.m4s")),
            output: out.clone(),
            metadata_comment: Some("fav:aid=7;cid=77".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(mock.requests().len(), 1);
        assert!(out.exists());
        assert!(mock.probe().await.unwrap().contains("mock"));
        assert_eq!(
            mock.read_comment_tag(&out).await.unwrap().as_deref(),
            Some("fav:aid=7;cid=77")
        );

        // Copied file still resolves stub tag in MockMuxer for cross-disk rename simulation
        let copied = dir.path().join("copied_unrelated.mp4");
        std::fs::copy(&out, &copied).unwrap();
        assert_eq!(
            mock.read_comment_tag(&copied).await.unwrap().as_deref(),
            Some("fav:aid=7;cid=77")
        );
    }

    #[test]
    fn ffmpeg_safe_path_prefixes_only_bare_relative_paths() {
        assert_eq!(
            ffmpeg_safe_path(Path::new("-foo.mp4")).as_ref(),
            Path::new("./-foo.mp4")
        );
        assert_eq!(
            ffmpeg_safe_path(Path::new("-dir/.fav-mux-1-0.part")).as_ref(),
            Path::new("./-dir/.fav-mux-1-0.part")
        );
        assert_eq!(
            ffmpeg_safe_path(Path::new("proto:dir/a,b.mp4")).as_ref(),
            Path::new("./proto:dir/a,b.mp4")
        );
        assert_eq!(
            ffmpeg_safe_path(Path::new("file:a.mp4")).as_ref(),
            Path::new("./file:a.mp4")
        );
        assert_eq!(ffmpeg_safe_path(Path::new("-")).as_ref(), Path::new("./-"));
        assert_eq!(
            ffmpeg_safe_path(Path::new("./-foo.mp4")).as_ref(),
            Path::new("./-foo.mp4")
        );
        assert_eq!(
            ffmpeg_safe_path(Path::new("../-foo.mp4")).as_ref(),
            Path::new("../-foo.mp4")
        );
        assert_eq!(
            ffmpeg_safe_path(Path::new("/abs/-foo.mp4")).as_ref(),
            Path::new("/abs/-foo.mp4")
        );
    }

    #[test]
    fn build_ffprobe_args_uses_i_flag_and_normalizes_relative_paths() {
        let check = |input: &str, expected: PathBuf| {
            let args: Vec<String> = build_ffprobe_args(Path::new(input))
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let expected_str = expected.to_string_lossy().into_owned();
            assert!(
                args.windows(2)
                    .any(|w| w[0] == "-i" && w[1] == expected_str),
                "expected -i {expected_str} for input '{input}', got {args:?}"
            );
            assert_eq!(args.last().map(String::as_str), Some(expected_str.as_str()));
        };

        check("-foo.mp4", Path::new(".").join("-foo.mp4"));
        check("-", Path::new(".").join("-"));
        check(
            "proto:dir/a,b.mp4",
            Path::new(".").join("proto:dir/a,b.mp4"),
        );
        check("file,a.mp4", Path::new(".").join("file,a.mp4"));
        check("./-foo.mp4", PathBuf::from("./-foo.mp4"));
        check("/abs/-foo.mp4", PathBuf::from("/abs/-foo.mp4"));
    }

    #[test]
    fn is_hevc_codec_matches_hevc_only_and_excludes_avc_av1_dovi() {
        for yes in [
            "hev1.1.6.L120.90",
            "hvc1.1.6.L120.90",
            "hevc",
            "hevc.1.6.L120.90",
            "H265",
            "h.265",
        ] {
            assert!(is_hevc_codec(Some(yes)), "expected HEVC match for '{yes}'");
        }
        for no in [
            Some("avc1.640032"),
            Some("av01.0.08M.08"),
            Some("dvh1.05.06"),
            Some("dvhe.05.06"),
            Some("dolby-hevc"),
            Some("dvhe/hevc"),
            Some(""),
            None,
        ] {
            assert!(!is_hevc_codec(no), "expected non-HEVC for '{no:?}'");
        }
    }

    #[test]
    fn build_mux_args_handles_hvc1_faststart_and_relative_dash_paths() {
        let args_str = |req: &MuxRequest, part: &Path| -> Vec<String> {
            build_mux_args(req, part)
                .into_iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };

        let contains_pair =
            |args: &[String], k: &str, v: &str| args.windows(2).any(|w| w[0] == k && w[1] == v);

        let expected_in_v = Path::new(".")
            .join("-in.mp4")
            .to_string_lossy()
            .into_owned();
        let expected_in_a = Path::new(".").join("a.m4a").to_string_lossy().into_owned();
        let expected_part = Path::new(".")
            .join("-out/.fav-mux.part")
            .to_string_lossy()
            .into_owned();

        // HEVC .mp4 and .mov emit -tag:v hvc1, -movflags +faststart, and matching -f format.
        for (ext, expected_fmt) in [("mp4", "mp4"), ("mov", "mov")] {
            let req = MuxRequest {
                video: Some(PathBuf::from("-in.mp4")),
                audio: Some(PathBuf::from("a.m4a")),
                output: PathBuf::from(format!("-out/video.{ext}")),
                source_video_codec: Some("hev1.1.6.L120.90".to_owned()),
                ..Default::default()
            };
            let args = args_str(&req, Path::new("-out/.fav-mux.part"));
            assert!(
                contains_pair(&args, "-tag:v", "hvc1"),
                "missing hvc1: {args:?}"
            );
            assert!(
                contains_pair(&args, "-movflags", "+faststart"),
                "missing faststart: {args:?}"
            );
            assert!(
                contains_pair(&args, "-f", expected_fmt),
                "expected -f {expected_fmt} for .{ext}: {args:?}"
            );
            assert!(contains_pair(&args, "-i", &expected_in_v), "args: {args:?}");
            assert!(contains_pair(&args, "-i", &expected_in_a), "args: {args:?}");
            assert_eq!(
                args.last().map(String::as_str),
                Some(expected_part.as_str())
            );
        }

        // AVC, AV1, and Dolby Vision .mp4 omit -tag:v hvc1.
        for codec in ["avc1.640032", "av01.0.08M.08", "dvh1.05.06", "dvhe.05.06"] {
            let req = MuxRequest {
                video: Some(PathBuf::from("v.mp4")),
                output: PathBuf::from("out.mp4"),
                source_video_codec: Some(codec.to_owned()),
                ..Default::default()
            };
            let args = args_str(&req, Path::new(".fav-mux.part"));
            assert!(
                !contains_pair(&args, "-tag:v", "hvc1"),
                "codec {codec} must not get hvc1: {args:?}"
            );
            assert!(contains_pair(&args, "-movflags", "+faststart"));
            assert!(contains_pair(&args, "-f", "mp4"));
        }

        // Audio-only copy/M4a and non-video requests omit -tag:v hvc1 and match container format.
        for (ext, expected_fmt, expect_faststart) in [
            ("m4a", "mp4", true),
            ("mov", "mov", true),
            ("flac", "flac", false),
        ] {
            let req = MuxRequest {
                audio: Some(PathBuf::from("a.m4a")),
                output: PathBuf::from(format!("out.{ext}")),
                audio_format: Some(AudioFormat::Copy),
                source_video_codec: Some("hev1.1.6.L120.90".to_owned()),
                ..Default::default()
            };
            let args = args_str(&req, Path::new(".fav-mux.part"));
            assert!(!contains_pair(&args, "-tag:v", "hvc1"));
            assert_eq!(
                contains_pair(&args, "-movflags", "+faststart"),
                expect_faststart
            );
            assert!(contains_pair(&args, "-f", expected_fmt));
        }

        let audio_only_no_fmt = MuxRequest {
            video: None,
            audio: Some(PathBuf::from("a.m4a")),
            output: PathBuf::from("out.mp4"),
            source_video_codec: Some("hev1.1.6.L120.90".to_owned()),
            ..Default::default()
        };
        let audio_only_args = args_str(&audio_only_no_fmt, Path::new(".fav-mux.part"));
        assert!(!contains_pair(&audio_only_args, "-tag:v", "hvc1"));
        assert!(contains_pair(&audio_only_args, "-movflags", "+faststart"));

        // HEVC .mkv omits both -tag:v hvc1 and -movflags +faststart.
        let mkv_req = MuxRequest {
            video: Some(PathBuf::from("v.mp4")),
            output: PathBuf::from("out.mkv"),
            source_video_codec: Some("hev1.1.6.L120.90".to_owned()),
            ..Default::default()
        };
        let mkv_args = args_str(&mkv_req, Path::new(".fav-mux.part"));
        assert!(!contains_pair(&mkv_args, "-tag:v", "hvc1"));
        assert!(!contains_pair(&mkv_args, "-movflags", "+faststart"));
        assert!(contains_pair(&mkv_args, "-f", "matroska"));
    }

    fn make_mp4_box(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(payload);
        out
    }

    fn make_mp4_box_64(kind: [u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (16 + payload.len()) as u64;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn build_moov_with_comment(comment: &str) -> Vec<u8> {
        let mut data_payload = Vec::new();
        data_payload.extend_from_slice(&1u32.to_be_bytes()); // UTF-8 type
        data_payload.extend_from_slice(&0u32.to_be_bytes()); // locale
        data_payload.extend_from_slice(comment.as_bytes());
        let data_box = make_mp4_box(*b"data", &data_payload);
        let cmt_box = make_mp4_box([0xA9, b'c', b'm', b't'], &data_box);
        let ilst_box = make_mp4_box(*b"ilst", &cmt_box);
        let mut meta_payload = vec![0u8; 4]; // version + flags
        meta_payload.extend_from_slice(&ilst_box);
        let meta_box = make_mp4_box(*b"meta", &meta_payload);
        let udta_box = make_mp4_box(*b"udta", &meta_box);
        make_mp4_box(*b"moov", &udta_box)
    }

    #[test]
    fn select_comment_line_ignores_casual_fav_prefix_and_picks_real_tag() {
        assert_eq!(
            select_comment_line("my fav: clip\nfav:aid=30;cid=3001").as_deref(),
            Some("fav:aid=30;cid=3001")
        );
        assert_eq!(
            select_comment_line("just a user comment\nsecond line").as_deref(),
            Some("just a user comment")
        );
        assert_eq!(select_comment_line("  \n  "), None);
    }

    #[tokio::test]
    async fn drain_bounded_reports_truncation_and_discards_incomplete_trailing_tag() {
        // 1. Exact-limit payload is NOT truncated.
        let exact = b"fav:aid=170001;cid=1307\n";
        let (buf, truncated) = drain_bounded(&exact[..], exact.len()).await.unwrap();
        assert!(!truncated);
        assert_eq!(
            select_comment_line_bounded(&buf, truncated).as_deref(),
            Some("fav:aid=170001;cid=1307")
        );

        // 2. Multi-line payload truncated mid-CID on trailing line (`cid=1307` -> `cid=13`):
        //    must discard the incomplete final line and NEVER parse wrong CID 13!
        let mut multiline = "user comment line\n".to_owned();
        multiline.push_str(&"x".repeat(MAX_PROBE_STDOUT_BYTES - multiline.len() - 21));
        multiline.push('\n');
        multiline.push_str("fav:aid=170001;cid=1307\n");
        assert!(multiline.len() > MAX_PROBE_STDOUT_BYTES);
        let (buf, truncated) = drain_bounded(multiline.as_bytes(), MAX_PROBE_STDOUT_BYTES)
            .await
            .unwrap();
        assert!(truncated);
        let selected = select_comment_line_bounded(&buf, truncated);
        assert_eq!(
            selected
                .as_deref()
                .and_then(crate::downloader::parse_comment_tag),
            None,
            "mid-CID truncated tag must never parse as a wrong CID (got {selected:?})"
        );

        // 3. Single-line payload truncated mid-CID with no newline at all -> None.
        let single_line = format!(
            "{} fav:aid=170001;cid=1307\n",
            "p".repeat(MAX_PROBE_STDOUT_BYTES - 22)
        );
        let (buf, truncated) = drain_bounded(single_line.as_bytes(), MAX_PROBE_STDOUT_BYTES)
            .await
            .unwrap();
        assert!(truncated);
        assert_eq!(select_comment_line_bounded(&buf, truncated), None);

        // 4. Complete tag on an earlier line before a truncated trailing line is preserved!
        let earlier_complete = format!(
            "fav:aid=170001;cid=1307\n{}",
            "z".repeat(MAX_PROBE_STDOUT_BYTES)
        );
        let (buf, truncated) = drain_bounded(earlier_complete.as_bytes(), MAX_PROBE_STDOUT_BYTES)
            .await
            .unwrap();
        assert!(truncated);
        assert_eq!(
            select_comment_line_bounded(&buf, truncated).as_deref(),
            Some("fav:aid=170001;cid=1307")
        );
    }

    #[test]
    fn read_mp4_comment_tag_fast_handles_faststart_non_faststart_64bit_and_corrupt() {
        let dir = TempDir::new().unwrap();
        let ftyp = make_mp4_box(*b"ftyp", b"isom\x00\x00\x02\x00isom");
        let moov = build_moov_with_comment("my fav: clip\nfav:aid=30;cid=3001");
        let mdat = make_mp4_box(*b"mdat", &[0xAB; 64]);

        // 1. Faststart MP4 (moov before mdat)
        let faststart_path = dir.path().join("faststart.mp4");
        let mut fast_bytes = Vec::new();
        fast_bytes.extend_from_slice(&ftyp);
        fast_bytes.extend_from_slice(&moov);
        fast_bytes.extend_from_slice(&mdat);
        std::fs::write(&faststart_path, &fast_bytes).unwrap();
        assert_eq!(
            read_mp4_comment_tag_fast(&faststart_path).as_deref(),
            Some("fav:aid=30;cid=3001")
        );

        // 2. Non-faststart MP4 (moov after 64-bit extended mdat, and moov with size=0 to EOF)
        let non_fast_path = dir.path().join("non_faststart.m4a");
        let mdat64 = make_mp4_box_64(*b"mdat", &[0xCD; 128]);
        let mut moov_eof = moov.clone();
        moov_eof[0..4].copy_from_slice(&0u32.to_be_bytes()); // size == 0 -> extends to EOF
        let mut non_fast_bytes = Vec::new();
        non_fast_bytes.extend_from_slice(&ftyp);
        non_fast_bytes.extend_from_slice(&mdat64);
        non_fast_bytes.extend_from_slice(&moov_eof);
        std::fs::write(&non_fast_path, &non_fast_bytes).unwrap();
        assert_eq!(
            read_mp4_comment_tag_fast(&non_fast_path).as_deref(),
            Some("fav:aid=30;cid=3001")
        );

        // 3. Corrupt 64-bit box (size < 16), truncated box, and invalid small box safely return None
        for (name, bytes) in [
            ("empty.mp4", vec![]),
            ("tiny.mp4", vec![0, 0, 0, 4, b'm', b'o', b'o', b'v']),
            (
                "bad64.mp4",
                vec![0, 0, 0, 1, b'm', b'd', b'a', b't', 0, 0, 0, 0, 0, 0, 0, 12],
            ),
            ("truncated.mp4", fast_bytes[..ftyp.len() + 12].to_vec()),
        ] {
            let p = dir.path().join(name);
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(
                read_mp4_comment_tag_fast(&p),
                None,
                "corrupt MP4 '{name}' must return None safely"
            );
        }
    }

    #[tokio::test]
    async fn mux_no_overwrite_refuses_existing_output_and_cleans_part_while_force_overwrites() {
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("protected.mp4");
        std::fs::write(&existing, b"EXISTING_PROTECTED_CONTENT").unwrap();

        // 1. MockMuxer respects `no_overwrite = true` without touching file or comment_tags.
        let mock =
            test_support::MockMuxer::succeeding().with_comment_tag(&existing, "fav:aid=1;cid=101");
        let err = mock
            .mux(MuxRequest {
                video: Some(dir.path().join("v.part")),
                audio: None,
                output: existing.clone(),
                metadata_comment: Some("fav:aid=1;cid=202".to_owned()),
                no_overwrite: true,
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Refusing to overwrite"),
            "unexpected MockMuxer error: {err:#}"
        );
        assert_eq!(
            std::fs::read(&existing).unwrap(),
            b"EXISTING_PROTECTED_CONTENT"
        );
        assert_eq!(
            mock.read_comment_tag(&existing).await.unwrap().as_deref(),
            Some("fav:aid=1;cid=101")
        );

        // With `no_overwrite = false` (`--force`), MockMuxer overwrites cleanly.
        mock.mux(MuxRequest {
            video: Some(dir.path().join("v.part")),
            audio: None,
            output: existing.clone(),
            metadata_comment: Some("fav:aid=1;cid=202".to_owned()),
            no_overwrite: false,
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(
            mock.read_comment_tag(&existing).await.unwrap().as_deref(),
            Some("fav:aid=1;cid=202")
        );

        // 2. Atomic helper `publish_mux_output_no_overwrite` refuses existing destination and leaves
        //    existing content untouched.
        let part = dir.path().join(".fav-mux-test.part");
        let target = dir.path().join("atomic_target.mp4");
        std::fs::write(&part, b"NEW_MUXED_DATA").unwrap();
        std::fs::write(&target, b"OLD_DATA").unwrap();
        let pub_err = publish_mux_output_no_overwrite(&part, &target)
            .await
            .unwrap_err();
        assert!(pub_err.to_string().contains("Refusing to overwrite"));
        assert_eq!(std::fs::read(&target).unwrap(), b"OLD_DATA");
        // Succeeds cleanly when target does not exist and removes `.part`.
        let fresh = dir.path().join("atomic_fresh.mp4");
        publish_mux_output_no_overwrite(&part, &fresh)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), b"NEW_MUXED_DATA");
        assert!(!part.exists());

        // 2b. 0-byte empty regular file IS replaceable under `no_overwrite = true` (since
        //     reconcile/pull treat 0-byte files as missing), whereas a symlink to a 0-byte file
        //     MUST STILL be refused!
        let empty_mock = dir.path().join("empty_mock.mp4");
        std::fs::write(&empty_mock, b"").unwrap();
        mock.mux(MuxRequest {
            video: Some(dir.path().join("v.part")),
            audio: None,
            output: empty_mock.clone(),
            metadata_comment: Some("fav:aid=1;cid=303".to_owned()),
            no_overwrite: true,
            ..Default::default()
        })
        .await
        .expect("0-byte regular file must be replaceable under no_overwrite");
        assert!(std::fs::metadata(&empty_mock).unwrap().len() > 0);

        let part2 = dir.path().join(".fav-mux-empty.part");
        let empty_atomic = dir.path().join("empty_atomic.mp4");
        std::fs::write(&part2, b"REPLACED_EMPTY").unwrap();
        std::fs::write(&empty_atomic, b"").unwrap();
        publish_mux_output_no_overwrite(&part2, &empty_atomic)
            .await
            .expect("publish_mux_output_no_overwrite must replace 0-byte regular file");
        assert_eq!(std::fs::read(&empty_atomic).unwrap(), b"REPLACED_EMPTY");
        assert!(!part2.exists());

        #[cfg(unix)]
        {
            let zero_target = dir.path().join("zero_target.mp4");
            std::fs::write(&zero_target, b"").unwrap();
            let zero_link = dir.path().join("zero_link.mp4");
            std::os::unix::fs::symlink(&zero_target, &zero_link).unwrap();

            let sym_mock_err = mock
                .mux(MuxRequest {
                    video: Some(dir.path().join("v.part")),
                    audio: None,
                    output: zero_link.clone(),
                    no_overwrite: true,
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert!(sym_mock_err.to_string().contains("Refusing to overwrite"));

            let part3 = dir.path().join(".fav-mux-sym.part");
            std::fs::write(&part3, b"SHOULD_NOT_WRITE").unwrap();
            let sym_pub_err = publish_mux_output_no_overwrite(&part3, &zero_link)
                .await
                .unwrap_err();
            assert!(sym_pub_err.to_string().contains("Refusing to overwrite"));
            assert_eq!(std::fs::read(&zero_target).unwrap(), b"");
            let _ = std::fs::remove_file(&part3);
        }

        // 3. Real FfmpegMuxer (when ffmpeg is available): refuses existing destination with
        //    `no_overwrite = true`, replaces 0-byte regular files, cleans up `.part`, and
        //    overwrites non-empty files when `no_overwrite = false`.
        if has_ffmpeg().await
            && let Some((vid, aud, _)) = generate_synthetic_streams(dir.path()).await
        {
            let real_empty = dir.path().join("real_empty.mp4");
            std::fs::write(&real_empty, b"").unwrap();
            let muxer = FfmpegMuxer::new(None);
            muxer
                .mux(MuxRequest {
                    video: Some(vid.clone()),
                    audio: Some(aud.clone()),
                    output: real_empty.clone(),
                    metadata_comment: Some("fav:aid=170001;cid=279786".to_owned()),
                    no_overwrite: true,
                    ..Default::default()
                })
                .await
                .expect("real FfmpegMuxer must replace 0-byte regular file under no_overwrite");
            assert!(std::fs::metadata(&real_empty).unwrap().len() > 0);
            assert!(list_part_files(dir.path()).is_empty());

            let real_out = dir.path().join("real_protected.mp4");
            std::fs::write(&real_out, b"KEEP_ME_REAL").unwrap();
            let err = muxer
                .mux(MuxRequest {
                    video: Some(vid.clone()),
                    audio: Some(aud.clone()),
                    output: real_out.clone(),
                    metadata_comment: Some("fav:aid=170001;cid=279786".to_owned()),
                    no_overwrite: true,
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Refusing to overwrite"));
            assert_eq!(std::fs::read(&real_out).unwrap(), b"KEEP_ME_REAL");
            assert!(list_part_files(dir.path()).is_empty());

            muxer
                .mux(MuxRequest {
                    video: Some(vid),
                    audio: Some(aud),
                    output: real_out.clone(),
                    metadata_comment: Some("fav:aid=170001;cid=279786".to_owned()),
                    no_overwrite: false,
                    ..Default::default()
                })
                .await
                .unwrap();
            assert_ne!(std::fs::read(&real_out).unwrap(), b"KEEP_ME_REAL");
            assert!(list_part_files(dir.path()).is_empty());
        }
    }
}
