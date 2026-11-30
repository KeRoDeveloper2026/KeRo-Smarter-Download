//! "Download a part of a video": ffmpeg cuts the part out, either from a
//! local file or from our own address of the site's video (clipserve), so
//! only that part is downloaded.
//!
//! Two kinds of cut:
//! * quick (the usual one): nothing is made again, it takes seconds and
//!   keeps the quality as it is, but a video can only start on a whole
//!   picture, so the part may start a second or two before the time asked;
//! * exact: the picture is made again (H.264) and the part starts on the
//!   very second asked. Slower, and it works the processor.
//!
//! Sound alone is always cut on the very second asked.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use std::process::Stdio;

/// How the part is cut out (see the module text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutKind {
    /// stream copy: fast, may start a little early (previous keyframe)
    Quick,
    /// re-encode: starts on the exact second asked
    Exact,
}

/// One clip to cut: `input` is a local path or the clip server's address,
/// the part runs from `from_secs` to `to_secs` (seconds, fractions allowed).
#[derive(Debug, Clone)]
pub struct ClipRequest {
    /// the ffmpeg program to run (see mux::find_ffmpeg)
    pub ffmpeg: PathBuf,
    pub input: String,
    pub from_secs: f64,
    pub to_secs: f64,
    pub kind: CutKind,
    /// sound only: cut on the exact second whatever `kind` says
    pub audio_only: bool,
    pub output: PathBuf,
}

impl ClipRequest {
    /// Length of the part in seconds. Only a length when the request is
    /// valid; `cut` refuses anything that is not (see `validate`).
    pub fn duration(&self) -> f64 {
        self.to_secs - self.from_secs
    }

    fn validate(&self) -> Result<()> {
        // NaN is refused explicitly, then plain range checks apply
        if self.from_secs.is_nan()
            || self.to_secs.is_nan()
            || self.from_secs < 0.0
            || self.to_secs <= self.from_secs
        {
            bail!(
                "a clip needs a start at 0 or later and an end after it (got {} to {})",
                fmt_secs(self.from_secs),
                fmt_secs(self.to_secs)
            );
        }
        Ok(())
    }
}

/// Seconds the way ffmpeg likes them: at most 3 decimals, no trailing zeros
/// ("90", "1.5", "2.25").
fn fmt_secs(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// The ffmpeg command line for a request, without running anything: kept
/// separate so the exact wording is unit-tested.
pub fn ffmpeg_args(req: &ClipRequest) -> Vec<String> {
    let from = fmt_secs(req.from_secs);
    let dur = fmt_secs(req.duration());
    let output = req.output.to_string_lossy().into_owned();
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-y"]
        .iter()
        .copied()
        .map(str::to_string)
        .collect();
    if req.audio_only {
        // seek after the input: sample-accurate, the kind makes no difference
        args.push("-i".into());
        args.push(req.input.clone());
        args.push("-ss".into());
        args.push(from);
        args.push("-t".into());
        args.push(dur);
        args.push("-vn".into());
        let mp3 = req
            .output
            .extension()
            .map(|e| e.eq_ignore_ascii_case("mp3"))
            .unwrap_or(false);
        if mp3 {
            args.push("-c:a".into());
            args.push("libmp3lame".into());
            args.push("-q:a".into());
            args.push("2".into());
        } else {
            args.push("-c:a".into());
            args.push("aac".into());
        }
        args.push(output);
        return args;
    }
    match req.kind {
        CutKind::Quick => {
            // seek before the input: ffmpeg jumps to the keyframe at or
            // before the start and copies the packets from there
            args.push("-ss".into());
            args.push(from);
            args.push("-i".into());
            args.push(req.input.clone());
            args.push("-t".into());
            args.push(dur);
            args.push("-c".into());
            args.push("copy".into());
            args.push("-avoid_negative_ts".into());
            args.push("make_zero".into());
        }
        CutKind::Exact => {
            // seek after the input: frames are decoded, so the cut lands on
            // the very second asked (and is re-encoded)
            args.push("-i".into());
            args.push(req.input.clone());
            args.push("-ss".into());
            args.push(from);
            args.push("-t".into());
            args.push(dur);
            args.push("-c:v".into());
            args.push("libx264".into());
            args.push("-preset".into());
            args.push("veryfast".into());
            args.push("-c:a".into());
            args.push("aac".into());
        }
    }
    args.push(output);
    args
}

/// Cut the part out. Runs ffmpeg and waits for it; a refusal (bad times)
/// happens before ffmpeg is even started.
pub async fn cut(req: &ClipRequest) -> Result<()> {
    req.validate()?;
    let ffmpeg = req.ffmpeg.clone();
    let args = ffmpeg_args(req);
    // a blocking wait on an outside program, like the mux module's calls:
    // the engine's tokio is not built with its "process" feature
    let out = tokio::task::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(&ffmpeg);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // no console window flashing up over the program (Windows)
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.output()
    })
    .await
    .context("the ffmpeg task failed")?
    .context("could not start ffmpeg")?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail = tail_chars(err.trim_end(), 500);
        bail!("ffmpeg could not cut the clip: {tail}");
    }
    Ok(())
}

