//! RTSP/HTTP request parsing and response formatting (minisatip compatible).

use crate::util::{find_ci, http_date_now, parse_int};
use std::io::{self, Read};
use std::net::IpAddr;

/// Requests larger than this are rejected (minisatip RBUF is 64 KiB too).
pub const MAX_REQUEST: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub uri: String,
    pub protocol: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn cseq(&self) -> Option<u32> {
        self.header("CSeq")
            .and_then(parse_int)
            .filter(|v| *v >= 0)
            .map(|v| v as u32)
    }

    /// Session id from the `Session:` header (`12345678;timeout=30`).
    pub fn session(&self) -> Option<u32> {
        let v = self.header("Session")?;
        let id = v.split(';').next()?.trim();
        id.parse::<u64>().ok().map(|v| v as u32)
    }

    /// Query part of the URI (`msys=dvbs2&freq=...`), if any.
    pub fn query(&self) -> Option<&str> {
        self.uri.split_once('?').map(|(_, q)| q)
    }

    /// Path of the URI without scheme/host and query.
    pub fn path(&self) -> &str {
        let mut u = self.uri.as_str();
        if let Some(rest) = u
            .strip_prefix("rtsp://")
            .or_else(|| u.strip_prefix("http://"))
        {
            u = rest.find('/').map(|i| &rest[i..]).unwrap_or("/");
        }
        u.split('?').next().unwrap_or("/")
    }

    /// `stream=N` from the path, if present.
    pub fn stream_id(&self) -> Option<usize> {
        let p = self.path();
        let i = find_ci(p, "stream=")?;
        let digits: String = p[i + 7..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        digits.parse().ok()
    }

    pub fn user_agent(&self) -> Option<&str> {
        self.header("User-Agent").or_else(|| self.header("Server"))
    }
}

/// Result of feeding bytes to the parser.
#[derive(Debug, PartialEq, Eq)]
pub enum Parsed {
    /// Need more bytes.
    Incomplete,
    /// A request and how many bytes it used.
    Request(Box<Request>, usize),
    /// An interleaved `$` frame (channel, consumed bytes) to skip.
    Interleaved(u8, usize),
    /// Garbage: drop this many bytes.
    Invalid(usize),
}

pub fn parse(buf: &[u8]) -> Parsed {
    if buf.is_empty() {
        return Parsed::Incomplete;
    }
    if buf[0] == b'$' {
        if buf.len() < 4 {
            return Parsed::Incomplete;
        }
        let len = u16::from_be_bytes([buf[2], buf[3]]) as usize + 4;
        return if buf.len() >= len {
            Parsed::Interleaved(buf[1], len)
        } else {
            Parsed::Incomplete
        };
    }
    // Skip stray CR/LF between requests.
    let skip = buf
        .iter()
        .take_while(|b| **b == b'\r' || **b == b'\n')
        .count();
    if skip > 0 {
        return Parsed::Invalid(skip);
    }
    let Some(end) = find_header_end(buf) else {
        return if buf.len() > MAX_REQUEST {
            Parsed::Invalid(buf.len())
        } else {
            Parsed::Incomplete
        };
    };
    let head = String::from_utf8_lossy(&buf[..end.0]);
    let mut lines = head.split('\n').map(|l| l.trim_end_matches('\r'));
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let (Some(method), Some(uri)) = (parts.next(), parts.next()) else {
        return Parsed::Invalid(end.1);
    };
    let protocol = parts.next().unwrap_or("HTTP/1.0").to_string();
    let mut headers = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut req = Request {
        method: method.to_ascii_uppercase(),
        uri: uri.to_string(),
        protocol,
        headers,
        body: Vec::new(),
    };
    let clen = req
        .header("Content-Length")
        .and_then(parse_int)
        .unwrap_or(0)
        .clamp(0, MAX_REQUEST as i64) as usize;
    if buf.len() < end.1 + clen {
        return Parsed::Incomplete;
    }
    req.body = buf[end.1..end.1 + clen].to_vec();
    Parsed::Request(Box::new(req), end.1 + clen)
}

/// Returns (end of header text, start of body).
fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    let lim = buf.len().min(MAX_REQUEST + 4);
    for i in 0..lim {
        if buf[i..].starts_with(b"\r\n\r\n") {
            return Some((i, i + 4));
        }
        if buf[i..].starts_with(b"\n\n") {
            return Some((i, i + 2));
        }
    }
    None
}

/// Incremental reader returning complete requests from a stream.
pub struct RequestReader {
    buf: Vec<u8>,
}

