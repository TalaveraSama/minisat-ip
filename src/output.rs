//! Stream outputs: RTP/UDP (batched with sendmmsg), RTP interleaved in the
//! RTSP TCP connection, and raw TS over HTTP. Plus RTCP reports.

use crate::sys::{self, IoVec, MMsgHdr, MsgHdr, HAVE_SENDMMSG};
use crate::ts::{pid_of, PidSet, TS_PACKET};
use crate::util::now_ms;
use std::io::{self, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, UdpSocket};
use std::os::raw::{c_uint, c_void};
use std::os::unix::io::AsRawFd;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Duration;

pub const RTP_HEADER: usize = 12;
/// TS packets per RTP datagram (7 * 188 + 12 fits a 1500 byte MTU).
pub const UDP_MAX_TS: usize = 7;
/// TS packets per RTP packet when interleaved in TCP (as minisatip).
pub const TCP_MAX_TS: usize = 42;
const MMSG_BATCH: usize = 64;

static SENDMMSG_OK: AtomicBool = AtomicBool::new(true);

/// Ordered, bounded writer for a TCP connection shared by RTSP replies and
/// media data. A slow client only fills its own queue, never the reader.
#[derive(Clone)]
pub struct TcpSink {
    tx: SyncSender<Vec<u8>>,
    alive: Arc<AtomicBool>,
}

impl TcpSink {
    pub fn spawn(stream: TcpStream, name: String, depth: usize) -> io::Result<TcpSink> {
        let (tx, rx) = sync_channel::<Vec<u8>>(depth.max(4));
        let alive = Arc::new(AtomicBool::new(true));
        let flag = alive.clone();
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let _ = stream.set_nodelay(true);
        std::thread::Builder::new().name(name).spawn(move || {
            let mut stream = stream;
            for buf in rx.iter() {
                if let Err(e) = stream.write_all(&buf) {
                    log_debug!("tcp writer stopped: {e}");
                    break;
                }
            }
            flag.store(false, Relaxed);
            let _ = stream.shutdown(Shutdown::Both);
        })?;
        Ok(TcpSink { tx, alive })
    }

    /// Queues data, waiting for room (used for protocol replies).
    pub fn send(&self, buf: Vec<u8>) -> bool {
        self.tx.send(buf).is_ok()
    }

    /// Queues data without blocking. Err(true) means the peer is gone.
    pub fn try_send(&self, buf: Vec<u8>) -> Result<(), bool> {
        match self.tx.try_send(buf) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(false),
            Err(TrySendError::Disconnected(_)) => {
                self.alive.store(false, Relaxed);
                Err(true)
            }
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Relaxed)
    }
}

pub enum Transport {
    Udp {
        rtp: UdpSocket,
        rtcp: UdpSocket,
        dest: SocketAddr,
        multicast: bool,
        ttl: u32,
    },
    RtspTcp(TcpSink),
    Http(TcpSink),
}

/// Reusable buffers owned by an adapter reader thread.
#[derive(Default)]
pub struct Scratch {
    buf: Vec<u8>,
    bounds: Vec<(usize, usize)>,
}

/// One client destination; counters are atomics so RTCP and the state page
/// can read them without touching the data path.
pub struct Output {
    pub transport: Transport,
    pub ssrc: u32,
    active: AtomicBool,
    seq: AtomicU16,
    pub packets: AtomicU64,
    pub bytes: AtomicU64,
    pub dropped: AtomicU64,
    last_send_ms: AtomicU64,
}

impl Output {
    pub fn new(transport: Transport) -> Output {
        Output {
            transport,
            ssrc: crate::util::random_u32(),
            active: AtomicBool::new(false),
            seq: AtomicU16::new(crate::util::random_u32() as u16),
            packets: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            last_send_ms: AtomicU64::new(now_ms()),
        }
    }

    /// Starts delivery (after the PLAY/GET reply has been queued).
    pub fn activate(&self) {
        self.active.store(true, Relaxed);
    }

