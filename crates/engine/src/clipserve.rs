//! "Download a part of a video": the local server ffmpeg reads from.
//!
//! ffmpeg is pointed at an address on this computer only (127.0.0.1, behind a
//! token nobody can guess) and this server asks the site for exactly the
//! bytes ffmpeg wants, with the download's own headers / sign-in. ffmpeg
//! jumps to the part asked for and reads only that, so the rest of the video
//! is never downloaded.
//!
//! Only HEAD and GET are answered, with byte ranges when ffmpeg asks for
//! them. The file is never held in memory: every answer is streamed through
//! in small chunks, and the connection is closed after each answer.

use crate::model::RequestHeaders;
use anyhow::{Context, Result};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How much of one request (request line + headers) we are willing to read.
const MAX_REQUEST: usize = 64 * 1024;

/// State shared by every connection of one server.
struct Shared {
    client: reqwest::Client,
    remote_url: String,
    headers: RequestHeaders,
    user_agent: String,
    /// total size of the remote file, once any answer told us
    total_size: Mutex<Option<u64>>,
    /// the remote file's content type, once known
    content_type: Mutex<Option<String>>,
}

/// A running local range server. Dropping it (or calling [`ClipServer::stop`])
/// stops it listening; ffmpeg must be done with it by then.
pub struct ClipServer {
    base: String,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ClipServer {
    /// Start serving `remote_url` on 127.0.0.1, on a free port.
    ///
    /// Must be called from within a tokio runtime: the serving loop is a
    /// spawned task. `user_agent` is the program's own, used when
    /// `headers` carry none.
    pub fn start(
        client: reqwest::Client,
        remote_url: String,
        headers: RequestHeaders,
        user_agent: String,
    ) -> Result<ClipServer> {
        let token = make_token();
        // bind with the standard library so this function need not be async;
        // tokio takes the listener over from there
        let std_listener =
            std::net::TcpListener::bind("127.0.0.1:0").context("could not start the clip server")?;
        let port = std_listener
            .local_addr()
            .context("could not start the clip server")?
            .port();
        let listener =
            TcpListener::from_std(std_listener).context("could not start the clip server")?;
        let base = format!("http://127.0.0.1:{port}/{token}/video");
        let shared = Arc::new(Shared {
            client,
            remote_url,
            headers,
            user_agent,
            total_size: Mutex::new(None),
            content_type: Mutex::new(None),
        });
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let shared = shared.clone();
                        let token = token.clone();
                        tokio::spawn(async move {
                            let mut stream = stream;
                            let _ = handle(&mut stream, &shared, &token).await;
                        });
                    }
                    // the listener is gone (or refuses): stop serving
                    Err(_) => break,
                }
            }
        });
        Ok(ClipServer {
            base,
            task: Some(task),
        })
    }

    /// The address ffmpeg should read: `http://127.0.0.1:<port>/<token>/video`.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Stop listening. Connections already being served finish on their own.
    pub fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Drop for ClipServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// An unguessable path token: 32 hex characters hashed from the time, the
/// process and a counter, so two servers never share one and a program that
/// scans local ports cannot guess it.
fn make_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = DefaultHasher::new();
    nanos.hash(&mut h);
    std::process::id().hash(&mut h);
    n.hash(&mut h);
    let a = h.finish();
    let mut h = DefaultHasher::new();
    a.hash(&mut h);
    nanos.rotate_left(17).hash(&mut h);
    n.wrapping_mul(0x9e37_79b9_7f4a_7c15).hash(&mut h);
    let b = h.finish();
    format!("{a:016x}{b:016x}")
}

/// A `Range` value as ffmpeg sends it: `bytes=<start>-<end>` or
/// `bytes=<start>-`. Suffix ranges (`bytes=-500`) and multi-ranges are not
/// used by ffmpeg; they come back as None and the request is served whole.
fn parse_range(value: &str) -> Option<(u64, Option<u64>)> {
    let v = value.trim().strip_prefix("bytes=")?;
    let (a, b) = v.split_once('-')?;
    let a = a.trim();
    if a.is_empty() {
        return None;
    }
    let start: u64 = a.parse().ok()?;
    let b = b.trim();
    let end = if b.is_empty() {
        None
    } else {
        Some(b.parse().ok()?)
    };
    Some((start, end))
}