impl Default for RequestReader {
    fn default() -> Self {
        RequestReader {
            buf: Vec::with_capacity(4096),
        }
    }
}

impl RequestReader {
    /// Blocks until a request arrives. Ok(None) on EOF.
    pub fn next<R: Read>(&mut self, r: &mut R) -> io::Result<Option<Request>> {
        loop {
            loop {
                match parse(&self.buf) {
                    Parsed::Incomplete => break,
                    Parsed::Request(req, n) => {
                        self.buf.drain(..n);
                        return Ok(Some(*req));
                    }
                    Parsed::Interleaved(_, n) | Parsed::Invalid(n) => {
                        self.buf.drain(..n);
                    }
                }
            }
            let mut tmp = [0u8; 4096];
            let n = r.read(&mut tmp)?;
            if n == 0 {
                return Ok(None);
            }
            self.buf.extend_from_slice(&tmp[..n]);
        }
    }
}

/// Client transport requested in RTSP SETUP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportSpec {
    Udp {
        client_port: u16,
        destination: Option<IpAddr>,
        multicast: bool,
        ttl: u32,
    },
    Tcp,
}

/// Parses `RTP/AVP;unicast;client_port=5000-5001` style headers
/// (minisatip `decode_transport`).
pub fn parse_transport(v: &str) -> Option<TransportSpec> {
    let mut tcp = false;
    let mut multicast = false;
    let mut port: Option<u16> = None;
    let mut dest = None;
    let mut ttl = 0u32;
    for (i, tok) in v.split(';').map(str::trim).enumerate() {
        let (k, val) = tok.split_once('=').unwrap_or((tok, ""));
        if i == 0 {
            let up = k.to_ascii_uppercase();
            if up == "RTP/AVP/TCP" {
                tcp = true;
            } else if up != "RTP/AVP" && up != "RTP/AVP/UDP" {
                return None;
            }
            continue;
        }
        match k.to_ascii_lowercase().as_str() {
            "multicast" => multicast = true,
            "unicast" => multicast = false,
            "ttl" => ttl = parse_int(val).unwrap_or(0).clamp(0, 255) as u32,
            "client_port" | "port" => {
                port = val
                    .split('-')
                    .next()
                    .and_then(|p| p.trim().parse::<u16>().ok())
                    .filter(|p| *p > 0)
            }
            "destination" => dest = val.trim().parse::<IpAddr>().ok(),
            "interleaved" => tcp = true,
            _ => {}
        }
    }
    if tcp {
        return Some(TransportSpec::Tcp);
    }
    if !multicast && port.is_none() {
        return None;
    }
    Some(TransportSpec::Udp {
        client_port: port.unwrap_or(0),
        destination: dest,
        multicast,
        ttl: if multicast && ttl == 0 { 1 } else { ttl },
    })
}

pub fn status_text(code: u16) -> (u16, &'static str) {
    match code {
        200 => (200, "OK"),
        400 => (400, "Bad Request"),
        403 => (403, "Forbidden"),
        404 => (404, "Not Found"),
        405 => (405, "Method Not Allowed"),
        454 => (454, "Session Not Found"),
        500 => (500, "Internal Server Error"),
        501 => (501, "Not Implemented"),
        _ => (503, "Service Unavailable"),
    }
}

