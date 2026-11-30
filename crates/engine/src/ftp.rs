//! Files on FTP servers (ftp://) and FTP over TLS (ftps://): the size and
//! date are asked first, then the file comes down in parts on several
//! connections when the server lets a transfer restart in the middle
//! ("REST"), like the HTTP downloads.
//!
//! ftp:// is plain FTP on port 21; when the server offers "AUTH TLS" the
//! connection is upgraded to TLS before anything private is sent. ftps://
//! is TLS from the first byte (port 990), or "AUTH TLS" on port 21. TLS
//! data connections are protected too ("PBSZ 0" + "PROT P").
//!
//! Every worker owns one control connection and opens a passive data
//! connection per segment, in the same shape as `http_download`: the
//! segment table is shared, bytes are written at their offsets, and a
//! dropped connection is retried from where the segment stopped.

use crate::fileio::{make_sparse, write_at};
use crate::http::{reconnect_delay, NetDrop, Progress};
use crate::http_download::Cancelled;
use crate::limiter::SpeedLimiter;
use crate::model::{DownloadKind, ProbeResult};
use crate::segments::{self, Segment};
use anyhow::{anyhow, bail, Context};
use std::fs::{File, OpenOptions};
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio_native_tls::TlsStream;
use tokio_util::sync::CancellationToken;

/// Smallest piece `segments::plan` may cut when a download starts.
const PLAN_MIN_SEGMENT: u64 = 1024 * 1024;
/// Smallest piece a busy segment may be split into (see segments.rs).
const MIN_SPLIT: u64 = 256 * 1024;
/// How long a server may take to accept a connection / start answering.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a control reply may take (the final one of a transfer too).
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// No bytes on a data connection for this long: the connection is dead.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Failures in a row (without progress) before a segment gives up.
const MAX_ATTEMPTS: u32 = 5;
const CHUNK: usize = 64 * 1024;

pub fn is_ftp(url: &str) -> bool {
    let b = url.as_bytes();
    let has = |p: &[u8]| b.len() >= p.len() && b[..p.len()].eq_ignore_ascii_case(p);
    has(b"ftp://") || has(b"ftps://")
}

/// The server answered with an error code. The text is the server's own
/// words; it never contains the password (we never send it back).
#[derive(Debug)]
pub struct FtpStatus {
    pub code: u16,
    pub text: String,
}
impl std::fmt::Display for FtpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the server answered {}: {}", self.code, self.text.trim())
    }
}
impl std::error::Error for FtpStatus {}

fn status_of(e: &anyhow::Error) -> Option<u16> {
    e.chain()
        .find_map(|c| c.downcast_ref::<FtpStatus>().map(|s| s.code))
}

// ---------------------------------------------------------------------------
// The address

#[derive(Debug, Clone, PartialEq)]
struct Parsed {
    ftps: bool,
    host: String,
    port: u16,
    /// TLS from the first byte (ftps, except on port 21)
    implicit_tls: bool,
    user: Option<String>,
    pass: Option<String>,
    /// percent-decoded path of the file, as sent to the server
    path: String,
}

fn parse_url(raw: &str) -> anyhow::Result<Parsed> {
    let u = url::Url::parse(raw).context("the FTP address is not valid")?;
    let ftps = match u.scheme() {
        "ftp" => false,
        "ftps" => true,
        _ => bail!("not an FTP address"),
    };
    let host = u
        .host_str()
        .filter(|h| !h.is_empty())
        .context("the FTP address has no server name")?
        .to_string();
    let port = u.port().unwrap_or(if ftps { 990 } else { 21 });
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    let user = if u.username().is_empty() {
        None
    } else {
        Some(decode(u.username()))
    };
    let pass = u.password().map(decode);
    let path = decode(u.path());
    Ok(Parsed {
        implicit_tls: ftps && port != 21,
        ftps,
        host,
        port,
        user,
        pass,
        path,
    })
}

/// Who logs in: the address's own user first, then the stored login,
/// then the classic anonymous one.
fn credentials(p: &Parsed, auth: &Option<(String, String)>) -> (String, String) {
    if let Some(user) = p.user.as_ref().filter(|u| !u.is_empty()) {
        return (user.clone(), p.pass.clone().unwrap_or_default());
    }
    if let Some((user, pass)) = auth.as_ref().filter(|(u, _)| !u.is_empty()) {
        return (user.clone(), pass.clone());
    }
    ("anonymous".into(), "anonymous@".into())
}