    pub fn deactivate(&self) {
        self.active.store(false, Relaxed);
    }

    pub fn seq(&self) -> u16 {
        self.seq.load(Relaxed)
    }

    pub fn is_alive(&self) -> bool {
        match &self.transport {
            Transport::Udp { .. } => true,
            Transport::RtspTcp(s) | Transport::Http(s) => s.is_alive(),
        }
    }

    pub fn kind(&self) -> &'static str {
        match &self.transport {
            Transport::Udp {
                multicast: true, ..
            } => "rtp-multicast",
            Transport::Udp { .. } => "rtp-udp",
            Transport::RtspTcp(_) => "rtp-tcp",
            Transport::Http(_) => "http",
        }
    }

    pub fn destination(&self) -> String {
        match &self.transport {
            Transport::Udp { dest, .. } => dest.to_string(),
            _ => String::new(),
        }
    }

    /// Filters `data` (whole TS packets) by `pids` and sends it.
    pub fn deliver(&self, data: &[u8], pids: &PidSet, scratch: &mut Scratch) {
        if !self.active.load(Relaxed) || pids.is_empty() {
            return;
        }
        let ts = rtp_timestamp();
        match &self.transport {
            Transport::Udp { rtp, .. } => {
                scratch.buf.clear();
                scratch.bounds.clear();
                let n = packetize(
                    data,
                    pids,
                    UDP_MAX_TS,
                    &self.seq,
                    ts,
                    self.ssrc,
                    false,
                    &mut scratch.buf,
                    &mut scratch.bounds,
                );
                if n == 0 {
                    return;
                }
                let sent = send_batch(rtp, &scratch.buf, &scratch.bounds);
                self.account(sent, scratch.bounds.len(), n);
            }
            Transport::RtspTcp(sink) => {
                let mut buf = Vec::with_capacity(data.len() + data.len() / 32 + 64);
                scratch.bounds.clear();
                let n = packetize(
                    data,
                    pids,
                    TCP_MAX_TS,
                    &self.seq,
                    ts,
                    self.ssrc,
                    true,
                    &mut buf,
                    &mut scratch.bounds,
                );
                if n == 0 {
                    return;
                }
                let pkts = scratch.bounds.len();
                let ok = sink.try_send(buf).is_ok();
                self.account(if ok { pkts } else { 0 }, pkts, n);
            }
            Transport::Http(sink) => {
                let mut buf = Vec::with_capacity(data.len());
                let n = filter_ts(data, pids, &mut buf);
                if n == 0 {
                    return;
                }
                let ok = sink.try_send(buf).is_ok();
                self.account(ok as usize, 1, n);
            }
        }
    }

    fn account(&self, sent: usize, total: usize, ts_packets: usize) {
        if sent > 0 {
            self.packets.fetch_add(sent as u64, Relaxed);
            self.bytes
                .fetch_add((ts_packets * TS_PACKET * sent / total) as u64, Relaxed);
            self.last_send_ms.store(now_ms(), Relaxed);
        }
        if sent < total {
            self.dropped.fetch_add((total - sent) as u64, Relaxed);
        }
    }

    /// Empty RTP packet so clients see the stream is alive (no data > 1s).
    pub fn keepalive_if_idle(&self) {
        if !self.active.load(Relaxed)
            || now_ms().saturating_sub(self.last_send_ms.load(Relaxed)) < 1000
        {
            return;
        }
        let mut pkt = Vec::with_capacity(16);
        let seq = self.seq.fetch_add(1, Relaxed);
        match &self.transport {
            Transport::Udp { rtp, .. } => {
                write_rtp_header(&mut pkt, seq, rtp_timestamp(), self.ssrc);
                let _ = rtp.send(&pkt);
            }
            Transport::RtspTcp(sink) => {
                pkt.extend_from_slice(&[0x24, 0, 0, RTP_HEADER as u8]);
                write_rtp_header(&mut pkt, seq, rtp_timestamp(), self.ssrc);
                let _ = sink.try_send(pkt);
            }
            Transport::Http(_) => return,
        }
        self.last_send_ms.store(now_ms(), Relaxed);
    }

    /// Sends the SAT>IP RTCP compound packet (SR + SDES + APP "SES1").
    pub fn send_rtcp(&self, description: &str) {
        if !self.active.load(Relaxed) {
            return;
        }
        let pkt = build_rtcp(
            self.ssrc,
            self.packets.load(Relaxed) as u32,
            self.bytes.load(Relaxed) as u32,
            description,
        );
        match &self.transport {
            Transport::Udp { rtcp, .. } => {
                let _ = rtcp.send(&pkt);
            }
            Transport::RtspTcp(sink) => {
                let mut v = Vec::with_capacity(pkt.len() + 4);
                v.extend_from_slice(&[0x24, 1, (pkt.len() >> 8) as u8, pkt.len() as u8]);
                v.extend_from_slice(&pkt);
                let _ = sink.try_send(v);
            }
            Transport::Http(_) => {}
        }
    }

    /// Non-blocking read of client RTCP (receiver reports act as keepalive).
    pub fn poll_rtcp_input(&self) -> bool {
        if let Transport::Udp { rtcp, .. } = &self.transport {
            let mut b = [0u8; 1500];
            let mut got = false;
            while let Ok(n) = rtcp.recv(&mut b) {
                got |= n > 0;
            }
            return got;
        }
        false
    }
}

