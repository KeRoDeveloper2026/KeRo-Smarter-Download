//! kero-host: the small helper a browser starts to talk to KeRo Smarter
//! Download ("native messaging"). The browser writes framed JSON to this
//! program's standard input — a little-endian u32 length, then that many
//! bytes of UTF-8 JSON — and every frame is handed to the program's local
//! API (POST http://127.0.0.1:<port>/api) and the API's answer is framed
//! back to the browser.
//!
//! The port is not fixed: it is read from a small config file,
//! {"api_port": N}, looked up in this order:
//!   1. the path in the KERO_HOST_CONFIG environment variable,
//!   2. kero-host.json next to this executable,
//!   3. %APPDATA%\KeRo\KeRoDownload\data\host.json — the file the program
//!      itself writes when it installs this helper.
//!
//! Nothing here may die on a bad message: a failure at any step is
//! answered with a framed {"ok":false,"error":"..."} and the loop goes
//! on, because a helper that vanishes mid-conversation leaves the
//! browser extension with nothing at all.

use anyhow::{anyhow, bail, Context};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

/// The largest frame either side may send: 1 MiB, the native messaging
/// limit browsers enforce in the other direction too.
pub const MAX_FRAME: usize = 1024 * 1024;

/// Read one frame: a little-endian u32 length and that many bytes.
/// Ok(None) is a clean end of stream before a new frame — the browser
/// closed the pipe. A frame cut short, or one over MAX_FRAME, is an
/// error: nothing after it could be trusted to line up again.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut first = [0u8; 1];
    match r.read(&mut first) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(e) => return Err(e),
    }
    let mut rest = [0u8; 3];
    r.read_exact(&mut rest)?;
    let len = u32::from_le_bytes([first[0], rest[0], rest[1], rest[2]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a frame of {len} bytes is over the {MAX_FRAME} byte limit"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(Some(buf))
}

/// Write one frame: the little-endian u32 length, then the bytes, then a
/// flush — the browser reads answers one frame at a time.
pub fn write_frame(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the answer is too large to frame",
        )
    })?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

/// Where the config file is, following the order in the module text.
fn config_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("KERO_HOST_CONFIG") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let next = exe.with_file_name("kero-host.json");
        if next.exists() {
            return Some(next);
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        if !appdata.is_empty() {
            return Some(
                PathBuf::from(appdata)
                    .join("KeRo")
                    .join("KeRoDownload")
                    .join("data")
                    .join("host.json"),
            );
        }
    }
    None
}

/// The API port from the config file.
fn api_port() -> anyhow::Result<u16> {
    let path = config_path().ok_or_else(|| anyhow!("no host config file found"))?;
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("could not read {}", path.display()))?;
    let v: serde_json::Value =
        serde_json::from_str(&text).with_context(|| format!("{} is not JSON", path.display()))?;
    let port = v
        .get("api_port")
        .and_then(|p| p.as_u64())
        .ok_or_else(|| anyhow!("no api_port in {}", path.display()))?;
    u16::try_from(port).map_err(|_| anyhow!("api_port {port} is out of range"))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Undo chunked transfer encoding (the program's API does not use it,
/// but a proxy between us and it might).
fn dechunk(mut b: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = find(b, b"\r\n").ok_or_else(|| anyhow!("a chunk without an end"))?;
        let size_text = String::from_utf8_lossy(&b[..eol]);
        let size_text = size_text.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| anyhow!("a chunk with a bad size"))?;
        b = &b[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        if b.len() < size + 2 {
            bail!("a chunk cut short");
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

/// POST one browser message to the program's API and return the body of
/// its answer. A plain HTTP/1.1 request over a TcpStream is all it
/// takes: the API is on this computer, and Connection: close makes the
/// end of the answer the end of the stream.
fn post_to_app(port: u16, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("the program is not answering on port {port}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let head = format!(
        "POST /api HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split =
        find(&raw, b"\r\n\r\n").ok_or_else(|| anyhow!("the program's answer is not HTTP"))?;
    let head_text = String::from_utf8_lossy(&raw[..split]).into_owned();
    if !head_text.starts_with("HTTP/") {
        bail!("the program's answer is not HTTP");
    }
    let body = &raw[split + 4..];
    if head_text
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        return dechunk(body);
    }
    Ok(body.to_vec())
}

/// One browser message in, the API's answer out.
fn handle(msg: &[u8]) -> anyhow::Result<Vec<u8>> {
    post_to_app(api_port()?, msg)
}

/// The framed answer for a failure: never silence, never death.
fn error_frame(e: &anyhow::Error) -> Vec<u8> {
    serde_json::json!({ "ok": false, "error": format!("{e:#}") })
        .to_string()
        .into_bytes()
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut input = stdin.lock();
    let mut output = stdout.lock();
    loop {
        match read_frame(&mut input) {
            Ok(Some(msg)) => {
                let answer = handle(&msg).unwrap_or_else(|e| error_frame(&e));
                if write_frame(&mut output, &answer).is_err() {
                    break; // the browser is gone
                }
            }
            // A clean end, or a stream too broken to trust: either way
            // there is nothing more to answer.
            Ok(None) => break,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frame_round_trip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"{\"a\":1}").unwrap();
        write_frame(&mut buf, b"second").unwrap();
        write_frame(&mut buf, b"").unwrap();
        let mut cursor = Cursor::new(buf);
        assert_eq!(
            read_frame(&mut cursor).unwrap(),
            Some(b"{\"a\":1}".to_vec())
        );
        assert_eq!(read_frame(&mut cursor).unwrap(), Some(b"second".to_vec()));
        assert_eq!(read_frame(&mut cursor).unwrap(), Some(Vec::new()));
        assert_eq!(read_frame(&mut cursor).unwrap(), None);
    }

    #[test]
    fn empty_stream_is_a_clean_end() {
        let mut cursor = Cursor::new(Vec::new());
        assert_eq!(read_frame(&mut cursor).unwrap(), None);
    }

    #[test]
    fn truncated_payload_is_an_error() {
        let mut data = Vec::new();
        data.extend_from_slice(&10u32.to_le_bytes());
        data.extend_from_slice(b"abc");
        assert!(read_frame(&mut Cursor::new(data)).is_err());
    }

    #[test]
    fn truncated_header_is_an_error() {
        assert!(read_frame(&mut Cursor::new(vec![5u8, 0])).is_err());
    }

    #[test]
    fn oversized_frame_is_an_error() {
        let mut data = Vec::new();
        data.extend_from_slice(&((MAX_FRAME as u32 + 1).to_le_bytes()));
        data.extend_from_slice(b"x");
        assert!(read_frame(&mut Cursor::new(data)).is_err());
    }

    #[test]
    fn written_frame_is_length_then_bytes() {
        let mut buf = Vec::new();
        write_frame(&mut buf, b"hi").unwrap();
        assert_eq!(buf, vec![2, 0, 0, 0, b'h', b'i']);
    }

    #[test]
    fn dechunk_joins_the_pieces() {
        let raw = b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        assert_eq!(dechunk(raw).unwrap(), b"Wikipedia".to_vec());
    }
}
