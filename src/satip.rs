//! SAT>IP client ("satipc"): tuners of a remote SAT>IP server used as if
//! they were local adapters, so a server can replicate another one
//! (e.g. a cloud server re-serving the tuners of a home server).
//!
//! Per remote tuner one RTSP session is kept:
//! `SETUP` (tuning, `pids=none`) → `PLAY` → `PLAY ?pids=…` whenever the
//! local clients change their PID set (only the needed PIDs cross the WAN)
//! → `GET_PARAMETER` keep-alives → `TEARDOWN`.
//!
//! Media arrives either as RTP over UDP or interleaved in the RTSP TCP
//! connection (`--satip-tcp`, recommended over WAN/VPN links). Payloads are
//! pushed into a bounded [`TsBuffer`] that the adapter reader consumes.

use crate::adapter::{lock, SignalStats};
use crate::dvb::{
    is_satellite, render_pids, sys, Transponder, DELSYS, FEC, GUARD_INTERVAL, INVERSION,
    MODULATION, PILOT, POLARIZATION, ROLLOFF, TRANSMISSION_MODE,
};
use crate::proto::{parse, Parsed, Request};
use crate::util::{find_ci, host_for_url, now_ms, parse_int};
use std::collections::{BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
/// A keep-alive without any answer for this long marks the session dead.
const KEEPALIVE_DEADLINE: Duration = Duration::from_secs(10);
/// Bytes buffered between the network thread and the adapter reader.
pub const BUFFER_MAX: usize = 16 * 1024 * 1024;

/// One `-s` / `--satip-xml` argument.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    pub host: String,
    pub rtsp_port: Option<u16>,
    pub http_port: Option<u16>,
    pub xml_path: String,
    /// Explicit delivery system: no desc.xml probing.
    pub delsys: Option<u32>,
    /// Number of tuners when `delsys` is explicit (`dvbs2-8:host`).
    pub count: u32,
    /// Forced remote frontend (`fe=`), from `FE_ID@host`.
    pub fe: Option<u32>,
    /// `*`: invert the transport chosen by `--satip-tcp`.
    pub invert_transport: bool,
}

/// Parses `[~][*][DELSYS[-N]:][FE_ID@][source_ip/]host[:port]`
/// (minisatip `-s` syntax, plus the optional `-N` tuner count).
pub fn parse_server(arg: &str) -> Result<ServerSpec, String> {
    let mut s = arg.trim();
    let mut invert = false;
    while let Some(c) = s.chars().next() {
        match c {
            '~' => {}
            '*' => invert = true,
            _ => break,
        }
        s = &s[1..];
    }
    let mut delsys = None;
    let mut count = 1;
    if let Some((first, rest)) = s.split_once(':') {
        let (name, n) = match first.rsplit_once('-') {
            Some((name, n)) if n.chars().all(|c| c.is_ascii_digit()) && !n.is_empty() => {
                (name, n.parse::<u32>().ok())
            }
            _ => (first, None),
        };
        let alpha = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
        if let Some(d) = DELSYS.lookup(name).filter(|_| alpha) {
            delsys = Some(d);
            count = n.unwrap_or(1).clamp(1, 64);
            s = rest;
        }
    }
    let mut fe = None;
    if let Some((f, rest)) = s.split_once('@') {
        fe = Some(
            f.parse::<u32>()
                .map_err(|_| format!("-s {arg}: invalid frontend '{f}'"))?,
        );
        s = rest;
    }
    if let Some((src, rest)) = s.split_once('/') {
        log_warn!("-s {arg}: source address {src} is not supported, ignored");
        s = rest;
    }
    let (host, port) = match s.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (
            h,
            Some(
                p.parse::<u16>()
                    .map_err(|_| format!("-s {arg}: invalid port '{p}'"))?,
            ),
        ),
        _ => (s, None),
    };
    if host.is_empty() {
        return Err(format!("-s {arg}: missing host"));
    }
    Ok(ServerSpec {
        host: host.to_string(),
        rtsp_port: port,
        http_port: None,
        xml_path: "/desc.xml".into(),
        delsys,
        count,
        fe,
        invert_transport: invert,
    })
}

/// Parses `http://host[:port]/path` (minisatip `--satip-xml`).
pub fn parse_xml_url(url: &str) -> Result<ServerSpec, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("--satip-xml {url}: only http:// URLs are supported"))?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/desc.xml"),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()),
        None => (hostport, Some(80)),
    };
    if host.is_empty() {
        return Err(format!("--satip-xml {url}: missing host"));
    }
    Ok(ServerSpec {
        host: host.to_string(),
        rtsp_port: None,
        http_port: Some(port.unwrap_or(80)),
        xml_path: path.to_string(),
        delsys: None,
        count: 1,
        fe: None,
        invert_transport: false,
    })
}

