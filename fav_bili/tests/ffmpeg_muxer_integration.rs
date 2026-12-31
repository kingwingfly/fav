mod common;

use std::{
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use fav_bili::{
    config::Workspace,
    muxer::{FfmpegMuxer, MuxRequest, Muxer as _},
    state::AudioFormat,
};

fn list_part_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(".part"))
        })
        .collect()
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    // `kill -0` returns 0 if process exists and is not yet reaped.
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn create_slow_ffmpeg_wrapper(dir: &Path, pid_file: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    // Wrapper records its PID, creates the requested output `.part` path, and execs a real
    // long-running `ffmpeg` command so the PID belongs directly to the live `ffmpeg` child.
    let script_path = dir.join("slow_ffmpeg.sh");
    let script = format!(
        r#"#!/bin/sh
echo "$$" > "{pid_file}"
out=""
for arg in "$@"; do
    out="$arg"
done
touch "$out"
exec ffmpeg -hide_banner -loglevel error -y -f lavfi -re -i testsrc=duration=30:size=64x64:rate=5 -f null -
"#,
        pid_file = pid_file.display(),
    );
    std::fs::write(&script_path, script).expect("write wrapper script");
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod wrapper script");
    script_path
}

#[tokio::test]
async fn real_ffmpeg_mux_video_and_audio_produces_valid_dual_stream_mp4_without_part_files() {
    let tmp = tempfile::tempdir().unwrap();
    let (video, audio) = common::generate_tiny_av_streams(tmp.path());
    let output_dir = tmp.path().join("out");
    std::fs::create_dir_all(&output_dir).unwrap();
    let output = output_dir.join("combined.mp4");

    let muxer = FfmpegMuxer::new(None);
    let version = muxer.probe().await.expect("ffmpeg probe should succeed");
    assert!(
        version.to_ascii_lowercase().contains("ffmpeg"),
        "unexpected probe version: {version}"
    );

    muxer
        .mux(MuxRequest {
            video: Some(video),
            audio: Some(audio),
            output: output.clone(),
            ..Default::default()
        })
        .await
        .expect("real ffmpeg mux should succeed");

    assert!(output.is_file(), "muxed output file missing");
    assert!(std::fs::metadata(&output).unwrap().len() > 0);
    assert!(
        list_part_files(&output_dir).is_empty(),
        "stale .part files left after successful mux"
    );

    // Verify via ffprobe that BOTH video and audio streams exist in the final container.
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&output)
        .output()
        .expect("run ffprobe on muxed mp4");
    assert!(probe.status.success(), "ffprobe failed on muxed mp4");
    let streams = String::from_utf8_lossy(&probe.stdout);
    assert!(
        streams.lines().any(|l| l.trim() == "video"),
        "missing video stream in ffprobe output: {streams}"
    );
    assert!(
        streams.lines().any(|l| l.trim() == "audio"),
        "missing audio stream in ffprobe output: {streams}"
    );
}

