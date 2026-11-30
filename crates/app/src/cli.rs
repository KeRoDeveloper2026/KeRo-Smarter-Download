//! The command line: other programs and scripts hand downloads over.
//!
//! ```text
//! KeRoDownload.exe /d <address> [/p <folder>] [/f <file name>] [/a] [/s]
//!   /d  the address to download (http, https, ftp, ftps, a magnet: link
//!       or a .torrent file)
//!   /p  the folder to save it in
//!   /f  the file name to save it under
//!   /a  only put it in the main queue, do not start it
//!   /s  silent: do not bring the window forward
//! ```
//!
//! `--download <address>` means the same as /d, the switches are not case
//! sensitive, the value of /d, /p and /f may be glued on after a colon
//! (/d:<address>), and a lone address as the first argument works too.
//! Unknown switches are ignored: a caller written for a newer program
//! must not break this one. With no address there is no request, and
//! parse returns None (the program then just opens, as if started from
//! its icon).

use std::path::PathBuf;

/// One download handed over on the command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliRequest {
    /// The address to download: a URL, a magnet: link or a .torrent path.
    pub url: String,
    /// /p: the folder to save in; None keeps the program's own choice.
    pub folder: Option<PathBuf>,
    /// /f: the file name to save under; None keeps the server's name.
    pub name: Option<String>,
    /// /a: only put it in the main queue, do not start it.
    pub queue_only: bool,
    /// /s: do not bring the window forward.
    pub silent: bool,
}

/// Does `s` look like something the program can download when it stands
/// alone as an argument?
fn looks_like_target(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    s.contains("://") || low.starts_with("magnet:") || low.ends_with(".torrent")
}

/// The value glued onto a switch (`/d:<value>`), if `arg` is that switch.
/// `low` is `arg` lowercased; the switch itself is plain ASCII, so the
/// byte offset is the same in both.
fn glued<'a>(low: &str, arg: &'a str, switch: &str) -> Option<&'a str> {
    if low.starts_with(switch) {
        Some(&arg[switch.len()..])
    } else {
        None
    }
}

/// Read the arguments (without the program's own name) into a request.
pub fn parse(args: &[String]) -> Option<CliRequest> {
    let mut req = CliRequest {
        url: String::new(),
        folder: None,
        name: None,
        queue_only: false,
        silent: false,
    };
    // Only the first argument that is not a switch (or a switch's value)
    // may be the address itself.
    let mut first_positional = true;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let low = arg.to_ascii_lowercase();
        i += 1;
        if let Some(v) = glued(&low, arg, "/d:") {
            if !v.is_empty() {
                req.url = v.to_string();
            }
        } else if let Some(v) = glued(&low, arg, "/p:") {
            if !v.is_empty() {
                req.folder = Some(PathBuf::from(v));
            }
        } else if let Some(v) = glued(&low, arg, "/f:") {
            if !v.is_empty() {
                req.name = Some(v.to_string());
            }
        } else if let Some(v) = glued(&low, arg, "--download=") {
            if !v.is_empty() {
                req.url = v.to_string();
            }
        } else if low == "/d" || low == "--download" {
            if let Some(v) = args.get(i) {
                req.url = v.clone();
                i += 1;
            }
        } else if low == "/p" {
            if let Some(v) = args.get(i) {
                req.folder = Some(PathBuf::from(v));
                i += 1;
            }
        } else if low == "/f" {
            if let Some(v) = args.get(i) {
                req.name = Some(v.clone());
                i += 1;
            }
        } else if low == "/a" {
            req.queue_only = true;
        } else if low == "/s" {
            req.silent = true;
        } else if arg.starts_with('/') || arg.starts_with('-') {
            // An unknown switch: ignored on purpose, never fatal.
        } else {
            if first_positional && req.url.is_empty() && looks_like_target(arg) {
                req.url = arg.clone();
            }
            first_positional = false;
        }
    }

    if req.url.is_empty() {
        None
    } else {
        Some(req)
    }
}