/// Resolved connection parameters shared by the adapters of one server.
#[derive(Debug)]
pub struct RemoteTarget {
    pub host: String,
    pub port: u16,
    pub fe: Option<u32>,
    pub tcp: bool,
    pub rcvbuf: usize,
    /// Always request the whole TS (`pids=all`) instead of the PIDs the
    /// local clients need (`--satip-all-pids`).
    pub all_pids: bool,
}

/// What the remote `desc.xml` told us.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProbeResult {
    pub caps: Vec<(u32, u32)>,
    pub rtsp_port: Option<u16>,
    pub name: Option<String>,
}

/// `DVBS2-8,DVBT-1` → [(DVBS2, 8), (DVBT, 1)].
pub fn parse_caps(caps: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for tok in caps.split(',').map(str::trim) {
        let Some((name, n)) = tok.rsplit_once('-') else {
            continue;
        };
        let Ok(n) = n.trim().parse::<u32>() else {
            continue;
        };
        let d = match name.to_ascii_uppercase().as_str() {
            "DVBS2" => sys::DVBS2,
            "DVBS" => sys::DVBS,
            "DVBT" => sys::DVBT,
            "DVBT2" => sys::DVBT2,
            "DVBC" => sys::DVBC_ANNEX_A,
            "DVBC2" => sys::DVBC2,
            "ATSCT" => sys::ATSC,
            "ATSCC" => sys::DVBC_ANNEX_B,
            "ISDBT" => sys::ISDBT,
            _ => continue,
        };
        if n > 0 {
            out.push((d, n.min(64)));
        }
    }
    out
}

/// Extracts capabilities, friendly name and RTSP port from a desc.xml reply.
pub fn parse_description(head: &str, body: &str) -> ProbeResult {
    let tag = |t: &str| -> Option<String> {
        let i = find_ci(body, t)?;
        let after = &body[i..];
        let start = after.find('>')? + 1;
        let end = after[start..].find('<')? + start;
        Some(after[start..end].trim().to_string())
    };
    let rtsp_port = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("X-SATIP-RTSP-Port")
            .then(|| v.trim().parse::<u16>().ok())
            .flatten()
    });
    ProbeResult {
        caps: tag("X_SATIPCAP")
            .map(|c| parse_caps(&c))
            .unwrap_or_default(),
        rtsp_port,
        name: tag("<friendlyName"),
    }
}

/// Fetches and parses `http://host:port/path`.
pub fn probe(host: &str, http_port: u16, path: &str) -> io::Result<ProbeResult> {
    let addr = resolve(host, http_port)?;
    let mut s = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    s.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
    s.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
    write!(
        s,
        "GET {path} HTTP/1.0\r\nHost: {host}:{http_port}\r\nUser-Agent: {}/{}\r\nConnection: close\r\n\r\n",
        crate::APP_NAME,
        crate::VERSION
    )?;
    let mut raw = Vec::new();
    s.take(256 * 1024).read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    if !head.starts_with("HTTP/1.") || head.split_whitespace().nth(1) != Some("200") {
        return Err(io::Error::other(format!(
            "unexpected reply: {}",
            head.lines().next().unwrap_or("")
        )));
    }
    Ok(parse_description(head, body))
}

fn resolve(host: &str, port: u16) -> io::Result<SocketAddr> {
    (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::other(format!("cannot resolve {host}")))
}

/// Formats `v / div` without trailing zeros (`506500/1000` → `506.5`).
fn scaled(v: u32, div: u32) -> String {
    if v.is_multiple_of(div) {
        return (v / div).to_string();
    }
    let digits = div.ilog10() as usize;
    let s = format!("{}.{:0digits$}", v / div, v % div);
    s.trim_end_matches('0').to_string()
}