/// The total size in a `Content-Range` value ("bytes 0-0/12345"), if it
/// names one ("*" does not).
fn content_range_total(value: &str) -> Option<u64> {
    value.rsplit('/').next()?.trim().parse().ok()
}

fn cached<T: Clone>(slot: &Mutex<Option<T>>) -> Option<T> {
    slot.lock().ok().and_then(|g| g.clone())
}

fn store<T>(slot: &Mutex<Option<T>>, value: Option<T>) {
    if let Some(value) = value {
        if let Ok(mut g) = slot.lock() {
            *g = Some(value);
        }
    }
}

fn header_str(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// One status line + headers, then the connection closes.
async fn send_head(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    headers: &[(String, String)],
) -> Result<()> {
    let mut out = format!("HTTP/1.1 {code} {reason}\r\nConnection: close\r\n");
    for (k, v) in headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    stream.write_all(out.as_bytes()).await?;
    Ok(())
}

/// A short answer with no body.
async fn reply(stream: &mut TcpStream, code: u16, reason: &str) -> Result<()> {
    send_head(
        stream,
        code,
        reason,
        &[("Content-Length".into(), "0".into())],
    )
    .await
}

/// Read one request (up to the blank line). None = the peer went away
/// without asking anything.
async fn read_request(stream: &mut TcpStream) -> Result<Option<Vec<u8>>> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_REQUEST {
            return Ok(Some(buf));
        }
        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut chunk))
            .await
            .context("timed out reading the request")??;
        if n == 0 {
            return Ok(if buf.is_empty() { None } else { Some(buf) });
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn handle(stream: &mut TcpStream, shared: &Arc<Shared>, token: &str) -> Result<()> {
    // a small send buffer: ffmpeg reads steadily, and a big one only hides
    // stalls (it is also what the socket gives ffmpeg on the site's side)
    let _ = socket2::SockRef::from(&*stream).set_send_buffer_size(64 * 1024);
    let Some(raw) = read_request(stream).await? else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let (method, path) = match (parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(p), Some(v)) if v.starts_with("HTTP/") => (m, p),
        _ => return reply(stream, 400, "Bad Request").await,
    };
    if path != format!("/{token}/video") {
        return reply(stream, 404, "Not Found").await;
    }
    let mut range = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("range") {
                range = Some(value.trim().to_string());
            }
        }
    }
    match method {
        "HEAD" => head(stream, shared).await,
        "GET" => get(stream, shared, range.as_deref()).await,
        _ => reply(stream, 405, "Method Not Allowed").await,
    }
}

/// Ask the site about the file with a one-byte range: the answer names the
/// total size (Content-Range) or, when ranges are refused, the whole size.
async fn probe_size(shared: &Shared) -> Result<(Option<u64>, Option<String>)> {
    if let Some(size) = cached(&shared.total_size) {
        return Ok((Some(size), cached(&shared.content_type)));
    }
    let resp = crate::http::request(
        &shared.client,
        &shared.remote_url,
        &shared.headers,
        &shared.user_agent,
    )
    .header(reqwest::header::RANGE, "bytes=0-0")
    .send()
    .await
    .context("could not reach the video's site")?;
    let status = resp.status();
    if status != reqwest::StatusCode::OK && status != reqwest::StatusCode::PARTIAL_CONTENT {
        anyhow::bail!("the video's site answered {status}");
    }
    let ct = header_str(resp.headers(), "content-type");
    let size = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(content_range_total)
        .or_else(|| resp.content_length());
    store(&shared.total_size, size);
    store(&shared.content_type, ct.clone());
    Ok((size, ct))
}

async fn head(stream: &mut TcpStream, shared: &Arc<Shared>) -> Result<()> {
    match probe_size(shared).await {
        Ok((size, ct)) => {
            let mut headers = vec![("Accept-Ranges".to_string(), "bytes".to_string())];
            if let Some(size) = size {
                headers.push(("Content-Length".to_string(), size.to_string()));
            }
            if let Some(ct) = ct {
                headers.push(("Content-Type".to_string(), ct));
            }
            send_head(stream, 200, "OK", &headers).await
        }
        Err(_) => reply(stream, 502, "Bad Gateway").await,
    }
}