/// The address without its password (safe to store and to show).
fn without_password(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) => {
            if u.password().is_some() {
                let _ = u.set_password(None);
            }
            u.to_string()
        }
        Err(_) => raw.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Replies

#[derive(Debug, Clone, PartialEq)]
struct Reply {
    code: u16,
    /// the text of every line, joined with newlines
    text: String,
}

/// One reply line taken apart: (code, is_continuation, text).
/// None when the line does not start with a reply code.
fn parse_reply_line(line: &str) -> Option<(u16, bool, &str)> {
    let b = line.as_bytes();
    if b.len() < 3 || !b[..3].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let code: u16 = line[..3].parse().ok()?;
    match b.get(3) {
        None => Some((code, false, "")),
        Some(b'-') => Some((code, true, &line[4..])),
        Some(b' ') => Some((code, false, &line[4..])),
        _ => None,
    }
}

/// Builds one reply out of its lines (single-line and "xxx- ... xxx ").
#[derive(Default)]
struct ReplyReader {
    code: Option<u16>,
    text: Vec<String>,
}

impl ReplyReader {
    /// Feed one line; the finished reply comes back on its last line.
    fn feed(&mut self, line: &str) -> Option<Reply> {
        let line = line.trim_end_matches(['\r', '\n']);
        match parse_reply_line(line) {
            Some((code, cont, text)) => {
                match self.code {
                    None => {
                        self.code = Some(code);
                        self.text.push(text.to_string());
                        if cont {
                            None
                        } else {
                            Some(self.finish())
                        }
                    }
                    Some(want) if code == want && !cont => {
                        self.text.push(text.to_string());
                        Some(self.finish())
                    }
                    // a line of the message that merely starts with digits
                    Some(_) => {
                        self.text.push(line.to_string());
                        None
                    }
                }
            }
            None => {
                // inside a multi-line reply: a plain text line
                if self.code.is_some() {
                    self.text.push(line.to_string());
                } else {
                    self.text.push(line.to_string());
                    self.code = Some(0);
                }
                None
            }
        }
    }

    fn finish(&mut self) -> Reply {
        Reply {
            code: self.code.take().unwrap_or(0),
            text: std::mem::take(&mut self.text).join("\n"),
        }
    }
}

/// (address, port) out of a 227 reply: "(192,168,1,20,19,136)".
fn parse_pasv(text: &str) -> Option<(String, u16)> {
    let start = text.find('(')?;
    let end = text[start..].find(')')? + start;
    let nums: Vec<u32> = text[start + 1..end]
        .split(',')
        .map(|n| n.trim().parse::<u32>())
        .collect::<Result<_, _>>()
        .ok()?;
    if nums.len() != 6 || nums.iter().any(|n| *n > 255) {
        return None;
    }
    let port = (nums[4] as u16)
        .checked_mul(256)?
        .checked_add(nums[5] as u16)?;
    Some((
        format!("{}.{}.{}.{}", nums[0], nums[1], nums[2], nums[3]),
        port,
    ))
}

/// Port out of a 229 reply: "(|||6446|)".
fn parse_epsv(text: &str) -> Option<u16> {
    let start = text.find('(')?;
    let end = text[start..].find(')')? + start;
    let inner = &text[start + 1..end];
    let delim = inner.chars().next()?;
    let parts: Vec<&str> = inner.split(delim).collect();
    // "", "", "", port, ""
    parts.get(3)?.parse().ok()
}

/// "20231125143022" (MDTM, UTC; some servers add ".123") as a date.
/// The timestamp is the first run of at least 14 digits in the text.
fn parse_mdtm(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let mut run = String::new();
    let mut found = None;
    for c in text.chars() {
        if c.is_ascii_digit() {
            run.push(c);
        } else {
            if run.len() >= 14 {
                found = Some(std::mem::take(&mut run));
                break;
            }
            run.clear();
        }
    }
    let digits = found.or(if run.len() >= 14 { Some(run) } else { None })?;
    let naive = chrono::NaiveDateTime::parse_from_str(&digits[..14], "%Y%m%d%H%M%S").ok()?;
    Some(naive.and_utc())
}

fn parse_size(text: &str) -> Option<u64> {
    text.split_whitespace().next()?.parse().ok()
}

// ---------------------------------------------------------------------------
// One control connection

enum Raw {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    /// the stream is being replaced (the moment of the TLS upgrade)
    Empty,
}

impl AsyncRead for Raw {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Raw::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Raw::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Raw::Empty => Poll::Ready(Ok(())),
        }
    }
}

