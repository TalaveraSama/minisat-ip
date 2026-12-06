//! Small helpers: time, randomness, lenient number parsing, JSON escaping.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since process start (monotonic clock).
pub fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Seconds since the UNIX epoch (wall clock).
pub fn unix_time() -> (u64, u32) {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (d.as_secs(), d.subsec_millis())
}

/// Converts days since 1970-01-01 to (year, month, day). H. Hinnant's algorithm.
pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Timestamp used in log lines: `dd/mm HH:MM:SS.mmm` (UTC).
pub fn log_timestamp() -> String {
    let (secs, ms) = unix_time();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (_, m, d) = civil_from_days(days);
    format!(
        "{:02}/{:02} {:02}:{:02}:{:02}.{:03}",
        d,
        m,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60,
        ms
    )
}

/// RFC 1123 date, as used by HTTP/RTSP `Date:` headers.
pub fn http_date(secs: u64) -> String {
    const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MO: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        WD[(days % 7) as usize],
        d,
        MO[(m - 1) as usize],
        y,
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

pub fn http_date_now() -> String {
    http_date(unix_time().0)
}

/// Random 32-bit value: /dev/urandom, falling back to the std SipHash keys.
pub fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut b).is_ok() {
            return u32::from_ne_bytes(b);
        }
    }
    let mut h = RandomState::new().build_hasher();
    h.write_u64(now_ms());
    h.finish() as u32
}

/// Like C `atoi`: optional sign, leading digits, garbage after is ignored.
pub fn parse_int(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let (neg, rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let digits = rest.bytes().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let v: i64 = rest[..digits].parse().ok()?;
    Some(if neg { -v } else { v })
}

pub fn parse_int_or(s: &str, default: i64) -> i64 {
    parse_int(s).unwrap_or(default)
}

/// Parses a decimal number and multiplies it (`"11494.5"`, 1000 -> 11494500).
pub fn parse_scaled(s: &str, mul: f64) -> Option<i64> {
    let s = s.trim();
    let end = s
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && i == 0)))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let v: f64 = s[..end].parse().ok()?;
    let r = (v * mul).round();
    if r.is_finite() && r.abs() < i64::MAX as f64 {
        Some(r as i64)
    } else {
        None
    }
}

/// Escapes a string for inclusion inside JSON double quotes.
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Escapes text for XML element content.
pub fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Local address the kernel would use to reach `dest` (no packet is sent).
pub fn local_ip_for(dest: IpAddr) -> Option<IpAddr> {
    let bind: SocketAddr = match dest {
        IpAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let s = UdpSocket::bind(bind).ok()?;
    s.connect((dest, 9)).ok()?;
    let ip = s.local_addr().ok()?.ip();
    if ip.is_unspecified() {
        None
    } else {
        Some(ip)
    }
}

/// Best guess of the primary LAN address of this machine.
pub fn default_local_ip() -> IpAddr {
    local_ip_for(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)))
        .or_else(|| local_ip_for(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250))))
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

/// Formats an IP for use in URLs (IPv6 gets brackets).
pub fn host_for_url(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => format!("[{v6}]"),
        },
    }
}

/// Unwraps IPv4-mapped IPv6 addresses so they print as dotted quads.
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip),
        v4 => v4,
    }
}

/// Case-insensitive ASCII prefix test.
pub fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// Case-insensitive ASCII substring search, returns byte offset.
pub fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=h.len() - n.len()).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_796_587_200), "Sun, 06 Dec 2026 20:00:00 GMT");
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }

    #[test]
    fn ints() {
        assert_eq!(parse_int("42abc"), Some(42));
        assert_eq!(parse_int("-7"), Some(-7));
        assert_eq!(parse_int("x"), None);
        assert_eq!(parse_scaled("11494.5", 1000.0), Some(11_494_500));
        assert_eq!(parse_scaled("8", 1_000_000.0), Some(8_000_000));
        assert_eq!(parse_scaled("abc", 1.0), None);
    }

    #[test]
    fn escaping() {
        assert_eq!(json_escape("a\"b\\c\n"), "a\\\"b\\\\c\\n");
        assert_eq!(xml_escape("<a&b>"), "&lt;a&amp;b&gt;");
        assert!(starts_with_ci("Session: 1", "session:"));
        assert_eq!(
            find_ci("xx DEVICEID.SES.COM: 3", "deviceid.ses.com:"),
            Some(3)
        );
    }
}