/// Response builder following minisatip `http_response`.
pub struct Response {
    pub code: u16,
    pub headers: Vec<String>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(code: u16) -> Response {
        Response {
            code,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn header(mut self, h: impl Into<String>) -> Response {
        self.headers.push(h.into());
        self
    }

    pub fn body(mut self, content_type: &str, body: impl Into<Vec<u8>>) -> Response {
        self.headers.push(format!("Content-Type: {content_type}"));
        self.body = body.into();
        self
    }

    /// Error body used by SAT>IP (`No-More: frontends`).
    pub fn error(code: u16, text: Option<&str>) -> Response {
        let r = Response::new(code);
        match text {
            Some(t) if code == 403 || code == 503 => r.body("text/parameters", t),
            _ => r,
        }
    }

    /// Serializes the response. `rtsp` adds CSeq/Session, `head` omits body.
    pub fn render(
        &self,
        protocol: &str,
        cseq: Option<u32>,
        session: Option<u32>,
        head: bool,
    ) -> Vec<u8> {
        let (code, text) = status_text(self.code);
        let rtsp = protocol.starts_with("RTSP");
        let mut s = format!("{protocol} {code} {text}\r\n");
        if code != 501 {
            s.push_str(&format!(
                "Date: {}\r\nServer: {}/{}\r\n",
                http_date_now(),
                crate::APP_NAME,
                crate::VERSION
            ));
        }
        if rtsp {
            if let Some(c) = cseq {
                s.push_str(&format!("CSeq: {c}\r\n"));
            }
            let has_session = self.headers.iter().any(|h| h.starts_with("Session:"));
            if let (Some(id), false, false) = (session, has_session, code == 454 || code == 404) {
                s.push_str(&format!("Session: {id:010}\r\n"));
            }
        }
        if code == 501 && self.headers.is_empty() {
            s.push_str("Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n");
        }
        for h in &self.headers {
            s.push_str(h);
            s.push_str("\r\n");
        }
        if !self.body.is_empty() || !rtsp {
            s.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        s.push_str("\r\n");
        let mut out = s.into_bytes();
        if !head {
            out.extend_from_slice(&self.body);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtsp_setup() {
        let raw = b"SETUP rtsp://10.0.0.1:554/?src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=0,17 RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP;unicast;client_port=5000-5001\r\n\r\nOPTIONS";
        let Parsed::Request(r, n) = parse(raw) else {
            panic!()
        };
        assert_eq!(&raw[n..], b"OPTIONS");
        assert_eq!(r.method, "SETUP");
        assert_eq!(r.cseq(), Some(2));
        assert_eq!(r.path(), "/");
        assert!(r.query().unwrap().contains("freq=11494"));
        assert_eq!(
            parse_transport(r.header("transport").unwrap()),
            Some(TransportSpec::Udp {
                client_port: 5000,
                destination: None,
                multicast: false,
                ttl: 0
            })
        );
    }

    #[test]
    fn stream_and_session() {
        let raw =
            b"PLAY rtsp://h/stream=3?addpids=18 RTSP/1.0\r\nSession: 0123456789;timeout=60\r\n\r\n";
        let Parsed::Request(r, _) = parse(raw) else {
            panic!()
        };
        assert_eq!(r.stream_id(), Some(3));
        assert_eq!(r.session(), Some(123456789));
        assert_eq!(r.query(), Some("addpids=18"));
    }

    #[test]
    fn interleaved_and_partial() {
        assert_eq!(parse(b"$\x01\x00\x02ab"), Parsed::Interleaved(1, 6));
        assert_eq!(parse(b"$\x01\x00\x09ab"), Parsed::Incomplete);
        assert_eq!(parse(b"OPTIONS * RTSP/1.0\r\n"), Parsed::Incomplete);
        let mut rr = RequestReader::default();
        let mut data: &[u8] = b"$\x00\x00\x01x\r\nOPTIONS * RTSP/1.0\r\nCSeq: 9\r\n\r\n";
        let r = rr.next(&mut data).unwrap().unwrap();
        assert_eq!(r.cseq(), Some(9));
        assert!(rr.next(&mut data).unwrap().is_none());
    }

    #[test]
    fn transports() {
        assert_eq!(
            parse_transport("RTP/AVP/TCP;interleaved=0-1"),
            Some(TransportSpec::Tcp)
        );
        assert_eq!(
            parse_transport("RTP/AVP;multicast;destination=239.1.1.1;port=6000-6001;ttl=3"),
            Some(TransportSpec::Udp {
                client_port: 6000,
                destination: Some("239.1.1.1".parse().unwrap()),
                multicast: true,
                ttl: 3
            })
        );
        assert_eq!(parse_transport("RTP/AVP;unicast"), None);
        assert_eq!(parse_transport("RAW/RAW/UDP;client_port=1"), None);
    }

    #[test]
    fn renders_responses() {
        let r = Response::error(503, Some("No-More: frontends")).render(
            "RTSP/1.0",
            Some(4),
            Some(42),
            false,
        );
        let s = String::from_utf8(r).unwrap();
        assert!(s.starts_with("RTSP/1.0 503 Service Unavailable\r\n"));
        assert!(s.contains("CSeq: 4\r\nSession: 0000000042\r\n"));
        assert!(s.ends_with("Content-Length: 18\r\n\r\nNo-More: frontends"));
        let s = String::from_utf8(Response::new(454).render("RTSP/1.0", Some(1), Some(5), false))
            .unwrap();
        assert!(!s.contains("Session:"));
        let s =
            String::from_utf8(Response::new(501).render("RTSP/1.0", None, None, false)).unwrap();
        assert!(s.contains("Public: OPTIONS"));
        assert!(!s.contains("Date:"));
        assert_eq!(status_text(777), (503, "Service Unavailable"));
    }
}
