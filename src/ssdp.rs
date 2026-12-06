//! SSDP discovery (UPnP announcements and M-SEARCH replies) for SAT>IP.

use crate::server::Server;
use crate::sys::udp_bind_reuse;
use crate::util::{default_local_ip, find_ci, http_date_now, local_ip_for, parse_int};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SSDP_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const SSDP_PORT: u16 = 1900;
const ST_SATIP: &str = "urn:ses-com:device:SatIPServer:1";
/// Re-announce well before CACHE-CONTROL max-age (1800 s) expires.
const ANNOUNCE_EVERY: Duration = Duration::from_secs(300);

fn server_header() -> String {
    format!("Linux/1.0 UPnP/1.1 {}/{}", crate::APP_NAME, crate::VERSION)
}

fn location(srv: &Server, local: IpAddr) -> String {
    format!(
        "http://{}/{}",
        crate::http::http_host(srv, local),
        srv.cfg.xml_path
    )
}

/// The three NOTIFY packets (rootdevice, uuid, SAT>IP device type).
pub fn notify_packets(srv: &Server, local: IpAddr, alive: bool) -> Vec<String> {
    let uuid = &srv.identity.uuid;
    let nts = [
        "upnp:rootdevice".to_string(),
        format!("uuid:{uuid}"),
        ST_SATIP.to_string(),
    ];
    let mut out = Vec::new();
    for (i, nt) in nts.iter().enumerate() {
        let mut p = format!("NOTIFY * HTTP/1.1\r\nHOST: {SSDP_ADDR}:{SSDP_PORT}\r\n");
        if alive {
            p.push_str("CACHE-CONTROL: max-age=1800\r\n");
        }
        p.push_str(&format!(
            "LOCATION: {}\r\nNT: {nt}\r\n",
            location(srv, local)
        ));
        p.push_str(&format!(
            "NTS: ssdp:{}\r\n",
            if alive { "alive" } else { "byebye" }
        ));
        if alive {
            p.push_str(&format!("SERVER: {}\r\n", server_header()));
        }
        if i == 1 {
            p.push_str(&format!("USN: uuid:{uuid}\r\n"));
        } else {
            p.push_str(&format!("USN: uuid:{uuid}::{nt}\r\n"));
        }
        p.push_str(&format!(
            "BOOTID.UPNP.ORG: {}\r\nCONFIGID.UPNP.ORG: 0\r\n",
            srv.identity.boot_id
        ));
        if alive {
            p.push_str(&format!(
                "DEVICEID.SES.COM: {}\r\n",
                srv.identity.device_id.load(Relaxed)
            ));
        }
        p.push_str("\r\n");
        out.push(p);
    }
    out
}

pub fn search_reply(srv: &Server, local: IpAddr, st: &str) -> String {
    let uuid = &srv.identity.uuid;
    let usn = if st.starts_with("uuid:") {
        format!("uuid:{uuid}")
    } else {
        format!("uuid:{uuid}::{st}")
    };
    format!(
        "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nDATE: {}\r\nEXT:\r\nLOCATION: {}\r\nSERVER: {}\r\nST: {st}\r\nUSN: {usn}\r\nBOOTID.UPNP.ORG: {}\r\nCONFIGID.UPNP.ORG: 0\r\nDEVICEID.SES.COM: {}\r\n\r\n",
        http_date_now(),
        location(srv, local),
        server_header(),
        srv.identity.boot_id,
        srv.identity.device_id.load(Relaxed)
    )
}

/// Value of an SSDP header (case-insensitive name).
pub fn header<'a>(msg: &'a str, name: &str) -> Option<&'a str> {
    msg.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// What to do with a received datagram.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Ignore,
    /// Reply to an M-SEARCH with this ST.
    Reply(String),
    /// Another server announced our DEVICEID: ask it to change.
    ConflictQuery,
    /// Our DEVICEID clashed during the claim window: take the next one.
    ChangeDeviceId,
}

pub fn classify(msg: &str, my_uuid: &str, my_device_id: u32, claim_window: bool) -> Action {
    if let Some(i) = find_ci(msg, "uuid:") {
        if msg[i + 5..].trim_start().starts_with(my_uuid) {
            return Action::Ignore;
        }
    }
    let did = header(msg, "DEVICEID.SES.COM").and_then(parse_int);
    if crate::util::starts_with_ci(msg, "NOTIFY") {
        return if did == Some(my_device_id as i64) {
            Action::ConflictQuery
        } else {
            Action::Ignore
        };
    }
    if !crate::util::starts_with_ci(msg, "M-SEARCH") {
        return Action::Ignore;
    }
    if find_ci(msg, "ssdp:discover").is_none() {
        return Action::Ignore;
    }
    if claim_window && did == Some(my_device_id as i64) {
        return Action::ChangeDeviceId;
    }
    let st = header(msg, "ST").unwrap_or("");
    let uuid_st = format!("uuid:{my_uuid}");
    if st == "ssdp:all" || st.eq_ignore_ascii_case(ST_SATIP) {
        Action::Reply(ST_SATIP.to_string())
    } else if st == "upnp:rootdevice" || st == uuid_st {
        Action::Reply(st.to_string())
    } else {
        Action::Ignore
    }
}