/// 90 kHz RTP media clock.
pub fn rtp_timestamp() -> u32 {
    now_ms().wrapping_mul(90) as u32
}

pub fn write_rtp_header(out: &mut Vec<u8>, seq: u16, ts: u32, ssrc: u32) {
    out.extend_from_slice(&[0x80, 33]);
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&ts.to_be_bytes());
    out.extend_from_slice(&ssrc.to_be_bytes());
}

/// Packs matching TS packets into RTP packets of up to `max_ts` packets.
/// Returns the number of TS packets copied; `bounds` gets (offset, len).
#[allow(clippy::too_many_arguments)]
pub fn packetize(
    data: &[u8],
    pids: &PidSet,
    max_ts: usize,
    seq: &AtomicU16,
    ts: u32,
    ssrc: u32,
    interleaved: bool,
    out: &mut Vec<u8>,
    bounds: &mut Vec<(usize, usize)>,
) -> usize {
    let mut total = 0;
    let mut in_pkt = 0;
    let mut start = 0;
    let finish = |out: &mut Vec<u8>, start: usize, bounds: &mut Vec<(usize, usize)>| {
        let len = out.len() - start;
        if interleaved {
            let l = (len - 4) as u16;
            out[start + 2..start + 4].copy_from_slice(&l.to_be_bytes());
        }
        bounds.push((start, len));
    };
    for pkt in data.as_chunks::<TS_PACKET>().0 {
        if !pids.contains(pid_of(pkt)) {
            continue;
        }
        if in_pkt == 0 {
            start = out.len();
            if interleaved {
                out.extend_from_slice(&[0x24, 0, 0, 0]);
            }
            write_rtp_header(out, seq.fetch_add(1, Relaxed), ts, ssrc);
        }
        out.extend_from_slice(pkt);
        in_pkt += 1;
        total += 1;
        if in_pkt == max_ts {
            finish(out, start, bounds);
            in_pkt = 0;
        }
    }
    if in_pkt > 0 {
        finish(out, start, bounds);
    }
    total
}

/// Copies matching TS packets (HTTP streaming).
pub fn filter_ts(data: &[u8], pids: &PidSet, out: &mut Vec<u8>) -> usize {
    if pids.is_all() {
        out.extend_from_slice(data);
        return data.len() / TS_PACKET;
    }
    let mut n = 0;
    for pkt in data.as_chunks::<TS_PACKET>().0 {
        if pids.contains(pid_of(pkt)) {
            out.extend_from_slice(pkt);
            n += 1;
        }
    }
    n
}