/// The last `n` characters of a text (never splitting a character in two).
fn tail_chars(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut idx = s.len() - n;
    while !s.is_char_boundary(idx) {
        idx += 1;
    }
    &s[idx..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(kind: CutKind, audio_only: bool, output: &str) -> ClipRequest {
        ClipRequest {
            ffmpeg: PathBuf::from("ffmpeg"),
            input: "http://127.0.0.1:9/t/video".into(),
            from_secs: 90.0,
            to_secs: 150.0,
            kind,
            audio_only,
            output: PathBuf::from(output),
        }
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().copied().map(str::to_string).collect()
    }

    #[test]
    fn duration_is_to_minus_from() {
        assert_eq!(req(CutKind::Quick, false, "o.mp4").duration(), 60.0);
    }

    #[test]
    fn quick_cut_copies_the_stream() {
        assert_eq!(
            ffmpeg_args(&req(CutKind::Quick, false, "out.mp4")),
            strings(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-ss",
                "90",
                "-i",
                "http://127.0.0.1:9/t/video",
                "-t",
                "60",
                "-c",
                "copy",
                "-avoid_negative_ts",
                "make_zero",
                "out.mp4",
            ])
        );
    }

    #[test]
    fn exact_cut_reencodes_on_the_second() {
        assert_eq!(
            ffmpeg_args(&req(CutKind::Exact, false, "out.mp4")),
            strings(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-i",
                "http://127.0.0.1:9/t/video",
                "-ss",
                "90",
                "-t",
                "60",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-c:a",
                "aac",
                "out.mp4",
            ])
        );
    }

    #[test]
    fn audio_cut_is_exact_and_mp3_when_named_so() {
        let mut r = req(CutKind::Quick, true, "song.mp3");
        r.from_secs = 1.5;
        r.to_secs = 3.75;
        assert_eq!(
            ffmpeg_args(&r),
            strings(&[
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-i",
                "http://127.0.0.1:9/t/video",
                "-ss",
                "1.5",
                "-t",
                "2.25",
                "-vn",
                "-c:a",
                "libmp3lame",
                "-q:a",
                "2",
                "song.mp3",
            ])
        );
    }

    #[test]
    fn audio_cut_is_aac_for_other_names() {
        // the kind makes no difference for sound alone
        let r = req(CutKind::Exact, true, "song.m4a");
        let args = ffmpeg_args(&r);
        let tail: Vec<&str> = args[args.len() - 3..].iter().map(String::as_str).collect();
        assert_eq!(tail, ["-c:a", "aac", "song.m4a"]);
        assert!(args.iter().any(|a| a == "-vn"));
    }

    #[test]
    fn seconds_drop_trailing_zeros() {
        let mut r = req(CutKind::Exact, false, "o.mp4");
        r.from_secs = 12.340;
        r.to_secs = 12.5;
        let args = ffmpeg_args(&r);
        let at = args.iter().position(|a| a == "-ss").unwrap();
        assert_eq!(args[at + 1], "12.34");
        let at = args.iter().position(|a| a == "-t").unwrap();
        assert_eq!(args[at + 1], "0.16");
    }

    #[tokio::test]
    async fn bad_times_are_refused_before_ffmpeg() {
        for (from, to) in [(5.0, 5.0), (7.0, 3.0), (-1.0, 4.0), (f64::NAN, 4.0)] {
            let mut r = req(CutKind::Quick, false, "o.mp4");
            r.from_secs = from;
            r.to_secs = to;
            assert!(cut(&r).await.is_err(), "from={from} to={to} must fail");
        }
    }
}