/// SAT>IP query string (without PIDs) for a tuning request.
pub fn tuning_query(tp: &Transponder, fe: Option<u32>) -> String {
    let mut q = String::with_capacity(128);
    let mut add = |k: &str, v: String| {
        if v.is_empty() {
            return;
        }
        if !q.is_empty() {
            q.push('&');
        }
        let _ = write!(q, "{k}={v}");
    };
    let sys = tp.sys.unwrap_or(sys::UNDEFINED);
    if is_satellite(sys) {
        add("src", tp.diseqc.unwrap_or(1).to_string());
    }
    if let Some(fe) = fe {
        add("fe", fe.to_string());
    }
    if let Some(f) = tp.freq {
        add("freq", scaled(f, 1000));
    }
    if let Some(p) = tp.pol.filter(|p| *p > 0) {
        add("pol", POLARIZATION.name(p).to_string());
    }
    if sys != sys::UNDEFINED {
        add("msys", DELSYS.name(sys).to_string());
    }
    if let Some(sr) = tp.sr.filter(|v| *v > 0) {
        add("sr", (sr / 1000).to_string());
    }
    let named = |map: &crate::dvb::EnumMap, v: Option<u32>| -> String {
        v.map(|v| map.name(v).to_string()).unwrap_or_default()
    };
    add("ro", named(&ROLLOFF, tp.ro));
    add("mtype", named(&MODULATION, tp.mtype));
    add("plts", named(&PILOT, tp.plts));
    add("fec", named(&FEC, tp.fec));
    if let Some(bw) = tp.bw.filter(|v| *v > 0) {
        add("bw", scaled(bw, 1_000_000));
    }
    add("gi", named(&GUARD_INTERVAL, tp.gi));
    add("tmode", named(&TRANSMISSION_MODE, tp.tmode));
    add("specinv", named(&INVERSION, tp.inversion));
    if let Some(p) = tp.plp_isi {
        add(if is_satellite(sys) { "isi" } else { "plp" }, p.to_string());
    }
    if let Some(v) = tp.t2id {
        add("t2id", v.to_string());
    }
    if let Some(v) = tp.sm {
        add("sm", v.to_string());
    }
    if let Some(v) = tp.c2tft {
        add("c2tft", v.to_string());
    }
    if let Some(v) = tp.ds {
        add("ds", v.to_string());
    }
    if let Some(code) = tp.pls_code {
        // Root codes were already converted to gold when parsing.
        add("plsm", "gold".into());
        add("plsc", code.to_string());
    }
    q
}

/// PID set as sent to the remote server.
pub fn pids_param(wanted: &BTreeSet<u16>, all_pids: bool) -> String {
    if all_pids && !wanted.is_empty() {
        return "all".into();
    }
    render_pids(wanted)
}

/// Payload of an RTP packet (handles CSRC, extension and padding).
pub fn rtp_payload(pkt: &[u8]) -> Option<&[u8]> {
    if pkt.len() < 12 || pkt[0] >> 6 != 2 {
        return None;
    }
    let mut off = 12 + 4 * (pkt[0] & 0x0f) as usize;
    if pkt[0] & 0x10 != 0 {
        if pkt.len() < off + 4 {
            return None;
        }
        off += 4 + 4 * u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
    }
    let mut end = pkt.len();
    if pkt[0] & 0x20 != 0 {
        let pad = pkt[end - 1] as usize;
        end = end.checked_sub(pad)?;
    }
    (off <= end).then(|| &pkt[off..end])
}

/// `tuner=fe,level,lock,quality,...` from a SAT>IP RTCP APP packet.
pub fn parse_rtcp_signal(pkt: &[u8]) -> Option<(u32, bool, u32)> {
    let i = pkt.windows(6).position(|w| w == b"tuner=")?;
    let rest = &pkt[i + 6..];
    let end = rest
        .iter()
        .position(|b| *b == b';' || *b == 0)
        .unwrap_or(rest.len());
    let text = std::str::from_utf8(&rest[..end]).ok()?;
    let f: Vec<&str> = text.split(',').collect();
    let level = f.get(1)?.trim().parse::<u32>().ok()?.min(255);
    let lock = f.get(2)?.trim() == "1";
    let quality = f.get(3)?.trim().parse::<u32>().ok()?.min(15);
    Some((level, lock, quality))
}

/// Bounded byte queue between a network thread and an adapter reader.
/// When full, new data is dropped (and counted) instead of blocking.
pub struct TsBuffer {
    q: Mutex<VecDeque<u8>>,
    cv: Condvar,
    max: usize,
    pub dropped: AtomicU64,
}

impl TsBuffer {
    pub fn new(max: usize) -> TsBuffer {
        TsBuffer {
            q: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
            max,
            dropped: AtomicU64::new(0),
        }
    }

    pub fn push(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut q = lock(&self.q);
        if q.len() + data.len() > self.max {
            self.dropped.fetch_add(data.len() as u64, Relaxed);
            return;
        }
        q.extend(data);
        drop(q);
        self.cv.notify_one();
    }