/// Sends datagrams with as few syscalls as possible. Returns packets sent;
/// a full socket buffer drops the rest instead of stalling the reader.
pub fn send_batch(sock: &UdpSocket, buf: &[u8], bounds: &[(usize, usize)]) -> usize {
    if HAVE_SENDMMSG && SENDMMSG_OK.load(Relaxed) {
        match sendmmsg_all(sock, buf, bounds) {
            Ok(n) => return n,
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                log_warn!("sendmmsg unsupported, falling back to send()");
                SENDMMSG_OK.store(false, Relaxed);
            }
            Err(_) => return 0,
        }
    }
    let mut sent = 0;
    for &(s, l) in bounds {
        match sock.send(&buf[s..s + l]) {
            Ok(_) => sent += 1,
            Err(_) => break,
        }
    }
    sent
}

fn sendmmsg_all(sock: &UdpSocket, buf: &[u8], bounds: &[(usize, usize)]) -> io::Result<usize> {
    let fd = sock.as_raw_fd();
    let empty_iov = IoVec {
        base: null_mut(),
        len: 0,
    };
    let empty_msg = MMsgHdr {
        hdr: MsgHdr {
            name: null_mut(),
            namelen: 0,
            iov: null_mut(),
            iovlen: 0,
            control: null_mut(),
            controllen: 0,
            flags: 0,
        },
        len: 0,
    };
    let mut iov = [empty_iov; MMSG_BATCH];
    let mut msgs = [empty_msg; MMSG_BATCH];
    let mut sent = 0;
    for chunk in bounds.chunks(MMSG_BATCH) {
        for (i, &(s, l)) in chunk.iter().enumerate() {
            iov[i] = IoVec {
                base: buf[s..s + l].as_ptr() as *mut c_void,
                len: l,
            };
            msgs[i] = empty_msg;
            msgs[i].hdr.iov = &mut iov[i];
            msgs[i].hdr.iovlen = 1;
        }
        let mut off = 0;
        while off < chunk.len() {
            // SAFETY: msgs[off..chunk.len()] point at live iovecs into `buf`.
            let r = unsafe {
                sys::sendmmsg(
                    fd,
                    msgs.as_mut_ptr().add(off),
                    (chunk.len() - off) as c_uint,
                    0,
                )
            };
            if r < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if sent > 0 || e.kind() == io::ErrorKind::WouldBlock {
                    return Ok(sent);
                }
                return Err(e);
            }
            if r == 0 {
                return Ok(sent);
            }
            off += r as usize;
            sent += r as usize;
        }
    }
    Ok(sent)
}