impl AsyncWrite for Raw {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Raw::Plain(s) => Pin::new(s).poll_write(cx, data),
            Raw::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, data),
            Raw::Empty => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the connection is being replaced",
            ))),
        }
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Raw::Plain(s) => Pin::new(s).poll_flush(cx),
            Raw::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Raw::Empty => Poll::Ready(Ok(())),
        }
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Raw::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Raw::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Raw::Empty => Poll::Ready(Ok(())),
        }
    }
}

/// Everything one login needs, shared by the scout and the workers.
struct Site {
    parsed: Parsed,
    user: String,
    pass: String,
}

struct Control {
    raw: Raw,
    /// bytes read from the socket but not yet handed out as lines
    rbuf: Vec<u8>,
    host: String,
    peer_ip: IpAddr,
    tls: tokio_native_tls::TlsConnector,
    /// the control connection (and so the data connections) is TLS
    encrypted: bool,
    /// data connections must be TLS too (PROT P accepted)
    data_tls: bool,
    /// the server lets a transfer restart in the middle (REST)
    rest: bool,
    /// a reply may still be on its way that nobody read: the next command
    /// would read the wrong answer, so this connection must be thrown away
    poisoned: bool,
}

impl Control {
    async fn connect(site: &Site) -> anyhow::Result<Control> {
        let p = &site.parsed;
        let tcp = connect_tcp(&p.host, p.port).await?;
        let peer_ip = tcp
            .peer_addr()
            .context("the server address could not be read")?
            .ip();
        let tls = tokio_native_tls::TlsConnector::from(
            native_tls::TlsConnector::builder()
                .build()
                .context("TLS could not be set up")?,
        );
        let mut ctl = Control {
            raw: Raw::Plain(tcp),
            rbuf: Vec::new(),
            host: p.host.clone(),
            peer_ip,
            tls,
            encrypted: false,
            data_tls: false,
            rest: false,
            poisoned: false,
        };
        if p.implicit_tls {
            ctl.upgrade_tls().await?;
            ctl.encrypted = true;
        }
        let hello = ctl
            .read_reply()
            .await
            .context("the server sent no greeting")?;
        if hello.code != 220 {
            bail!(FtpStatus {
                code: hello.code,
                text: hello.text,
            });
        }
        // What can this server do? (a refusal is fine: we ask again later)
        let mut feats = ctl.command("FEAT").await.ok().and_then(|r| {
            if r.code == 211 {
                Some(r.text)
            } else {
                None
            }
        });

        if !ctl.encrypted {
            let offers_tls = feats
                .as_deref()
                .map(|f| feat_has(f, "AUTH TLS") || feat_has(f, "AUTH SSL"))
                .unwrap_or(false);
            if offers_tls || p.ftps {
                match ctl.command("AUTH TLS").await {
                    Ok(r) if r.code == 234 => {
                        ctl.upgrade_tls().await?;
                        ctl.encrypted = true;
                    }
                    Ok(r) => {
                        if p.ftps {
                            bail!(FtpStatus {
                                code: r.code,
                                text: r.text,
                            });
                        }
                        // plain ftp://: the upgrade was a bonus, go on plain
                    }
                    Err(e) => {
                        if p.ftps {
                            return Err(e.context("the server did not start TLS (AUTH TLS)"));
                        }
                    }
                }
            }
        }
        if ctl.encrypted {
            // RFC 4217: protection settings come before the login
            let pbsz_ok = ctl
                .command("PBSZ 0")
                .await
                .map(|r| r.code == 200)
                .unwrap_or(false);
            ctl.data_tls = pbsz_ok
                && ctl
                    .command("PROT P")
                    .await
                    .map(|r| r.code == 200)
                    .unwrap_or(false);
            if p.ftps && !ctl.data_tls {
                bail!("the server accepted TLS but refused protected data connections (PROT P)");
            }
        }

        ctl.login(site).await?;
        let r = ctl.command("TYPE I").await?;
        if r.code != 200 {
            bail!(FtpStatus {
                code: r.code,
                text: r.text,
            });
        }
        if feats.is_none() {
            feats = ctl.command("FEAT").await.ok().and_then(|r| {
                if r.code == 211 {
                    Some(r.text)
                } else {
                    None
                }
            });
        }
        ctl.rest = match feats.as_deref() {
            Some(f) if feat_has(f, "REST STREAM") => true,
            _ => {
                // ask directly: "REST 0" answered 350/200 means yes
                ctl.command("REST 0")
                    .await
                    .map(|r| r.code == 350 || r.code == 200)
                    .unwrap_or(false)
            }
        };
        Ok(ctl)
    }

