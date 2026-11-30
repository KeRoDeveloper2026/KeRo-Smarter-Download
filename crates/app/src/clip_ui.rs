//! "Download part of a video": the window over the engine's clip module.
//! A video on a site is served through the engine's local clip server, so
//! ffmpeg downloads only the wanted part; a file on this computer is cut
//! where it lies. The part lands in the download folder as its own file.

use crate::i18n::{t, tf};
use crate::open_window;
use crate::*;
use std::path::PathBuf;
use std::sync::Arc;
use swiftget_engine::clip::{ClipRequest, CutKind};
use swiftget_engine::clipserve::ClipServer;
use swiftget_engine::config::DEFAULT_USER_AGENT;
use swiftget_engine::filename;
use swiftget_engine::manager::Manager;
use swiftget_engine::model::RequestHeaders;
use swiftget_engine::mux;

/// "1:30", "1:02:03" or plain seconds ("90", "12.5") -> seconds.
/// None: not a time this window understands.
pub(crate) fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if !s.contains(':') {
        return s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
    }
    let mut total = 0.0f64;
    for (i, part) in s.split(':').enumerate() {
        if i > 2 {
            return None;
        }
        let v: f64 = part.parse().ok()?;
        if !v.is_finite() || v < 0.0 || (i > 0 && v >= 60.0) {
            return None;
        }
        total = total * 60.0 + v;
    }
    Some(total)
}

/// Tasks > Download part of a video…
pub(crate) fn open(ui: &Ui) {
    let Some(d) = ui.clip.upgrade() else {
        return;
    };
    if !d.window().is_visible() {
        d.set_message(SharedString::new());
        d.set_message_error(false);
    }
    open_window!(d);
}

/// The window's "Cut the part" button.
pub(crate) fn run_cut(ui: &Ui) {
    let Some(d) = ui.clip.upgrade() else {
        return;
    };
    let url = d.get_url().trim().to_string();
    if url.is_empty() {
        d.set_message_error(true);
        d.set_message(t("Paste the video's address first.").into());
        return;
    }
    let (Some(from), Some(to)) = (parse_time(&d.get_from_text()), parse_time(&d.get_to_text()))
    else {
        d.set_message_error(true);
        d.set_message(t("Write the start and end like 1:30 and 2:45.").into());
        return;
    };
    if to <= from {
        d.set_message_error(true);
        d.set_message(t("The end must be after the start.").into());
        return;
    }
    let Some(ffmpeg) = mux::find_ffmpeg() else {
        d.set_message_error(true);
        d.set_message(
            t("The ffmpeg tool is missing; the program restores it when it starts.").into(),
        );
        return;
    };
    let audio_only = d.get_audio_only();
    let kind = if audio_only || d.get_exact() {
        CutKind::Exact
    } else {
        CutKind::Quick
    };
    // the part's own file in the download folder, never overwriting one
    let stem = if PathBuf::from(&url).is_file() {
        PathBuf::from(&url)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
    } else {
        filename::from_url(&url).map(|n| filename::split_ext(&n).0.to_string())
    }
    .filter(|s| !s.trim().is_empty())
    .unwrap_or_else(|| "video".to_string());
    let dir = ui.ctx.mgr.settings().download_dir;
    let name = filename::unique_name(
        &dir,
        &format!("{stem}-clip.{}", if audio_only { "m4a" } else { "mp4" }),
    );
    let output = dir.join(&name);
    d.set_busy(true);
    d.set_message_error(false);
    d.set_message(t("Working…").into());
    let weak = d.as_weak();
    let mgr = ui.ctx.mgr.clone();
    ui.ctx.rt.spawn(async move {
        let job = CutJob {
            url,
            ffmpeg,
            from,
            to,
            kind,
            audio_only,
            output: output.clone(),
        };
        let result = cut_task(mgr, job).await;
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(d) = weak.upgrade() {
                d.set_busy(false);
                match result {
                    Ok(()) => {
                        d.set_message_error(false);
                        d.set_message(tf("Saved: {}", &[&output.display().to_string()]).into());
                    }
                    Err(e) => {
                        d.set_message_error(true);
                        d.set_message(
                            tf("Could not cut the part: {}", &[&format!("{e:#}")]).into(),
                        );
                    }
                }
            }
        });
    });
}

/// Everything one clip cut needs, bundled for the worker.
struct CutJob {
    url: String,
    ffmpeg: PathBuf,
    from: f64,
    to: f64,
    kind: CutKind,
    audio_only: bool,
    output: PathBuf,
}

/// Serve a remote video locally (only while the cut runs), then cut.
async fn cut_task(mgr: Arc<Manager>, job: CutJob) -> anyhow::Result<()> {
    let CutJob {
        url,
        ffmpeg,
        from,
        to,
        kind,
        audio_only,
        output,
    } = job;
    let local = PathBuf::from(&url);
    let (input, _server) = if local.is_file() {
        (url, None)
    } else {
        let server = ClipServer::start(
            mgr.client(),
            url,
            RequestHeaders::default(),
            DEFAULT_USER_AGENT.to_string(),
        )?;
        (server.base_url().to_string(), Some(server))
    };
    swiftget_engine::clip::cut(&ClipRequest {
        ffmpeg,
        input,
        from_secs: from,
        to_secs: to,
        kind,
        audio_only,
        output,
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::parse_time;

    #[test]
    fn times_parse() {
        assert_eq!(parse_time("90"), Some(90.0));
        assert_eq!(parse_time("12.5"), Some(12.5));
        assert_eq!(parse_time("1:30"), Some(90.0));
        assert_eq!(parse_time("0:10"), Some(10.0));
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        assert_eq!(parse_time(" 2:00 "), Some(120.0));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("abc"), None);
        assert_eq!(parse_time("1:90"), None);
        assert_eq!(parse_time("-5"), None);
        assert_eq!(parse_time("1:2:3:4"), None);
    }
}