/// RTCP compound packet as sent by minisatip (SR, SDES CNAME, APP SES1).
pub fn build_rtcp(ssrc: u32, packets: u32, octets: u32, description: &str) -> Vec<u8> {
    let (secs, ms) = crate::util::unix_time();
    let ntp_sec = (secs + 2_208_988_800) as u32;
    let ntp_frac = ((ms as u64) << 32) / 1000;
    let desc = &description.as_bytes()[..description.len().min(1400)];
    let mut v = Vec::with_capacity(72 + desc.len());
    // Sender report
    v.extend_from_slice(&[0x80, 0xc8, 0, 6]);
    v.extend_from_slice(&ssrc.to_be_bytes());
    v.extend_from_slice(&ntp_sec.to_be_bytes());
    v.extend_from_slice(&(ntp_frac as u32).to_be_bytes());
    v.extend_from_slice(&rtp_timestamp().to_be_bytes());
    v.extend_from_slice(&packets.to_be_bytes());
    v.extend_from_slice(&octets.to_be_bytes());
    // Source description: CNAME "minisatip"
    v.extend_from_slice(&[0x81, 0xca, 0, 5]);
    v.extend_from_slice(&ssrc.to_be_bytes());
    v.extend_from_slice(&[1, 10]);
    v.extend_from_slice(b"minisatip\0");
    v.extend_from_slice(&[0, 0, 0, 0]);
    // Application defined: SES1 tuner description
    let words = (desc.len() + 16).div_ceil(4) - 1;
    v.extend_from_slice(&[0x80, 0xcc]);
    v.extend_from_slice(&(words as u16).to_be_bytes());
    v.extend_from_slice(&ssrc.to_be_bytes());
    v.extend_from_slice(b"SES1");
    v.extend_from_slice(&[0, 0]);
    v.extend_from_slice(&(desc.len() as u16).to_be_bytes());
    v.extend_from_slice(desc);
    while v.len() % 4 != 0 {
        v.push(0);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ts::testutil::packet;
    use std::collections::BTreeSet;

    fn stream(pids: &[u16], n: usize) -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..n {
            v.extend_from_slice(&packet(pids[i % pids.len()], i as u8));
        }
        v
    }

    #[test]
    fn packetize_udp() {
        let data = stream(&[0, 100, 200], 30);
        let set: BTreeSet<u16> = [0u16, 100].into_iter().collect();
        let pids = PidSet::from_pids(&set);
        let seq = AtomicU16::new(65535);
        let mut out = Vec::new();
        let mut bounds = Vec::new();
        let n = packetize(&data, &pids, 7, &seq, 1, 2, false, &mut out, &mut bounds);
        assert_eq!(n, 20);
        assert_eq!(bounds.len(), 3);
        assert_eq!(bounds[0], (0, 12 + 7 * 188));
        assert_eq!(bounds[2].1, 12 + 6 * 188);
        assert_eq!(&out[2..4], &[0xff, 0xff]);
        assert_eq!(&out[bounds[1].0 + 2..bounds[1].0 + 4], &[0, 0]);
        for &(s, l) in &bounds {
            for p in out[s + 12..s + l].chunks(188) {
                assert!(pids.contains(pid_of(p)));
            }
        }
    }

    #[test]
    fn packetize_interleaved() {
        let data = stream(&[5], 50);
        let set: BTreeSet<u16> = [5u16].into_iter().collect();
        let pids = PidSet::from_pids(&set);
        let seq = AtomicU16::new(0);
        let mut out = Vec::new();
        let mut bounds = Vec::new();
        packetize(&data, &pids, 42, &seq, 0, 0, true, &mut out, &mut bounds);
        assert_eq!(bounds.len(), 2);
        assert_eq!(out[0], 0x24);
        let l = u16::from_be_bytes([out[2], out[3]]) as usize;
        assert_eq!(l, 12 + 42 * 188);
        assert_eq!(bounds[1].1, 4 + 12 + 8 * 188);
    }

    #[test]
    fn rtcp_layout() {
        let d = "ver=1.0;src=1;tuner=1,240,1,15,11494,h,dvbs2,8psk,off,0.35,22000,23;pids=0";
        let p = build_rtcp(7, 1, 2, d);
        assert_eq!(p.len() % 4, 0);
        assert_eq!(&p[0..2], &[0x80, 0xc8]);
        assert_eq!(&p[28..30], &[0x81, 0xca]);
        assert_eq!(&p[52..54], &[0x80, 0xcc]);
        assert_eq!(&p[60..64], b"SES1");
        let words = u16::from_be_bytes([p[54], p[55]]) as usize;
        assert_eq!((words + 1) * 4, p.len() - 52);
        let la = u16::from_be_bytes([p[66], p[67]]) as usize;
        assert_eq!(&p[68..68 + la], d.as_bytes());
    }

    #[test]
    fn udp_batch_roundtrip() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
        tx.connect(rx.local_addr().unwrap()).unwrap();
        let buf: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
        let bounds = vec![(0, 100), (100, 100), (200, 100)];
        assert_eq!(send_batch(&tx, &buf, &bounds), 3);
        let mut b = [0u8; 200];
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        for i in 0..3 {
            let n = rx.recv(&mut b).unwrap();
            assert_eq!(n, 100);
            assert_eq!(b[0], (i * 100) as u8);
        }
    }
}