    /// Replace the plain stream with its TLS-wrapped self.
    async fn upgrade_tls(&mut self) -> anyhow::Result<()> {
        let raw = std::mem::replace(&mut self.raw, Raw::Empty);
        match raw {
            Raw::Plain(tcp) => {
                let wrapped = self.wrap(tcp).await?;
                self.raw = Raw::Tls(Box::new(wrapped));
                Ok(())
            }
            other => {
                self.raw = other;
                Ok(())
            }
        }
    }

    async fn wrap(&self, tcp: TcpStream) -> anyhow::Result<TlsStream<TcpStream>> {
        tokio::time::timeout(CONNECT_TIMEOUT, self.tls.connect(&self.host, tcp))
            .await
            .map_err(|_| anyhow!("the TLS handshake timed out"))?
            .context("the TLS handshake failed")
    }

    async fn login(&mut self, site: &Site) -> anyhow::Result<()> {
        let r = self.command(&format!("USER {}", site.user)).await?;
        match r.code {
            230 => return Ok(()),
            331 => {}
            _ => {
                bail!(FtpStatus {
                    code: r.code,
                    text: r.text,
                })
            }
        }
        let r = self.command(&format!("PASS {}", site.pass)).await?;
        if r.code == 230 || r.code == 202 {
            Ok(())
        } else {
            Err(FtpStatus {
                code: r.code,
                text: r.text,
            })
            .context("the server refused the login")
        }
    }

    async fn command(&mut self, cmd: &str) -> anyhow::Result<Reply> {
        self.raw
            .write_all(format!("{cmd}\r\n").as_bytes())
            .await
            .context("could not send to the server")?;
        self.raw.flush().await?;
        self.read_reply().await
    }

    /// Send a command and demand one of the `ok` codes back.
    async fn expect(&mut self, cmd: &str, ok: &[u16]) -> anyhow::Result<Reply> {
        let r = self.command(cmd).await?;
        if ok.contains(&r.code) {
            Ok(r)
        } else {
            Err(FtpStatus {
                code: r.code,
                text: r.text,
            }
            .into())
        }
    }

    async fn read_reply(&mut self) -> anyhow::Result<Reply> {
        tokio::time::timeout(REPLY_TIMEOUT, self.read_reply_inner())
            .await
            .map_err(|_| anyhow!("the server did not answer in time"))?
    }

    async fn read_reply_inner(&mut self) -> anyhow::Result<Reply> {
        let mut reader = ReplyReader::default();
        loop {
            let line = self.read_line().await?;
            if let Some(reply) = reader.feed(&line) {
                if reply.code == 0 {
                    bail!("the server sent an answer we could not read");
                }
                return Ok(reply);
            }
        }
    }