    /// Copies up to `out.len()` bytes, waiting up to `timeout` for data.
    pub fn pop(&self, out: &mut [u8], timeout: Duration) -> usize {
        let mut q = lock(&self.q);
        if q.is_empty() {
            q = match self.cv.wait_timeout(q, timeout) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
        let n = q.len().min(out.len());
        let (a, b) = q.as_slices();
        let na = a.len().min(n);
        out[..na].copy_from_slice(&a[..na]);
        out[na..n].copy_from_slice(&b[..n - na]);
        q.drain(..n);
        n
    }

    pub fn clear(&self) {
        lock(&self.q).clear();
    }

    pub fn len(&self) -> usize {
        lock(&self.q).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Error from a remote server: RTSP status code when there was one.
#[derive(Debug)]
pub struct RemoteError {
    pub code: Option<u16>,
    pub msg: String,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(c) => write!(f, "remote replied {c} {}", self.msg),
            None => write!(f, "{}", self.msg),
        }
    }
}

impl From<io::Error> for RemoteError {
    fn from(e: io::Error) -> Self {
        RemoteError {
            code: None,
            msg: e.to_string(),
        }
    }
}

/// Where received media goes.
#[derive(Clone)]
struct Sink {
    buffer: Arc<TsBuffer>,
    signal: Arc<SignalStats>,
    bytes: Arc<AtomicU64>,
}

impl Sink {
    fn rtp(&self, pkt: &[u8]) {
        if let Some(p) = rtp_payload(pkt) {
            self.bytes.fetch_add(p.len() as u64, Relaxed);
            self.buffer.push(p);
        }
    }