#[tokio::test]
async fn real_ffmpeg_corrupt_input_returns_stderr_error_and_cleans_up_part() {
    let tmp = tempfile::tempdir().unwrap();
    let bad_video = tmp.path().join("corrupt.mp4");
    let bad_audio = tmp.path().join("corrupt.m4a");
    std::fs::write(&bad_video, b"not a valid video file at all").unwrap();
    std::fs::write(&bad_audio, b"not a valid audio file at all").unwrap();

    let output_dir = tmp.path().join("out");
    std::fs::create_dir_all(&output_dir).unwrap();
    let output = output_dir.join("failed.mp4");

    let muxer = FfmpegMuxer::new(None);
    let err = muxer
        .mux(MuxRequest {
            video: Some(bad_video),
            audio: Some(bad_audio),
            output: output.clone(),
            ..Default::default()
        })
        .await
        .expect_err("corrupt inputs must fail muxing");

    let msg = format!("{err:#}");
    assert!(
        msg.to_ascii_lowercase().contains("ffmpeg"),
        "error should include ffmpeg diagnostic context, got: {msg}"
    );
    assert!(
        !output.exists(),
        "final output file must not exist after failed mux"
    );
    assert!(
        list_part_files(&output_dir).is_empty(),
        "no .part file may remain after failed mux"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn real_ffmpeg_cancellation_kills_child_process_and_removes_part() {
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("ffmpeg.pid");
    let wrapper = create_slow_ffmpeg_wrapper(tmp.path(), &pid_file);
    let dummy_v = tmp.path().join("in.mp4");
    std::fs::write(&dummy_v, b"dummy").unwrap();
    let output_dir = tmp.path().join("out");
    std::fs::create_dir_all(&output_dir).unwrap();
    let output = output_dir.join("cancelled.mp4");

    let muxer = FfmpegMuxer::new(Some(wrapper));
    let mut fut = muxer.mux(MuxRequest {
        video: Some(dummy_v),
        audio: None,
        output: output.clone(),
        ..Default::default()
    });

    // Poll until the wrapper has started `exec ffmpeg` and written its PID + .part file.
    let pid: u32 = tokio::select! {
        res = &mut fut => panic!("slow ffmpeg wrapper exited unexpectedly early: {res:?}"),
        pid = async {
            for _ in 0..100 {
                if let Ok(content) = std::fs::read_to_string(&pid_file)
                    && let Ok(parsed) = content.trim().parse::<u32>()
                    && !list_part_files(&output_dir).is_empty()
                {
                    return parsed;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("timed out waiting for slow ffmpeg wrapper to start");
        } => pid,
    };

    assert!(
        is_process_alive(pid),
        "expected ffmpeg child {pid} to be alive before drop"
    );

    // Dropping the in-flight future must immediately kill the child and delete the .part file.
    drop(fut);

    // Give kernel a brief moment to complete process teardown if still finalizing.
    for _ in 0..20 {
        if !is_process_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        !is_process_alive(pid),
        "ffmpeg child process {pid} leaked after future cancellation"
    );
    assert!(!output.exists(), "output file must not exist after cancel");
    assert!(
        list_part_files(&output_dir).is_empty(),
        "stale .part file remained after cancellation"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn panic_unwind_kills_child_cleans_part_and_releases_workspace_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let pid_file = tmp.path().join("panic_ffmpeg.pid");
    let wrapper = create_slow_ffmpeg_wrapper(tmp.path(), &pid_file);
    let dummy_v = tmp.path().join("in.mp4");
    std::fs::write(&dummy_v, b"dummy").unwrap();
    let output_dir = tmp.path().join("out");
    std::fs::create_dir_all(&output_dir).unwrap();
    let output = output_dir.join("panicked.mp4");

    let ws_root = tmp.path().join("ws");
    std::fs::create_dir_all(&ws_root).unwrap();
    let ws = Workspace::new(ws_root.clone());

    let pid_file_clone = pid_file.clone();
    let output_dir_clone = output_dir.clone();
    let handle = tokio::spawn(async move {
        let _lock = ws.acquire_lock().expect("acquire workspace lock");
        let muxer = FfmpegMuxer::new(Some(wrapper));
        let mut fut = muxer.mux(MuxRequest {
            video: Some(dummy_v),
            audio: None,
            output,
            ..Default::default()
        });

        tokio::select! {
            res = &mut fut => panic!("wrapper exited early: {res:?}"),
            _ = async {
                for _ in 0..100 {
                    if std::fs::read_to_string(&pid_file_clone)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .is_some()
                        && !list_part_files(&output_dir_clone).is_empty()
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            } => {}
        }

        panic!("simulated panic while holding ffmpeg child and WorkspaceLock");
    });

    let join_err = handle.await.expect_err("task should panic");
    assert!(join_err.is_panic(), "expected panic unwind (not abort)");

    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("pid file written")
        .trim()
        .parse()
        .expect("valid pid");
    for _ in 0..20 {
        if !is_process_alive(pid) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        !is_process_alive(pid),
        "ffmpeg child {pid} leaked after panic unwind"
    );
    assert!(
        list_part_files(&output_dir).is_empty(),
        "stale .part file remained after panic unwind"
    );

    // WorkspaceLock must have been released during stack unwind.
    let ws2 = Workspace::new(ws_root);
    let _relock = ws2
        .acquire_lock()
        .expect("WorkspaceLock should be released after panic unwind");
}

fn ffprobe_stream_entries(path: &Path, entry: &str) -> Vec<String> {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            entry,
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(
        probe.status.success(),
        "ffprobe failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&probe.stderr)
    );
    String::from_utf8_lossy(&probe.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

#[tokio::test]
async fn real_ffmpeg_audio_only_formats_durl_vn_and_comment_tag_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let (video, audio) = common::generate_tiny_av_streams(tmp.path());
    let durl = common::generate_tiny_durl_mp4(tmp.path(), &video, &audio);
    let output_dir = tmp.path().join("out");
    std::fs::create_dir_all(&output_dir).unwrap();

    let muxer = FfmpegMuxer::new(None);

    // 1. Standard dual-stream MP4 with metadata_comment -> read_comment_tag roundtrip.
    let dual_out = output_dir.join("dual_tagged.mp4");
    let dual_tag = "fav:aid=170001;cid=279786";
    muxer
        .mux(MuxRequest {
            video: Some(video),
            audio: Some(audio.clone()),
            output: dual_out.clone(),
            metadata_comment: Some(dual_tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("dual mux with metadata_comment should succeed");
    assert_eq!(
        muxer.read_comment_tag(&dual_out).await.unwrap().as_deref(),
        Some(dual_tag)
    );

    // 2. DASH audio-only across all 5 AudioFormat variants: copy, m4a, mp3, flac, opus.
    let cases: &[(&str, AudioFormat, Option<&str>, &str, &str)] = &[
        (
            "audio_copy.m4a",
            AudioFormat::Copy,
            Some("mp4a.40.2"),
            "aac",
            "fav:aid=201;cid=301",
        ),
        (
            "audio_m4a_copy.m4a",
            AudioFormat::M4a,
            Some("mp4a.40.2"),
            "aac",
            "fav:aid=202;cid=302",
        ),
        (
            "audio_m4a_transcode.m4a",
            AudioFormat::M4a,
            None,
            "aac",
            "fav:aid=203;cid=303",
        ),
        (
            "audio_mp3.mp3",
            AudioFormat::Mp3,
            Some("mp4a.40.2"),
            "mp3",
            "fav:aid=204;cid=304",
        ),
        (
            "audio_flac.flac",
            AudioFormat::Flac,
            Some("mp4a.40.2"),
            "flac",
            "fav:aid=205;cid=305",
        ),
        (
            "audio_opus.opus",
            AudioFormat::Opus,
            Some("mp4a.40.2"),
            "opus",
            "fav:aid=206;cid=306",
        ),
    ];

    for (name, fmt, src_codec, expected_codec, tag) in cases {
        let out = output_dir.join(name);
        muxer
            .mux(MuxRequest {
                video: None,
                audio: Some(audio.clone()),
                output: out.clone(),
                audio_format: Some(*fmt),
                source_video_codec: None,
                source_audio_codec: src_codec.map(str::to_owned),
                metadata_comment: Some((*tag).to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("mux failed for {name}: {e:#}"));

        assert!(out.is_file(), "missing {name}");
        assert!(std::fs::metadata(&out).unwrap().len() > 0);
        let types = ffprobe_stream_entries(&out, "stream=codec_type");
        assert_eq!(types, vec!["audio"], "expected audio-only for {name}");
        let codecs = ffprobe_stream_entries(&out, "stream=codec_name");
        assert_eq!(
            codecs,
            vec![(*expected_codec).to_owned()],
            "unexpected codec for {name}"
        );
        assert_eq!(
            muxer.read_comment_tag(&out).await.unwrap().as_deref(),
            Some(*tag),
            "comment tag roundtrip failed for {name}"
        );
        if out.extension().and_then(|e| e.to_str()) == Some("m4a") {
            assert_moov_before_mdat(&out);
        }
    }

    // 3. Legacy `durl` dual-stream MP4 with `-vn` audio extraction (copy + mp3).
    for (name, fmt, expected_codec, tag) in [
        (
            "durl_copy.m4a",
            AudioFormat::Copy,
            "aac",
            "fav:aid=301;cid=401",
        ),
        (
            "durl_mp3.mp3",
            AudioFormat::Mp3,
            "mp3",
            "fav:aid=302;cid=402",
        ),
    ] {
        let out = output_dir.join(name);
        muxer
            .mux(MuxRequest {
                video: Some(durl.clone()),
                audio: None,
                output: out.clone(),
                audio_format: Some(fmt),
                source_video_codec: None,
                source_audio_codec: None,
                metadata_comment: Some(tag.to_owned()),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("durl -vn mux failed for {name}: {e:#}"));

        let types = ffprobe_stream_entries(&out, "stream=codec_type");
        assert_eq!(
            types,
            vec!["audio"],
            "durl -vn extraction must strip video stream for {name}"
        );
        let codecs = ffprobe_stream_entries(&out, "stream=codec_name");
        assert_eq!(codecs, vec![expected_codec.to_owned()]);
        assert_eq!(
            muxer.read_comment_tag(&out).await.unwrap().as_deref(),
            Some(tag)
        );
        if out.extension().and_then(|e| e.to_str()) == Some("m4a") {
            assert_moov_before_mdat(&out);
        }
    }

    assert!(
        list_part_files(&output_dir).is_empty(),
        "no stale .part files may remain"
    );
}

fn assert_moov_before_mdat(path: &Path) {
    let bytes = std::fs::read(path).expect("read muxed mp4");
    let mut offset = 0usize;
    let mut moov_pos: Option<usize> = None;
    let mut mdat_pos: Option<usize> = None;
    let mut has_moof = false;
    while offset + 8 <= bytes.len() {
        let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as u64;
        let box_type = &bytes[offset + 4..offset + 8];
        if box_type == b"moov" && moov_pos.is_none() {
            moov_pos = Some(offset);
        } else if box_type == b"mdat" && mdat_pos.is_none() {
            mdat_pos = Some(offset);
        } else if box_type == b"moof" {
            has_moof = true;
        }
        let header_step = match size {
            0 => break,
            1 => {
                if offset + 16 > bytes.len() {
                    break;
                }
                u64::from_be_bytes(bytes[offset + 8..offset + 16].try_into().unwrap())
            }
            n => n,
        };
        let min_size = if size == 1 { 16 } else { 8 };
        if header_step < min_size {
            break;
        }
        let next = offset.saturating_add(usize::try_from(header_step).unwrap_or(usize::MAX));
        if next <= offset {
            break;
        }
        offset = next;
    }
    assert!(
        !has_moof,
        "expected non-fragmented faststart container without moof box in {}",
        path.display()
    );
    let moov = moov_pos.unwrap_or_else(|| panic!("missing moov box in {}", path.display()));
    let mdat = mdat_pos.unwrap_or_else(|| panic!("missing mdat box in {}", path.display()));
    assert!(
        moov < mdat,
        "expected faststart moov ({moov}) before mdat ({mdat}) in {}",
        path.display()
    );
}

#[tokio::test]
async fn real_ffmpeg_hevc_mp4_sets_hvc1_tag_and_faststart_while_avc_keeps_avc1() {
    let tmp = tempfile::tempdir().unwrap();
    let (avc_in, audio) = common::generate_tiny_av_streams(tmp.path());
    let output_dir = tmp.path().join("out");
    std::fs::create_dir_all(&output_dir).unwrap();

    // Generate a tiny HEVC stream tagged as hev1 (matching Bilibili DASH).
    let hevc_in = tmp.path().join("in_hev1.mp4");
    let hevc_gen = Command::new("ffmpeg")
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
            "libx265",
            "-tag:v",
            "hev1",
        ])
        .arg(&hevc_in)
        .status()
        .expect("run ffmpeg to generate hev1 sample");
    assert!(hevc_gen.success(), "ffmpeg failed generating hev1 sample");
    assert_eq!(
        ffprobe_stream_entries(&hevc_in, "stream=codec_tag_string"),
        vec!["hev1"]
    );

    let muxer = FfmpegMuxer::new(None);
    let hevc_out = output_dir.join("out_hevc.mp4");
    let hevc_tag_comment = "fav:aid=71;cid=72";
    muxer
        .mux(MuxRequest {
            video: Some(hevc_in.clone()),
            audio: Some(audio.clone()),
            output: hevc_out.clone(),
            source_video_codec: Some("hev1.1.6.L120.90".to_owned()),
            metadata_comment: Some(hevc_tag_comment.to_owned()),
            ..Default::default()
        })
        .await
        .expect("HEVC MP4 mux should succeed");

    assert!(
        ffprobe_stream_entries(&hevc_out, "stream=codec_name")
            .iter()
            .any(|c| c == "hevc")
    );
    let hevc_tag = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_tag_string",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&hevc_out)
        .output()
        .expect("ffprobe hevc tag");
    assert!(hevc_tag.status.success());
    assert_eq!(String::from_utf8_lossy(&hevc_tag.stdout).trim(), "hvc1");
    assert_moov_before_mdat(&hevc_out);
    assert_eq!(
        muxer.read_comment_tag(&hevc_out).await.unwrap().as_deref(),
        Some(hevc_tag_comment)
    );

    // Mux the same HEVC stream to `.mov` and verify real QuickTime MOV (`-f mov`), `hvc1`,
    // `+faststart`, and comment roundtrip.
    let mov_out = output_dir.join("out_hevc.mov");
    let mov_comment = "fav:aid=73;cid=74";
    muxer
        .mux(MuxRequest {
            video: Some(hevc_in),
            audio: Some(audio.clone()),
            output: mov_out.clone(),
            source_video_codec: Some("hev1.1.6.L120.90".to_owned()),
            metadata_comment: Some(mov_comment.to_owned()),
            ..Default::default()
        })
        .await
        .expect("HEVC MOV mux should succeed");

    let mov_tag = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_tag_string",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&mov_out)
        .output()
        .expect("ffprobe mov hevc tag");
    assert!(mov_tag.status.success());
    assert_eq!(String::from_utf8_lossy(&mov_tag.stdout).trim(), "hvc1");

    let mov_brand = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format_tags=major_brand",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&mov_out)
        .output()
        .expect("ffprobe mov major_brand");
    assert!(mov_brand.status.success());
    assert_eq!(String::from_utf8_lossy(&mov_brand.stdout).trim(), "qt");
    assert_moov_before_mdat(&mov_out);
    assert_eq!(
        muxer.read_comment_tag(&mov_out).await.unwrap().as_deref(),
        Some(mov_comment)
    );

    // Reuse the H.264 stream from `common::generate_tiny_av_streams` and ensure AVC keeps `avc1`.
    let avc_out = output_dir.join("out_avc.mp4");
    muxer
        .mux(MuxRequest {
            video: Some(avc_in),
            audio: Some(audio),
            output: avc_out.clone(),
            source_video_codec: Some("avc1.640032".to_owned()),
            ..Default::default()
        })
        .await
        .expect("AVC mux should succeed");

    let avc_tag = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_tag_string",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(&avc_out)
        .output()
        .expect("ffprobe avc tag");
    assert!(avc_tag.status.success());
    assert_eq!(String::from_utf8_lossy(&avc_tag.stdout).trim(), "avc1");
    assert_moov_before_mdat(&avc_out);
}

#[tokio::test]
async fn real_ffmpeg_mux_and_ffprobe_handle_special_dash_and_punctuation_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let (video, audio) = common::generate_tiny_av_streams(tmp.path());
    let muxer = FfmpegMuxer::new(None);

    let dash_dir = tmp.path().join("-dash-dir");
    std::fs::create_dir_all(&dash_dir).unwrap();
    let dash_in = dash_dir.join("-in,sample.mp4");
    std::fs::copy(&video, &dash_in).unwrap();

    let dash_out = dash_dir.join("-out,result.mp4");
    let tag = "fav:aid=42;cid=99";
    muxer
        .mux(MuxRequest {
            video: Some(dash_in),
            audio: Some(audio.clone()),
            output: dash_out.clone(),
            metadata_comment: Some(tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("mux with leading dash and comma paths should succeed");
    assert!(dash_out.is_file());
    assert_eq!(
        muxer.read_comment_tag(&dash_out).await.unwrap().as_deref(),
        Some(tag)
    );

    #[cfg(unix)]
    {
        let proto_dir = tmp.path().join("proto:dir");
        std::fs::create_dir_all(&proto_dir).unwrap();
        let proto_out = proto_dir.join("-title:1,2.mp4");
        muxer
            .mux(MuxRequest {
                video: Some(video.clone()),
                audio: Some(audio.clone()),
                output: proto_out.clone(),
                metadata_comment: Some(tag.to_owned()),
                ..Default::default()
            })
            .await
            .expect("mux with colon/comma/dash path should succeed");
        assert!(proto_out.is_file());
        assert_eq!(
            muxer.read_comment_tag(&proto_out).await.unwrap().as_deref(),
            Some(tag)
        );
    }

    let safe_name =
        fav_bili::downloader::build_safe_filename(42, "-50℃ 标题", 1, "-P1", false, "mp4");
    let safe_out = dash_dir.join(&safe_name);
    muxer
        .mux(MuxRequest {
            video: Some(video),
            audio: Some(audio),
            output: safe_out.clone(),
            metadata_comment: Some(tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("mux with build_safe_filename dash title should succeed");
    assert!(safe_out.is_file());
    assert_eq!(
        muxer.read_comment_tag(&safe_out).await.unwrap().as_deref(),
        Some(tag)
    );
}

const RELATIVE_PATH_CHILD_ENV: &str = "FAV_RELATIVE_PATH_CHILD";

#[test]
fn real_ffmpeg_mux_and_ffprobe_handle_relative_special_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().expect("locate current integration test binary");
    let output = Command::new(exe)
        .current_dir(tmp.path())
        .env(RELATIVE_PATH_CHILD_ENV, "1")
        .args([
            "--exact",
            "real_ffmpeg_relative_special_paths_child",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .expect("spawn child test with isolated current_dir");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "relative special-path child test failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("test real_ffmpeg_relative_special_paths_child ... ok")
            && stdout.contains("1 passed"),
        "expected child test to execute and pass 1 test:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[ignore = "invoked by real_ffmpeg_mux_and_ffprobe_handle_relative_special_paths in an isolated TempDir"]
#[tokio::test]
async fn real_ffmpeg_relative_special_paths_child() {
    if std::env::var_os(RELATIVE_PATH_CHILD_ENV).is_none() {
        return;
    }

    let seed_dir = PathBuf::from("seed");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let (video, audio) = common::generate_tiny_av_streams(&seed_dir);
    let muxer = FfmpegMuxer::new(None);
    let tag = "fav:aid=42;cid=99";

    // 1. Bare relative leading-dash input & output (`-in.mp4`, `-aud.m4a` -> `-out.mp4`).
    let rel_dash_in = PathBuf::from("-in.mp4");
    let rel_dash_aud = PathBuf::from("-aud.m4a");
    let rel_dash_out = PathBuf::from("-out.mp4");
    std::fs::copy(&video, &rel_dash_in).unwrap();
    std::fs::copy(&audio, &rel_dash_aud).unwrap();
    muxer
        .mux(MuxRequest {
            video: Some(rel_dash_in.clone()),
            audio: Some(rel_dash_aud.clone()),
            output: rel_dash_out.clone(),
            metadata_comment: Some(tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("mux with bare relative leading-dash paths should succeed");
    assert!(rel_dash_out.is_file());
    assert_eq!(
        muxer
            .read_comment_tag(&rel_dash_out)
            .await
            .unwrap()
            .as_deref(),
        Some(tag)
    );

    // 2. Literal `-` filename (without `./`, ffmpeg/ffprobe interpret `-` as stdin).
    let literal_dash = PathBuf::from("-");
    let from_dash_out = PathBuf::from("from_dash.mp4");
    std::fs::copy(&video, &literal_dash).unwrap();
    muxer
        .mux(MuxRequest {
            video: Some(literal_dash.clone()),
            audio: Some(rel_dash_aud.clone()),
            output: from_dash_out.clone(),
            metadata_comment: Some(tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("mux with literal `-` video input should succeed");
    std::fs::copy(&from_dash_out, &literal_dash).unwrap();
    assert_eq!(
        muxer
            .read_comment_tag(&literal_dash)
            .await
            .unwrap()
            .as_deref(),
        Some(tag)
    );

    // 3. Relative leading-dash parent directory (`-dir/-out.mp4` -> `-dir/.fav-mux-...part`).
    let rel_dir_out = PathBuf::from("-dir/-out.mp4");
    muxer
        .mux(MuxRequest {
            video: Some(rel_dash_in),
            audio: Some(rel_dash_aud.clone()),
            output: rel_dir_out.clone(),
            metadata_comment: Some(tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("mux into relative `-dir/-out.mp4` should succeed");
    assert!(rel_dir_out.is_file());
    assert!(list_part_files(Path::new("-dir")).is_empty());
    assert_eq!(
        muxer
            .read_comment_tag(&rel_dir_out)
            .await
            .unwrap()
            .as_deref(),
        Some(tag)
    );

    // 4. Relative comma-protocol filename (`file,in.mp4` -> `file,dir/file,out.mp4`), which
    // triggers FFmpeg protocol option parsing on both Unix and Windows without `./` / `.\`.
    let rel_comma_in = PathBuf::from("file,in.mp4");
    let rel_comma_out = PathBuf::from("file,dir/file,out.mp4");
    std::fs::copy(&video, &rel_comma_in).unwrap();
    muxer
        .mux(MuxRequest {
            video: Some(rel_comma_in),
            audio: Some(rel_dash_aud.clone()),
            output: rel_comma_out.clone(),
            metadata_comment: Some(tag.to_owned()),
            ..Default::default()
        })
        .await
        .expect("mux with relative `file,in.mp4` / `file,dir/file,out.mp4` should succeed");
    assert!(rel_comma_out.is_file());
    assert_eq!(
        muxer
            .read_comment_tag(&rel_comma_out)
            .await
            .unwrap()
            .as_deref(),
        Some(tag)
    );

    // 5. Relative colon-protocol paths (`proto:dir/out.mp4`, `file:in.mp4`).
    #[cfg(unix)]
    {
        std::fs::create_dir_all("proto:dir").unwrap();
        let rel_proto_in = PathBuf::from("proto:dir/proto:in.mp4");
        let rel_proto_out = PathBuf::from("proto:dir/out.mp4");
        std::fs::copy(&video, &rel_proto_in).unwrap();
        muxer
            .mux(MuxRequest {
                video: Some(rel_proto_in),
                audio: Some(rel_dash_aud.clone()),
                output: rel_proto_out.clone(),
                metadata_comment: Some(tag.to_owned()),
                ..Default::default()
            })
            .await
            .expect("mux with relative `proto:dir/...` paths should succeed");
        assert!(rel_proto_out.is_file());
        assert_eq!(
            muxer
                .read_comment_tag(&rel_proto_out)
                .await
                .unwrap()
                .as_deref(),
            Some(tag)
        );

        let rel_file_proto_in = PathBuf::from("file:in.mp4");
        let rel_file_proto_out = PathBuf::from("file:out.mp4");
        std::fs::copy(&video, &rel_file_proto_in).unwrap();
        muxer
            .mux(MuxRequest {
                video: Some(rel_file_proto_in),
                audio: Some(rel_dash_aud),
                output: rel_file_proto_out.clone(),
                metadata_comment: Some(tag.to_owned()),
                ..Default::default()
            })
            .await
            .expect("mux with relative `file:in.mp4` / `file:out.mp4` should succeed");
        assert!(rel_file_proto_out.is_file());
        assert_eq!(
            muxer
                .read_comment_tag(&rel_file_proto_out)
                .await
                .unwrap()
                .as_deref(),
            Some(tag)
        );
    }
}