    async fn read_line(&mut self) -> anyhow::Result<String> {
        loop {
            if let Some(i) = self.rbuf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.rbuf.drain(..=i).collect();
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            if self.rbuf.len() > 64 * 1024 {
                bail!("the server sent a line that never ends");
            }
            let mut chunk = [0u8; 4096];
            let n = self
                .raw
                .read(&mut chunk)
                .await
                .context("could not read from the server")?;
            if n == 0 {
                bail!("the server closed the connection");
            }
            self.rbuf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Open a passive data connection: PASV first, EPSV as the fallback.
    /// Comes back ready to receive (TLS-wrapped when PROT P is on).
    async fn open_data(&mut self) -> anyhow::Result<Raw> {
        let (ip, port) = match self.command("PASV").await {
            Ok(r) if r.code == 227 => parse_pasv(&r.text)
                .ok_or_else(|| anyhow!("the server's PASV answer could not be read"))?,
            _ => {
                let r = self.expect("EPSV", &[229]).await?;
                let port = parse_epsv(&r.text)
                    .ok_or_else(|| anyhow!("the server's EPSV answer could not be read"))?;
                (self.peer_ip.to_string(), port)
            }
        };
        // A server behind NAT often names its inside address in PASV; if
        // that one does not answer, the same port on the real address may.
        let tcp = match connect_tcp(&ip, port).await {
            Ok(s) => s,
            Err(e) => {
                let parsed: IpAddr = ip.parse().context("the PASV address is not valid")?;
                if parsed != self.peer_ip {
                    connect_tcp(&self.peer_ip.to_string(), port)
                        .await
                        .map_err(|_| e)?
                } else {
                    return Err(e);
                }
            }
        };
        if self.data_tls {
            Ok(Raw::Tls(Box::new(self.wrap(tcp).await?)))
        } else {
            Ok(Raw::Plain(tcp))
        }
    }
}

fn feat_has(feats: &str, name: &str) -> bool {
    feats.lines().any(|l| {
        let l = l.trim().to_ascii_uppercase();
        l == name || l.starts_with(&format!("{name} "))
    })
}

async fn connect_tcp(host: &str, port: u16) -> anyhow::Result<TcpStream> {
    tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("connecting to {host} timed out"))?
        .with_context(|| format!("could not connect to {host}:{port}"))
}

// ---------------------------------------------------------------------------
// Probing

pub async fn probe(url: &str, auth: &Option<(String, String)>) -> anyhow::Result<ProbeResult> {
    let parsed = parse_url(url)?;
    let (user, pass) = credentials(&parsed, auth);
    let site = Site {
        parsed: parsed.clone(),
        user,
        pass,
    };
    let mut ctl = Control::connect(&site).await?;
    let total_size = ctl
        .command(&format!("SIZE {}", parsed.path))
        .await
        .ok()
        .and_then(|r| {
            if r.code == 213 {
                parse_size(&r.text)
            } else {
                None
            }
        });
    let last_modified = ctl
        .command(&format!("MDTM {}", parsed.path))
        .await
        .ok()
        .and_then(|r| {
            if r.code == 213 {
                parse_mdtm(&r.text)
            } else {
                None
            }
        });
    let rest = ctl.rest;
    let _ = ctl.command("QUIT").await;
    let file_name = crate::filename::from_url(url)
        .map(|n| crate::filename::sanitize(&n))
        .unwrap_or_else(|| "download".into());
    Ok(ProbeResult {
        final_url: without_password(url),
        file_name,
        total_size,
        resumable: rest,
        content_type: None,
        kind: DownloadKind::Ftp,
        last_modified,
        headers_used: None,
    })
}

// ---------------------------------------------------------------------------
// Downloading

pub struct FtpJob {
    pub url: String,
    pub auth: Option<(String, String)>,
    pub dest: PathBuf,
    pub total: Option<u64>,
    pub connections: u32,
    pub segments: Arc<Mutex<Vec<Segment>>>,
    pub limiter: Arc<SpeedLimiter>,
    pub progress: Arc<Progress>,
    pub cancel: CancellationToken,
}

pub async fn run(job: FtpJob) -> anyhow::Result<()> {
    let parsed = parse_url(&job.url)?;
    let (user, pass) = credentials(&parsed, &job.auth);
    let site = Arc::new(Site {
        parsed: parsed.clone(),
        user,
        pass,
    });

    // One short visit first: does the server restart transfers in the
    // middle, and how big is the file when the manager does not know?
    let (rest, scouted_size) = {
        let mut scout = Control::connect(&site).await?;
        let size = scout
            .command(&format!("SIZE {}", parsed.path))
            .await
            .ok()
            .and_then(|r| {
                if r.code == 213 {
                    parse_size(&r.text)
                } else {
                    None
                }
            });
        let rest = scout.rest;
        let _ = scout.command("QUIT").await;
        (rest, size)
    };
    let total = job.total.or(scouted_size);
    let segmented = rest && total.is_some();

    if let Some(dir) = job.dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&job.dest)?;
    let segs = job.segments.clone();
    {
        let mut table = segs.lock().unwrap();
        if segmented {
            let total = total.unwrap_or(0);
            let fresh =
                table.is_empty() || file.metadata()?.len() == 0 && segments::downloaded(&table) > 0;
            if fresh {
                *table = segments::plan(total, job.connections, PLAN_MIN_SEGMENT);
                file.set_len(0)?;
            }
            if file.metadata()?.len() != total {
                make_sparse(&file);
                file.set_len(total)?;
            }
        } else {
            // no restart in the middle: always start over with one connection
            file.set_len(0)?;
            *table = vec![Segment::new(0, total.unwrap_or(u64::MAX))];
        }
        for s in table.iter_mut() {
            s.active = false;
        }
        job.progress
            .bytes
            .store(segments::downloaded(&table), Ordering::Relaxed);
    }

    let file = Arc::new(file);
    let child = job.cancel.child_token();
    let workers = if segmented {
        job.connections
            .clamp(1, 32)
            .min(segs.lock().unwrap().len().max(1) as u32)
    } else {
        1
    };
    let mut set = JoinSet::new();
    for _ in 0..workers {
        let w = Worker {
            site: site.clone(),
            segs: segs.clone(),
            file: file.clone(),
            limiter: job.limiter.clone(),
            progress: job.progress.clone(),
            cancel: child.clone(),
            segmented,
        };
        set.spawn(w.run());
    }