    fn rtcp(&self, pkt: &[u8]) {
        if let Some((level, lock, quality)) = parse_rtcp_signal(pkt) {
            let s = &self.signal;
            s.strength.store(level, Relaxed);
            s.quality.store(quality, Relaxed);
            s.status.store(
                if lock {
                    crate::dvb::api::FE_HAS_LOCK
                } else {
                    0
                },
                Relaxed,
            );
            s.db10.store(0, Relaxed);
            s.valid.store(true, Relaxed);
        }
    }
}

/// RTSP connection reader: parses responses and `$` frames.
struct Conn {
    stream: TcpStream,
    buf: Vec<u8>,
    start: usize,
}

struct Response {
    code: u16,
    req: Request,
}

impl Conn {
    /// Reads once and handles every complete message. Ok(false) on EOF.
    fn pump(&mut self, sink: &Sink, responses: &mut VecDeque<Response>) -> io::Result<bool> {
        if self.start > 0 && (self.start == self.buf.len() || self.start > 1 << 20) {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        let old = self.buf.len();
        self.buf.resize(old + 256 * 1024, 0);
        let n = match self.stream.read(&mut self.buf[old..]) {
            Ok(n) => n,
            Err(e) => {
                self.buf.truncate(old);
                return Err(e);
            }
        };
        self.buf.truncate(old + n);
        if n == 0 {
            return Ok(false);
        }
        loop {
            match parse(&self.buf[self.start..]) {
                Parsed::Incomplete => break,
                Parsed::Interleaved(ch, len) => {
                    let frame = &self.buf[self.start + 4..self.start + len];
                    match ch {
                        0 => sink.rtp(frame),
                        1 => sink.rtcp(frame),
                        _ => {}
                    }
                    self.start += len;
                }
                Parsed::Request(req, len) => {
                    self.start += len;
                    if req.method.starts_with("RTSP/") {
                        let code = req.uri.parse().unwrap_or(500);
                        responses.push_back(Response { code, req: *req });
                    }
                }
                Parsed::Invalid(len) => self.start += len,
            }
        }
        Ok(true)
    }

    fn wait_response(&mut self, sink: &Sink) -> Result<Response, RemoteError> {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let mut responses = VecDeque::new();
        loop {
            if let Some(r) = responses.pop_front() {
                return Ok(r);
            }
            if Instant::now() > deadline {
                return Err(RemoteError {
                    code: None,
                    msg: "timeout waiting for RTSP reply".into(),
                });
            }
            if !self.pump(sink, &mut responses)? {
                return Err(RemoteError {
                    code: None,
                    msg: "connection closed by remote".into(),
                });
            }
        }
    }
}

fn send_request(
    w: &Mutex<TcpStream>,
    method: &str,
    url: &str,
    cseq: u32,
    extra: &str,
) -> io::Result<()> {
    let msg = format!(
        "{method} {url} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: {}/{}\r\n{extra}\r\n",
        crate::APP_NAME,
        crate::VERSION
    );
    lock(w).write_all(msg.as_bytes())
}

fn bind_udp_pair(rcvbuf: usize) -> io::Result<(UdpSocket, UdpSocket)> {
    for _ in 0..64 {
        let a = UdpSocket::bind("0.0.0.0:0")?;
        let p = a.local_addr()?.port();
        if p % 2 == 1 || p == u16::MAX {
            continue;
        }
        if let Ok(b) = UdpSocket::bind(("0.0.0.0", p + 1)) {
            set_rcvbuf(&a, rcvbuf);
            return Ok((a, b));
        }
    }
    Err(io::Error::other("no free UDP port pair"))
}

fn set_rcvbuf(s: &UdpSocket, bytes: usize) {
    if bytes == 0 {
        return;
    }
    let v = bytes.min(i32::MAX as usize) as i32;
    if let Err(e) = crate::sys::set_int_opt(
        s.as_raw_fd(),
        crate::sys::SOL_SOCKET,
        crate::sys::SO_RCVBUF,
        v,
    ) {
        log_debug!("SO_RCVBUF {bytes}: {e}");
    }
}

/// A live RTSP session with a remote SAT>IP server for one tuner.
pub struct RemoteSession {
    writer: Arc<Mutex<TcpStream>>,
    control: String,
    session: String,
    cseq: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    pids: String,
    pub bytes: Arc<AtomicU64>,
    pub tcp: bool,
}

impl RemoteSession {
    /// Connects, tunes (`SETUP` + `PLAY`) and starts receiving.
    pub fn open(
        target: &RemoteTarget,
        query: &str,
        buffer: Arc<TsBuffer>,
        signal: Arc<SignalStats>,
        label: &str,
    ) -> Result<RemoteSession, RemoteError> {
        let addr = resolve(&target.host, target.port)?;
        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        stream.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
        let writer = Arc::new(Mutex::new(stream.try_clone()?));
        let sink = Sink {
            buffer,
            signal,
            bytes: Arc::new(AtomicU64::new(0)),
        };
        let mut conn = Conn {
            stream,
            buf: Vec::with_capacity(512 * 1024),
            start: 0,
        };
        let base = format!("rtsp://{}:{}/", host_for_url(addr.ip()), target.port);
        let udp = if target.tcp {
            None
        } else {
            Some(bind_udp_pair(target.rcvbuf)?)
        };
        let transport = match &udp {
            None => "RTP/AVP/TCP;interleaved=0-1".to_string(),
            Some((rtp, _)) => {
                let p = rtp.local_addr()?.port();
                format!("RTP/AVP;unicast;client_port={}-{}", p, p + 1)
            }
        };
        let cseq = Arc::new(AtomicU32::new(1));
        let next = |c: &AtomicU32| c.fetch_add(1, Relaxed);
        send_request(
            &writer,
            "SETUP",
            &format!("{base}?{query}&pids=none"),
            next(&cseq),
            &format!("Transport: {transport}\r\n"),
        )?;
        let r = conn.wait_response(&sink)?;
        if r.code != 200 {
            return Err(RemoteError {
                code: Some(r.code),
                msg: String::from_utf8_lossy(&r.req.body).into_owned(),
            });
        }
        let sess_hdr = r.req.header("Session").unwrap_or("").to_string();
        let session = sess_hdr.split(';').next().unwrap_or("").trim().to_string();
        if session.is_empty() {
            return Err(RemoteError {
                code: Some(200),
                msg: "SETUP reply without Session".into(),
            });
        }
        let timeout = sess_hdr
            .split(';')
            .find_map(|p| p.trim().strip_prefix("timeout="))
            .and_then(parse_int)
            .filter(|t| *t > 0)
            .unwrap_or(30) as u64;
        let stream_id = r
            .req
            .header("com.ses.streamID")
            .and_then(parse_int)
            .unwrap_or(1);
        let control = format!("{base}stream={stream_id}");
        let sess_line = format!("Session: {session}\r\n");
        send_request(&writer, "PLAY", &control, next(&cseq), &sess_line)?;
        let r = conn.wait_response(&sink)?;
        if r.code != 200 {
            let _ = send_request(&writer, "TEARDOWN", &control, next(&cseq), &sess_line);
            return Err(RemoteError {
                code: Some(r.code),
                msg: String::from_utf8_lossy(&r.req.body).into_owned(),
            });
        }
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let keepalive = Duration::from_secs((timeout / 2).clamp(5, 25));
        log_info!(
            "{label}: SAT>IP session {session} on {}:{} ({})",
            target.host,
            target.port,
            if target.tcp { "RTP/TCP" } else { "RTP/UDP" }
        );
        // Control (and, in TCP mode, media) thread.
        {
            let (stop, failed, writer, cseq) =
                (stop.clone(), failed.clone(), writer.clone(), cseq.clone());
            let (control, sess_line, label, sink) = (
                control.clone(),
                sess_line.clone(),
                label.to_string(),
                sink.clone(),
            );
            thread::Builder::new()
                .name(format!("satipc-{label}"))
                .spawn(move || {
                    control_loop(
                        &mut conn, &sink, &writer, &cseq, &control, &sess_line, keepalive, &stop,
                        &failed, &label,
                    )
                })?;
        }
        if let Some((rtp, rtcp)) = udp {
            let (stop, failed, sink) = (stop.clone(), failed.clone(), sink.clone());
            let label = label.to_string();
            thread::Builder::new()
                .name(format!("satipc-udp-{label}"))
                .spawn(move || udp_loop(rtp, rtcp, &sink, &stop, &failed))?;
        }
        Ok(RemoteSession {
            writer,
            control,
            session,
            cseq,
            stop,
            failed,
            pids: "none".into(),
            bytes: sink.bytes,
            tcp: target.tcp,
        })
    }