async fn get(stream: &mut TcpStream, shared: &Arc<Shared>, range: Option<&str>) -> Result<()> {
    let wanted = range.and_then(parse_range);
    if let Some((start, Some(end))) = wanted {
        if end < start {
            return reply(stream, 400, "Bad Request").await;
        }
    }
    let mut rb = crate::http::request(
        &shared.client,
        &shared.remote_url,
        &shared.headers,
        &shared.user_agent,
    );
    if let Some((start, end)) = wanted {
        let value = match end {
            Some(end) => format!("bytes={start}-{end}"),
            None => format!("bytes={start}-"),
        };
        rb = rb.header(reqwest::header::RANGE, value);
    }
    let mut resp = match rb.send().await {
        Ok(r) => r,
        Err(_) => return reply(stream, 502, "Bad Gateway").await,
    };
    let status = resp.status();
    let ct = header_str(resp.headers(), "content-type");
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        let cr = header_str(resp.headers(), "content-range");
        if let Some(cr) = &cr {
            store(&shared.total_size, content_range_total(cr));
        }
        store(&shared.content_type, ct.clone());
        let mut headers = Vec::new();
        if let Some(cr) = cr {
            headers.push(("Content-Range".to_string(), cr));
        }
        if let Some(len) = resp.content_length() {
            headers.push(("Content-Length".to_string(), len.to_string()));
        }
        if let Some(ct) = ct {
            headers.push(("Content-Type".to_string(), ct));
        }
        send_head(stream, 206, "Partial Content", &headers).await?;
        return stream_body(stream, &mut resp).await;
    }
    if status == reqwest::StatusCode::OK {
        store(&shared.total_size, resp.content_length());
        store(&shared.content_type, ct.clone());
        match wanted {
            // no range asked, or one starting at the first byte: the whole
            // body is the right answer either way
            None | Some((0, _)) => {
                let mut headers = Vec::new();
                if let Some(len) = resp.content_length() {
                    headers.push(("Content-Length".to_string(), len.to_string()));
                }
                if let Some(ct) = ct {
                    headers.push(("Content-Type".to_string(), ct));
                }
                send_head(stream, 200, "OK", &headers).await?;
                stream_body(stream, &mut resp).await
            }
            // the site ignored the range and sent the whole file, but ffmpeg
            // asked for a later part: there is no honest way to hand it over
            Some(_) => {
                let mut headers = vec![("Content-Length".to_string(), "0".to_string())];
                if let Some(total) = cached(&shared.total_size) {
                    headers.push(("Content-Range".to_string(), format!("bytes */{total}")));
                }
                send_head(stream, 416, "Range Not Satisfiable", &headers).await
            }
        }
    } else if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        let mut headers = vec![("Content-Length".to_string(), "0".to_string())];
        if let Some(cr) = header_str(resp.headers(), "content-range") {
            headers.push(("Content-Range".to_string(), cr));
        }
        send_head(stream, 416, "Range Not Satisfiable", &headers).await
    } else {
        // the site refused (403, 404, ...): hand the status on, with no body
        let reason = status.canonical_reason().unwrap_or("Error");
        reply(stream, status.as_u16(), reason).await
    }
}

/// Stream the site's answer through, chunk by chunk, never holding it all.
async fn stream_body(stream: &mut TcpStream, resp: &mut reqwest::Response) -> Result<()> {
    while let Some(chunk) = resp.chunk().await? {
        stream.write_all(&chunk).await?;
    }
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_is_32_hex_and_never_repeats() {
        let a = make_token();
        let b = make_token();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn ranges_parse() {
        assert_eq!(parse_range("bytes=10-20"), Some((10, Some(20))));
        assert_eq!(parse_range("bytes=10-"), Some((10, None)));
        assert_eq!(parse_range("bytes=0-0"), Some((0, Some(0))));
        assert_eq!(parse_range("bytes=-500"), None);
        assert_eq!(parse_range("bytes=0-1,5-6"), None);
        assert_eq!(parse_range("items=0-1"), None);
        assert_eq!(parse_range("bytes=x-y"), None);
    }

    #[test]
    fn content_range_totals() {
        assert_eq!(content_range_total("bytes 0-0/12345"), Some(12345));
        assert_eq!(content_range_total("bytes 100-199/12345"), Some(12345));
        assert_eq!(content_range_total("bytes */12345"), Some(12345));
        assert_eq!(content_range_total("bytes 0-0/*"), None);
        assert_eq!(content_range_total(""), None);
    }
}