    let mut first_error: Option<anyhow::Error> = None;
    while let Some(res) = set.join_next().await {
        let res = res
            .map_err(|e| anyhow!("worker crashed: {e}"))
            .and_then(|r| r);
        if let Err(e) = res {
            if first_error.is_none()
                && !job.cancel.is_cancelled()
                && e.downcast_ref::<Cancelled>().is_none()
            {
                first_error = Some(e);
            }
            child.cancel();
        }
    }
    file.sync_all().ok();

    if job.cancel.is_cancelled() {
        return Err(Cancelled.into());
    }
    if let Some(e) = first_error {
        return Err(e);
    }
    let table = segs.lock().unwrap();
    if segmented && !segments::all_finished(&table) {
        bail!("download ended before all parts were received");
    }
    Ok(())
}

struct Worker {
    site: Arc<Site>,
    segs: Arc<Mutex<Vec<Segment>>>,
    file: Arc<File>,
    limiter: Arc<SpeedLimiter>,
    progress: Arc<Progress>,
    cancel: CancellationToken,
    segmented: bool,
}

impl Worker {
    async fn run(self) -> anyhow::Result<()> {
        let mut ctl: Option<Control> = None;
        loop {
            if self.cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let idx = {
                let mut table = self.segs.lock().unwrap();
                if self.segmented {
                    segments::claim_work(&mut table, MIN_SPLIT)
                } else {
                    let s = &mut table[0];
                    if s.active || s.is_finished() {
                        None
                    } else {
                        s.active = true;
                        Some(0)
                    }
                }
            };
            let Some(idx) = idx else { return Ok(()) };
            let result = self.download_segment(&mut ctl, idx).await;
            {
                let mut table = self.segs.lock().unwrap();
                if let Some(s) = table.get_mut(idx) {
                    s.active = false;
                }
            }
            result?;
        }
    }