/// Hand the request to the instance that is already running, through the
/// same local API the browser add-in uses. That API cannot be told a folder
/// or "queue only", so the running instance files the download by its own
/// rules; the name is passed along. True when it accepted the download.
pub fn forward_to_running(port: u16, req: &CliRequest) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect_timeout(
        &([127, 0, 0, 1], port).into(),
        std::time::Duration::from_millis(800),
    ) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let body = serde_json::json!({
        "url": req.url,
        "file_name": req.name,
    })
    .to_string();
    let http = format!(
        "POST /add HTTP/1.1\r\nHost: 127.0.0.1\r\nX-SwiftGet: 1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    if s.write_all(http.as_bytes()).is_err() {
        return false;
    }
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    buf.contains("KeRo") || buf.starts_with("HTTP/1.1 200")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn full_switch_set() {
        let r = parse(&args(&[
            "/d",
            "https://example.com/file.zip",
            "/p",
            r"D:\Downloads",
            "/f",
            "file.zip",
            "/a",
            "/s",
        ]))
        .expect("a request");
        assert_eq!(r.url, "https://example.com/file.zip");
        assert_eq!(r.folder, Some(PathBuf::from(r"D:\Downloads")));
        assert_eq!(r.name, Some("file.zip".to_string()));
        assert!(r.queue_only);
        assert!(r.silent);
    }

    #[test]
    fn colon_forms_and_case_do_not_matter() {
        let r = parse(&args(&[
            "/D:https://example.com/a.iso",
            r"/P:C:\Tmp",
            "/F:a.iso",
            "/A",
        ]))
        .expect("a request");
        assert_eq!(r.url, "https://example.com/a.iso");
        assert_eq!(r.folder, Some(PathBuf::from(r"C:\Tmp")));
        assert_eq!(r.name, Some("a.iso".to_string()));
        assert!(r.queue_only);
        assert!(!r.silent);
    }

    #[test]
    fn long_download_switch() {
        let r = parse(&args(&["--download", "https://example.com/x.bin"]))
            .expect("a request");
        assert_eq!(r.url, "https://example.com/x.bin");
        let r = parse(&args(&["--download=https://example.com/y.bin"]))
            .expect("a request");
        assert_eq!(r.url, "https://example.com/y.bin");
    }

    #[test]
    fn bare_url_as_first_argument() {
        let r = parse(&args(&["https://example.com/movie.mp4"])).expect("a request");
        assert_eq!(r.url, "https://example.com/movie.mp4");
        assert_eq!(r.folder, None);
        assert_eq!(r.name, None);
        assert!(!r.queue_only);
        assert!(!r.silent);
    }

    #[test]
    fn bare_torrent_path_as_first_argument() {
        let r = parse(&args(&[r"C:\Users\kero\film.torrent"])).expect("a request");
        assert_eq!(r.url, r"C:\Users\kero\film.torrent");
    }

    #[test]
    fn magnet_link_with_and_without_switch() {
        let magnet = "magnet:?xt=urn:btih:0123456789abcdef&dn=film";
        let r = parse(&args(&["/d", magnet])).expect("a request");
        assert_eq!(r.url, magnet);
        let r = parse(&args(&[magnet])).expect("a request");
        assert_eq!(r.url, magnet);
    }

    #[test]
    fn no_download_argument_is_none() {
        assert!(parse(&[]).is_none());
        assert!(parse(&args(&["/a", "/s"])).is_none());
        assert!(parse(&args(&["/p", r"C:\Tmp"])).is_none());
        assert!(parse(&args(&["/d"])).is_none());
        assert!(parse(&args(&["justaword"])).is_none());
    }

    #[test]
    fn unknown_switches_are_ignored() {
        let r = parse(&args(&[
            "/x",
            "--verbose",
            "/d",
            "https://example.com/z",
            "/future",
        ]))
        .expect("a request");
        assert_eq!(r.url, "https://example.com/z");
        assert!(!r.queue_only);
        assert!(!r.silent);
    }
}