    /// True once the remote connection is known to be dead.
    pub fn is_failed(&self) -> bool {
        self.failed.load(Relaxed)
    }

    /// Asks the remote for exactly this PID set (`all`, `none`, `0,17,…`).
    pub fn set_pids(&mut self, pids: &str) {
        if self.pids == pids || self.is_failed() {
            return;
        }
        let url = format!("{}?pids={pids}", self.control);
        let c = self.cseq.fetch_add(1, Relaxed);
        if let Err(e) = send_request(
            &self.writer,
            "PLAY",
            &url,
            c,
            &format!("Session: {}\r\n", self.session),
        ) {
            log_warn!("SAT>IP {}: PID update failed: {e}", self.control);
            self.failed.store(true, Relaxed);
            return;
        }
        self.pids = pids.to_string();
    }
}

impl Drop for RemoteSession {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
        if !self.is_failed() {
            let c = self.cseq.fetch_add(1, Relaxed);
            let w = lock(&self.writer);
            let _ = w.set_write_timeout(Some(Duration::from_secs(1)));
            drop(w);
            let _ = send_request(
                &self.writer,
                "TEARDOWN",
                &self.control,
                c,
                &format!("Session: {}\r\n", self.session),
            );
        }
        let _ = lock(&self.writer).shutdown(Shutdown::Both);
    }
}

#[allow(clippy::too_many_arguments)]
fn control_loop(
    conn: &mut Conn,
    sink: &Sink,
    writer: &Mutex<TcpStream>,
    cseq: &AtomicU32,
    control: &str,
    sess_line: &str,
    keepalive: Duration,
    stop: &AtomicBool,
    failed: &AtomicBool,
    label: &str,
) {
    let mut responses = VecDeque::new();
    let mut last_ka = Instant::now();
    let mut pending: Option<Instant> = None;
    while !stop.load(Relaxed) {
        match conn.pump(sink, &mut responses) {
            Ok(true) => {}
            Ok(false) => {
                if !stop.load(Relaxed) {
                    log_warn!("{label}: remote closed the RTSP connection");
                    failed.store(true, Relaxed);
                }
                return;
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            }
            Err(e) => {
                if !stop.load(Relaxed) {
                    log_warn!("{label}: RTSP connection error: {e}");
                    failed.store(true, Relaxed);
                }
                return;
            }
        }
        while let Some(r) = responses.pop_front() {
            pending = None;
            if r.code != 200 {
                log_warn!(
                    "{label}: remote replied {} {}",
                    r.code,
                    String::from_utf8_lossy(&r.req.body)
                );
                if r.code == 454 {
                    failed.store(true, Relaxed);
                    return;
                }
            }
        }
        if pending.is_some_and(|t| t.elapsed() > KEEPALIVE_DEADLINE) {
            log_warn!("{label}: no answer to keep-alive, remote considered dead");
            failed.store(true, Relaxed);
            return;
        }
        if last_ka.elapsed() >= keepalive {
            last_ka = Instant::now();
            let c = cseq.fetch_add(1, Relaxed);
            if send_request(writer, "GET_PARAMETER", control, c, sess_line).is_err() {
                if !stop.load(Relaxed) {
                    failed.store(true, Relaxed);
                }
                return;
            }
            pending.get_or_insert_with(Instant::now);
        }
    }
}

fn udp_loop(rtp: UdpSocket, rtcp: UdpSocket, sink: &Sink, stop: &AtomicBool, failed: &AtomicBool) {
    let _ = rtp.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = rtcp.set_nonblocking(true);
    let mut b = vec![0u8; 65536];
    let mut last_rtcp = now_ms();
    while !stop.load(Relaxed) && !failed.load(Relaxed) {
        match rtp.recv(&mut b) {
            Ok(n) => sink.rtp(&b[..n]),
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            }
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
        if now_ms().saturating_sub(last_rtcp) >= 500 {
            last_rtcp = now_ms();
            while let Ok(n) = rtcp.recv(&mut b) {
                sink.rtcp(&b[..n]);
            }
        }
    }
}

/// Builds the remote targets and adapter descriptions for `-s` entries.
/// Returns (target, delsys, count) triples in order.
pub fn resolve_servers(
    specs: &[ServerSpec],
    default_tcp: bool,
    default_http: u16,
    rcvbuf: usize,
    all_pids: bool,
) -> Vec<(Arc<RemoteTarget>, u32, u32)> {
    let mut out = Vec::new();
    for spec in specs {
        let tcp = default_tcp ^ spec.invert_transport;
        let (caps, port) = match spec.delsys {
            Some(d) => (vec![(d, spec.count)], spec.rtsp_port),
            None => {
                let http = spec.http_port.unwrap_or(default_http);
                let mut res = None;
                for attempt in 1..=3 {
                    match probe(&spec.host, http, &spec.xml_path) {
                        Ok(p) => {
                            res = Some(p);
                            break;
                        }
                        Err(e) => {
                            log_warn!(
                                "SAT>IP {}:{http}{}: attempt {attempt}/3 failed: {e}",
                                spec.host,
                                spec.xml_path
                            );
                            if attempt < 3 {
                                thread::sleep(Duration::from_secs(2));
                            }
                        }
                    }
                }
                match res {
                    Some(p) if !p.caps.is_empty() => {
                        log_info!(
                            "SAT>IP {}: \"{}\" offers {}",
                            spec.host,
                            p.name.as_deref().unwrap_or("?"),
                            p.caps
                                .iter()
                                .map(|(d, n)| format!("{}x{}", n, DELSYS.name(*d)))
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        (p.caps, spec.rtsp_port.or(p.rtsp_port))
                    }
                    _ => {
                        log_error!(
                            "SAT>IP {}: capabilities unknown, assuming 1 DVB-S2 tuner \
                             (use -s dvbs2-N:{} to fix the count)",
                            spec.host,
                            spec.host
                        );
                        (vec![(sys::DVBS2, 1)], spec.rtsp_port)
                    }
                }
            }
        };
        let target = Arc::new(RemoteTarget {
            host: spec.host.clone(),
            port: port.unwrap_or(554),
            fe: spec.fe,
            tcp,
            rcvbuf,
            all_pids,
        });
        for (d, n) in caps {
            out.push((target.clone(), d, n));
        }
    }
    out
}

/// True when `ip` is a loopback or private address (for log hints).
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback(),
        IpAddr::V6(v) => v.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_specs() {
        let s = parse_server("10.0.20.19").unwrap();
        assert_eq!(
            (s.host.as_str(), s.rtsp_port, s.delsys),
            ("10.0.20.19", None, None)
        );
        let s = parse_server("dvbs2:10.0.20.19:554").unwrap();
        assert_eq!(s.delsys, Some(sys::DVBS2));
        assert_eq!((s.rtsp_port, s.count), (Some(554), 1));
        let s = parse_server("*dvbt-4:2@192.168.1.100/sat.example.com:555").unwrap();
        assert!(s.invert_transport);
        assert_eq!(s.delsys, Some(sys::DVBT));
        assert_eq!((s.count, s.fe), (4, Some(2)));
        assert_eq!(
            (s.host.as_str(), s.rtsp_port),
            ("sat.example.com", Some(555))
        );
        let s = parse_server("~casa.local:8554").unwrap();
        assert_eq!((s.host.as_str(), s.rtsp_port), ("casa.local", Some(8554)));
        assert!(parse_server("dvbs2:").is_err());
        assert!(parse_server("host:notaport").is_err());
        let x = parse_xml_url("http://10.0.0.5:8080/desc.xml").unwrap();
        assert_eq!((x.host.as_str(), x.http_port), ("10.0.0.5", Some(8080)));
        assert_eq!(x.xml_path, "/desc.xml");
        assert!(parse_xml_url("https://x/").is_err());
    }

    #[test]
    fn capabilities_and_description() {
        assert_eq!(
            parse_caps("DVBS2-8,DVBT-1, DVBC-2,FOO-3,DVBT2-0"),
            vec![(sys::DVBS2, 8), (sys::DVBT, 1), (sys::DVBC_ANNEX_A, 2)]
        );
        let p = parse_description(
            "HTTP/1.0 200 OK\r\nX-SATIP-RTSP-Port: 8554",
            "<root><friendlyName>casa</friendlyName><satip:X_SATIPCAP xmlns:satip=\"urn:ses-com:satip\">DVBS2-8</satip:X_SATIPCAP></root>",
        );
        assert_eq!(p.caps, vec![(sys::DVBS2, 8)]);
        assert_eq!(p.rtsp_port, Some(8554));
        assert_eq!(p.name.as_deref(), Some("casa"));
    }

    #[test]
    fn tuning_query_round_trips() {
        for q in [
            "src=1&freq=11494&pol=h&ro=0.35&msys=dvbs2&mtype=8psk&plts=on&sr=22000&fec=23",
            "src=2&freq=10970.5&pol=v&msys=dvbs2&sr=27900&isi=5&plsm=gold&plsc=131070",
            "freq=506&msys=dvbt2&bw=8&tmode=32k&mtype=256qam&gi=1128&plp=1&t2id=3&sm=0",
            "freq=1.5&msys=dvbt&bw=1.712&gi=14",
            "freq=346&msys=dvbc&sr=6900&mtype=256qam&specinv=1",
        ] {
            let mut a = Transponder::default();
            a.apply_query(q);
            let mut b = Transponder::default();
            b.apply_query(&tuning_query(&a, None));
            assert_eq!(a, b, "query {q} -> {}", tuning_query(&a, None));
        }
        let mut t = Transponder::default();
        t.apply_query("freq=11494&msys=dvbs2&pol=h&sr=22000");
        assert!(tuning_query(&t, Some(3)).contains("&fe=3&"));
        assert_eq!(scaled(1_712_000, 1_000_000), "1.712");
        assert_eq!(scaled(10_970_500, 1000), "10970.5");
    }

    #[test]
    fn rtp_and_rtcp_parsing() {
        let mut p = vec![0x80, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1];
        p.extend_from_slice(&[0x47; 188]);
        assert_eq!(rtp_payload(&p).unwrap().len(), 188);
        // CSRC count 1 + extension of 1 word + 4 bytes of padding
        let mut q = vec![0xb1, 33, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 9, 9, 9, 9];
        q.extend_from_slice(&[0xbe, 0xde, 0, 1, 1, 2, 3, 4]);
        q.extend_from_slice(&[0x47; 188]);
        q.extend_from_slice(&[0, 0, 0, 4]);
        assert_eq!(rtp_payload(&q).unwrap(), &[0x47; 188][..]);
        assert!(rtp_payload(&[0x40; 20]).is_none());
        let rtcp = crate::output::build_rtcp(
            1,
            2,
            3,
            "ver=1.0;src=1;tuner=1,200,1,12,11494,h,dvbs2,8psk,on,0.35,22000,23;pids=0",
        );
        assert_eq!(parse_rtcp_signal(&rtcp), Some((200, true, 12)));
        assert_eq!(parse_rtcp_signal(b"nothing"), None);
    }

    #[test]
    fn pid_requests() {
        let set = |v: &[u16]| v.iter().copied().collect::<BTreeSet<u16>>();
        assert_eq!(pids_param(&set(&[0, 17, 256]), false), "0,17,256");
        assert_eq!(pids_param(&set(&[0, 17]), true), "all");
        assert_eq!(pids_param(&set(&[]), true), "none");
        assert_eq!(pids_param(&set(&[crate::dvb::PID_ALL]), false), "all");
    }

    #[test]
    fn buffer_bounds() {
        let b = TsBuffer::new(1000);
        b.push(&[1; 600]);
        b.push(&[2; 600]); // dropped: would exceed the bound
        assert_eq!(b.len(), 600);
        assert_eq!(b.dropped.load(Relaxed), 600);
        let mut out = [0u8; 400];
        assert_eq!(b.pop(&mut out, Duration::from_millis(1)), 400);
        b.push(&[3; 300]);
        let mut out = [0u8; 1000];
        assert_eq!(b.pop(&mut out, Duration::from_millis(1)), 500);
        assert_eq!(&out[..200], &[1; 200][..]);
        assert_eq!(&out[200..500], &[3; 300][..]);
        assert_eq!(b.pop(&mut out, Duration::from_millis(5)), 0);
        assert!(b.is_empty());
    }
}