fn announce_ip(srv: &Server) -> IpAddr {
    match srv.cfg.bind {
        Some(ip) if !ip.is_unspecified() => ip,
        _ => default_local_ip(),
    }
}

fn send_notify(sock: &UdpSocket, srv: &Server, alive: bool) {
    let dest = SocketAddr::from((SSDP_ADDR, SSDP_PORT));
    for p in notify_packets(srv, announce_ip(srv), alive) {
        if let Err(e) = sock.send_to(p.as_bytes(), dest) {
            log_debug!("ssdp: send failed: {e}");
        }
    }
}

fn open_socket(srv: &Server) -> io::Result<UdpSocket> {
    let sock = udp_bind_reuse(Ipv4Addr::UNSPECIFIED, SSDP_PORT)?;
    let iface = match announce_ip(srv) {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
    };
    if let Err(e) = sock.join_multicast_v4(&SSDP_ADDR, &iface) {
        log_warn!("ssdp: join multicast on {iface}: {e}, retrying on any");
        sock.join_multicast_v4(&SSDP_ADDR, &Ipv4Addr::UNSPECIFIED)?;
    }
    sock.set_multicast_ttl_v4(4)?;
    sock.set_read_timeout(Some(Duration::from_secs(1)))?;
    Ok(sock)
}

pub fn run(srv: Arc<Server>, persist: impl Fn(u32)) {
    let sock = match open_socket(&srv) {
        Ok(s) => s,
        Err(e) => {
            log_error!("ssdp: cannot listen on port {SSDP_PORT}: {e} (discovery disabled)");
            return;
        }
    };
    log_info!(
        "ssdp: announcing {} as uuid:{} deviceid {}",
        location(&srv, announce_ip(&srv)),
        srv.identity.uuid,
        srv.identity.device_id.load(Relaxed)
    );
    send_notify(&sock, &srv, true);
    let mut last = Instant::now();
    let mut claim_start = Instant::now();
    let mut resent = false;
    let mut buf = [0u8; 2048];
    while !srv.shutdown.load(Relaxed) {
        // A second announcement shortly after start helps with packet loss.
        if (!resent && last.elapsed() > Duration::from_secs(3)) || last.elapsed() > ANNOUNCE_EVERY {
            send_notify(&sock, &srv, true);
            last = Instant::now();
            resent = true;
        }
        let (n, from) = match sock.recv_from(&mut buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let msg = String::from_utf8_lossy(&buf[..n]);
        let did = srv.identity.device_id.load(Relaxed);
        let claim = claim_start.elapsed() < Duration::from_secs(15);
        match classify(&msg, &srv.identity.uuid, did, claim) {
            Action::Ignore => {}
            Action::Reply(st) => {
                let local = local_ip_for(from.ip()).unwrap_or_else(|| announce_ip(&srv));
                log_debug!("ssdp: M-SEARCH from {from} for {st}");
                let _ = sock.send_to(search_reply(&srv, local, &st).as_bytes(), from);
            }
            Action::ConflictQuery => {
                log_info!("ssdp: {from} announced our DEVICEID.SES.COM {did}, asking it to change");
                let q = format!(
                    "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}:{SSDP_PORT}\r\nMAN: \"ssdp:discover\"\r\nST: {ST_SATIP}\r\nUSER-AGENT: {}\r\nDEVICEID.SES.COM: {did}\r\n\r\n",
                    server_header()
                );
                let _ = sock.send_to(q.as_bytes(), from);
            }
            Action::ChangeDeviceId => {
                let new = did % 255 + 1;
                srv.identity.device_id.store(new, Relaxed);
                log_warn!("ssdp: device id conflict with {from}, now using {new}");
                persist(new);
                claim_start = Instant::now();
                send_notify(&sock, &srv, true);
                last = Instant::now();
            }
        }
    }
    send_notify(&sock, &srv, false);
    log_info!("ssdp: byebye sent");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_messages() {
        let ms = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nST: urn:ses-com:device:SatIPServer:1\r\nMX: 2\r\n\r\n";
        assert_eq!(
            classify(ms, "abc", 1, false),
            Action::Reply(ST_SATIP.into())
        );
        let all = ms.replace("urn:ses-com:device:SatIPServer:1", "ssdp:all");
        assert_eq!(
            classify(&all, "abc", 1, false),
            Action::Reply(ST_SATIP.into())
        );
        let other = ms.replace(
            "urn:ses-com:device:SatIPServer:1",
            "urn:dial-multiscreen-org:service:dial:1",
        );
        assert_eq!(classify(&other, "abc", 1, false), Action::Ignore);
        let clash = format!("{}\r\nDEVICEID.SES.COM: 1\r\n\r\n", ms.trim_end());
        assert_eq!(classify(&clash, "abc", 1, true), Action::ChangeDeviceId);
        assert_eq!(
            classify(&clash, "abc", 1, false),
            Action::Reply(ST_SATIP.into())
        );
        let notify =
            "NOTIFY * HTTP/1.1\r\nUSN: uuid:zzz::upnp:rootdevice\r\nDEVICEID.SES.COM: 1\r\n\r\n";
        assert_eq!(classify(notify, "abc", 1, false), Action::ConflictQuery);
        assert_eq!(classify(notify, "zzz", 1, false), Action::Ignore);
        assert_eq!(classify(notify, "abc", 2, false), Action::Ignore);
    }
}