    /// Download one segment; a dropped connection is opened again and the
    /// segment goes on from the byte it had reached.
    async fn download_segment(&self, ctl: &mut Option<Control>, idx: usize) -> anyhow::Result<()> {
        let mut attempt = 0u32;
        loop {
            if self.cancel.is_cancelled() {
                return Err(Cancelled.into());
            }
            let before = self.segs.lock().unwrap()[idx].pos;
            let outcome = tokio::select! {
                r = self.fetch_once(ctl, idx) => r,
                _ = self.cancel.cancelled() => return Err(Cancelled.into()),
            };
            // a connection whose last reply nobody read is out of step
            if ctl.as_ref().map(|c| c.poisoned).unwrap_or(false) {
                *ctl = None;
            }
            match outcome {
                Ok(()) => {
                    if self.segs.lock().unwrap()[idx].is_finished() {
                        return Ok(());
                    }
                    attempt = 0; // a piece is done, ask for the next one
                }
                Err(e) => {
                    if e.downcast_ref::<Cancelled>().is_some() {
                        return Err(e);
                    }
                    // whatever happened, this control connection is suspect
                    *ctl = None;
                    let after = self.segs.lock().unwrap()[idx].pos;
                    if after > before {
                        attempt = 0; // it was making progress, don't give up
                    } else {
                        attempt += 1;
                    }
                    // a file that is not there will not appear by asking again
                    let gone = matches!(status_of(&e), Some(530 | 550 | 553));
                    let limit = if gone { 2 } else { MAX_ATTEMPTS };
                    if attempt > limit {
                        return Err(e);
                    }
                    if !self.segmented {
                        // cannot resume without REST: start the file over
                        {
                            let mut table = self.segs.lock().unwrap();
                            table[idx].pos = table[idx].start;
                        }
                        let _ = self.file.set_len(0);
                        let done = segments::downloaded(&self.segs.lock().unwrap());
                        self.progress.bytes.store(done, Ordering::Relaxed);
                    }
                    let backoff = reconnect_delay(attempt);
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {},
                        _ = self.cancel.cancelled() => return Err(Cancelled.into()),
                    }
                }
            }
        }
    }

    /// One transfer attempt for the segment's remaining bytes.
    async fn fetch_once(&self, ctl: &mut Option<Control>, idx: usize) -> anyhow::Result<()> {
        let (pos, end) = {
            let table = self.segs.lock().unwrap();
            (table[idx].pos, table[idx].end)
        };
        if pos >= end {
            return Ok(());
        }
        if ctl.is_none() {
            *ctl = Some(Control::connect(&self.site).await?);
        }
        let c = ctl.as_mut().ok_or_else(|| anyhow!("no connection"))?;
        let mut data = c.open_data().await?;
        if pos > 0 {
            let r = c.command(&format!("REST {pos}")).await?;
            if r.code != 350 && r.code != 200 {
                bail!(FtpStatus {
                    code: r.code,
                    text: r.text,
                });
            }
        }
        let r = c
            .command(&format!("RETR {}", self.site.parsed.path))
            .await?;
        if r.code != 150 && r.code != 125 {
            bail!(FtpStatus {
                code: r.code,
                text: r.text,
            });
        }

        let mut buf = vec![0u8; CHUNK];
        loop {
            // `end` may have moved down: another worker split this segment
            let room = {
                let table = self.segs.lock().unwrap();
                table[idx].end.saturating_sub(table[idx].pos)
            };
            if room == 0 {
                // our piece is complete: stop the transfer and take the
                // server's answer (226, or 426 for the stopped transfer).
                // If the answer does not come, the connection is out of
                // step and the caller throws it away.
                drop(data);
                match tokio::time::timeout(Duration::from_secs(5), c.read_reply()).await {
                    Ok(Ok(_)) => {}
                    _ => c.poisoned = true,
                }
                return Ok(());
            }
            let n = tokio::select! {
                r = tokio::time::timeout(STALL_TIMEOUT, data.read(&mut buf)) => {
                    match r {
                        Ok(Ok(n)) => n,
                        Ok(Err(e)) => return Err(e).context("reading the file data failed"),
                        Err(_) => return Err(NetDrop("connection timed out").into()),
                    }
                }
                _ = self.cancel.cancelled() => return Err(Cancelled.into()),
            };
            if n == 0 {
                // the server closed the data connection
                let finished = {
                    let table = self.segs.lock().unwrap();
                    table[idx].pos >= table[idx].end
                };
                if !self.segmented {
                    {
                        let mut table = self.segs.lock().unwrap();
                        table[idx].end = table[idx].pos; // end of stream = done
                    }
                    let r = c.read_reply().await?;
                    if !(200..300).contains(&(r.code as i32)) {
                        bail!(FtpStatus {
                            code: r.code,
                            text: r.text,
                        });
                    }
                    return Ok(());
                }
                if finished {
                    let r = c.read_reply().await?;
                    if !(200..300).contains(&(r.code as i32)) {
                        bail!(FtpStatus {
                            code: r.code,
                            text: r.text,
                        });
                    }
                    return Ok(());
                }
                return Err(NetDrop("connection closed early").into());
            }
            let take = (n as u64).min(room) as usize;
            self.limiter.acquire(take).await;
            {
                let mut table = self.segs.lock().unwrap();
                let s = &mut table[idx];
                // the table may have moved while we waited for the limiter
                let take = (take as u64).min(s.end.saturating_sub(s.pos)) as usize;
                if take > 0 {
                    write_at(&self.file, &buf[..take], s.pos)?;
                    s.pos += take as u64;
                    self.progress
                        .bytes
                        .fetch_add(take as u64, Ordering::Relaxed);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_check() {
        assert!(is_ftp("ftp://example.com/a.bin"));
        assert!(is_ftp("FTPS://example.com/a.bin"));
        assert!(is_ftp("ftps://example.com/a.bin"));
        assert!(!is_ftp("https://example.com/a.bin"));
        assert!(!is_ftp("ftp:/example.com"));
    }

    #[test]
    fn single_line_reply() {
        let mut r = ReplyReader::default();
        let reply = r.feed("220 Welcome to the server").expect("complete");
        assert_eq!(reply.code, 220);
        assert_eq!(reply.text, "Welcome to the server");
    }

    #[test]
    fn bare_code_reply() {
        let mut r = ReplyReader::default();
        let reply = r.feed("200").expect("complete");
        assert_eq!(reply.code, 200);
        assert_eq!(reply.text, "");
    }

    #[test]
    fn multi_line_reply() {
        let mut r = ReplyReader::default();
        assert!(r.feed("220-First line").is_none());
        assert!(r.feed("a middle line without a code").is_none());
        assert!(r.feed("220-Not the end yet").is_none());
        let reply = r.feed("220 Last line").expect("complete");
        assert_eq!(reply.code, 220);
        assert!(reply.text.contains("First line"));
        assert!(reply.text.contains("a middle line without a code"));
        assert!(reply.text.contains("Not the end yet"));
        assert!(reply.text.contains("Last line"));
    }

    #[test]
    fn multi_line_feat_reply() {
        let mut r = ReplyReader::default();
        assert!(r.feed("211-Features:").is_none());
        assert!(r.feed(" AUTH TLS").is_none());
        assert!(r.feed(" REST STREAM").is_none());
        let reply = r.feed("211 End").expect("complete");
        assert_eq!(reply.code, 211);
        assert!(feat_has(&reply.text, "AUTH TLS"));
        assert!(feat_has(&reply.text, "REST STREAM"));
        assert!(!feat_has(&reply.text, "SIZE"));
    }

    #[test]
    fn pasv_answer() {
        assert_eq!(
            parse_pasv("Entering Passive Mode (192,168,1,20,19,136)."),
            Some(("192.168.1.20".to_string(), 5000))
        );
        assert_eq!(
            parse_pasv("227 (10,0,0,1,255,255)"),
            Some(("10.0.0.1".to_string(), 65535))
        );
        assert_eq!(parse_pasv("227 no numbers here"), None);
        assert_eq!(parse_pasv("227 (1,2,3,4,5)"), None);
        assert_eq!(parse_pasv("227 (1,2,3,300,5,6)"), None);
    }

    #[test]
    fn epsv_answer() {
        assert_eq!(
            parse_epsv("Entering Extended Passive Mode (|||6446|)"),
            Some(6446)
        );
        assert_eq!(parse_epsv("229 (|||21|)"), Some(21));
        assert_eq!(parse_epsv("229 no port"), None);
    }

    #[test]
    fn url_parts() {
        let p = parse_url("ftp://user:p%40ss@ftp.example.com:2121/dir/file%20name.zip").unwrap();
        assert!(!p.ftps);
        assert!(!p.implicit_tls);
        assert_eq!(p.host, "ftp.example.com");
        assert_eq!(p.port, 2121);
        assert_eq!(p.user.as_deref(), Some("user"));
        assert_eq!(p.pass.as_deref(), Some("p@ss"));
        assert_eq!(p.path, "/dir/file name.zip");
    }

    #[test]
    fn url_defaults() {
        let p = parse_url("ftp://example.com/a.bin").unwrap();
        assert_eq!(p.port, 21);
        assert_eq!(p.user, None);
        let p = parse_url("ftps://example.com/a.bin").unwrap();
        assert_eq!(p.port, 990);
        assert!(p.implicit_tls);
        let p = parse_url("ftps://example.com:21/a.bin").unwrap();
        assert_eq!(p.port, 21);
        assert!(!p.implicit_tls, "port 21 ftps upgrades with AUTH TLS");
        assert!(parse_url("https://example.com/a.bin").is_err());
    }

    #[test]
    fn credential_choice() {
        let p = parse_url("ftp://bob:secret@example.com/a").unwrap();
        assert_eq!(
            credentials(&p, &Some(("stored".into(), "pw".into()))),
            ("bob".to_string(), "secret".to_string()),
            "the address's own login wins"
        );
        let p = parse_url("ftp://example.com/a").unwrap();
        assert_eq!(
            credentials(&p, &Some(("stored".into(), "pw".into()))),
            ("stored".to_string(), "pw".to_string())
        );
        assert_eq!(
            credentials(&p, &None),
            ("anonymous".to_string(), "anonymous@".to_string())
        );
    }

    #[test]
    fn password_is_stripped_for_storage() {
        assert_eq!(
            without_password("ftp://bob:secret@example.com/a.bin"),
            "ftp://bob@example.com/a.bin"
        );
        assert_eq!(
            without_password("ftp://example.com/a.bin"),
            "ftp://example.com/a.bin"
        );
    }

    #[test]
    fn mdtm_dates() {
        let d = parse_mdtm("20231125143022").expect("a date");
        assert_eq!(d.to_string(), "2023-11-25 14:30:22 UTC");
        let d = parse_mdtm("213 20231125143022.123").expect("a date");
        assert_eq!(d.to_string(), "2023-11-25 14:30:22 UTC");
        assert_eq!(parse_mdtm("not a date"), None);
        assert_eq!(parse_mdtm("20231325143022"), None, "month 13 is not a date");
    }

    #[test]
    fn size_answer() {
        assert_eq!(parse_size("123456"), Some(123456));
        assert_eq!(parse_size("0"), Some(0));
        assert_eq!(parse_size(""), None);
    }
}
