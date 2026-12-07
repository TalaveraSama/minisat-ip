//! Server state: RTSP sessions/streams, tuner allocation and housekeeping.
//!
//! All control operations take one lock (`state`). The media path never
//! does: adapter reader threads only see immutable subscriber snapshots.

use crate::adapter::{lock, Adapter, AdapterCtl, Subscriber};
use crate::config::Config;
use crate::dvb::frontend::TuneError;
use crate::dvb::{render_pids, sys, SignalLevel, Transponder};
use crate::output::{Output, TcpSink, Transport};
use crate::proto::TransportSpec;
use crate::sys::{set_dscp, set_send_buffer, udp_bind_reuse};
use crate::ts::PidSet;
use crate::util::{json_escape, random_u32};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Error returned to RTSP/HTTP clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientError {
    pub code: u16,
    pub text: Option<String>,
}

impl ClientError {
    pub fn new(code: u16) -> ClientError {
        ClientError { code, text: None }
    }
    pub fn with(code: u16, text: impl Into<String>) -> ClientError {
        ClientError {
            code,
            text: Some(text.into()),
        }
    }
}

/// SSDP/UPnP identity persisted in the cache directory.
pub struct Identity {
    pub uuid: String,
    pub boot_id: u32,
    pub device_id: AtomicU32,
}

pub struct Stream {
    pub id: usize,
    pub session: u32,
    pub tp: Transponder,
    pub adapter: Option<usize>,
    pub output: Option<Arc<Output>>,
    pub spec: Option<TransportSpec>,
    pub server_ports: (u16, u16),
    pub dest: Option<SocketAddr>,
    pub playing: bool,
    pub last_seen: Instant,
    /// Zero disables the inactivity timeout.
    pub timeout: Duration,
    pub client: IpAddr,
    /// Owning TCP connection: interleaved RTSP and HTTP streams end with it.
    pub conn: Option<u64>,
    pub http: bool,
    pub user_agent: String,
}

#[derive(Default)]
struct State {
    ctl: Vec<AdapterCtl>,
    streams: BTreeMap<usize, Stream>,
}

pub struct SetupRequest<'a> {
    pub session: Option<u32>,
    pub query: Option<&'a str>,
    pub transport: TransportSpec,
    pub client: IpAddr,
    pub local: IpAddr,
    pub conn: u64,
    pub sink: Option<TcpSink>,
    pub user_agent: Option<&'a str>,
}

pub struct SetupReply {
    pub session: u32,
    pub stream_id: usize,
    pub transport: String,
    pub timeout_secs: u64,
}

pub struct PlayReply {
    pub stream_id: usize,
    pub seq: u16,
    /// Activate after the PLAY reply is queued, so media never precedes it.
    pub output: Arc<Output>,
}

pub struct Server {
    pub cfg: Arc<Config>,
    pub adapters: Vec<Arc<Adapter>>,
    pub identity: Identity,
    pub started: Instant,
    pub shutdown: Arc<AtomicBool>,
    state: Mutex<State>,
    next_conn: AtomicU64,
}

fn tune_error(e: TuneError) -> ClientError {
    match e {
        TuneError::OutOfRange(s) => ClientError::with(403, format!("Out-of-Range: {s}")),
        TuneError::Io(e) => {
            log_warn!("tune failed: {e}");
            ClientError::with(503, "No-More: frontends")
        }
    }
}

impl Server {
    pub fn new(
        cfg: Arc<Config>,
        adapters: Vec<Arc<Adapter>>,
        identity: Identity,
        shutdown: Arc<AtomicBool>,
    ) -> Arc<Server> {
        let ctl = adapters.iter().map(|_| AdapterCtl::default()).collect();
        Arc::new(Server {
            cfg,
            adapters,
            identity,
            started: Instant::now(),
            shutdown,
            state: Mutex::new(State {
                ctl,
                streams: BTreeMap::new(),
            }),
            next_conn: AtomicU64::new(1),
        })
    }

    pub fn connection_id(&self) -> u64 {
        self.next_conn.fetch_add(1, Relaxed)
    }

    /// Tuner counts per family (S, T, C), used by SDP and desc.xml.
    pub fn tuner_counts(&self) -> [u32; 7] {
        if let Some((s, t, c)) = self.cfg.fake_tuners {
            return [s, t, c, 0, 0, 0, 0];
        }
        let mut n = [0u32; 7];
        for a in &self.adapters {
            let d = &a.delsys;
            let has = |s: u32| d.contains(&s);
            if has(sys::DVBS2) || has(sys::DVBS) {
                n[0] += 1;
            }
            if has(sys::DVBT) {
                n[1] += 1;
            }
            if has(sys::DVBC_ANNEX_A) {
                n[2] += 1;
            }
            if has(sys::DVBT2) {
                n[3] += 1;
            }
            if has(sys::DVBC2) {
                n[4] += 1;
            }
            if has(sys::ATSC) {
                n[5] += 1;
            }
            if has(sys::DVBC_ANNEX_B) {
                n[6] += 1;
            }
        }
        n
    }

    /// X_SATIPCAP value, e.g. `DVBS2-2,DVBT-1`.
    pub fn capabilities(&self) -> String {
        let n = self.tuner_counts();
        let names = ["DVBS2", "DVBT", "DVBC", "DVBT2", "DVBC2", "ATSCT", "ATSCC"];
        let v: Vec<String> = names
            .iter()
            .zip(n)
            .filter(|(_, c)| *c > 0)
            .map(|(name, c)| format!("{name}-{c}"))
            .collect();
        if v.is_empty() {
            "DVBS2-0".into()
        } else {
            v.join(",")
        }
    }

    fn alloc_stream_id(&self, st: &State) -> Option<usize> {
        (0..self.cfg.max_streams).find(|i| !st.streams.contains_key(i))
    }

    fn find_session(st: &State, session: u32) -> Option<usize> {
        st.streams
            .values()
            .find(|s| s.session == session)
            .map(|s| s.id)
    }

    fn new_session_id(st: &State) -> u32 {
        loop {
            let id = random_u32() % 1_000_000_000 + 1;
            if Self::find_session(st, id).is_none() {
                return id;
            }
        }
    }

    pub fn stream_count(&self) -> usize {
        lock(&self.state).streams.len()
    }

    /// RTSP SETUP: creates (or updates) a session and its output.
    pub fn setup(&self, req: SetupRequest<'_>) -> Result<SetupReply, ClientError> {
        let mut st = lock(&self.state);
        let id = match req.session {
            Some(sess) => Self::find_session(&st, sess).ok_or(ClientError::new(454))?,
            None => {
                let id = self
                    .alloc_stream_id(&st)
                    .ok_or_else(|| ClientError::with(503, "No-More: sessions"))?;
                let session = Self::new_session_id(&st);
                st.streams.insert(
                    id,
                    Stream {
                        id,
                        session,
                        tp: Transponder::default(),
                        adapter: None,
                        output: None,
                        spec: None,
                        server_ports: (0, 0),
                        dest: None,
                        playing: false,
                        last_seen: Instant::now(),
                        timeout: self.cfg.session_timeout,
                        client: req.client,
                        conn: None,
                        http: false,
                        user_agent: String::new(),
                    },
                );
                log_info!("stream {id}: new session {session:010} from {}", req.client);
                id
            }
        };
        let rebuild = st.streams[&id].spec.as_ref() != Some(&req.transport)
            || st.streams[&id].output.is_none();
        if rebuild {
            match self.build_output(id, &req) {
                Ok((out, ports, dest)) => {
                    let s = st.streams.get_mut(&id).expect("stream exists");
                    if let Some(old) = s.output.take() {
                        old.deactivate();
                    }
                    s.output = Some(Arc::new(out));
                    s.spec = Some(req.transport.clone());
                    s.server_ports = ports;
                    s.dest = dest;
                    s.conn = match req.transport {
                        TransportSpec::Tcp => Some(req.conn),
                        _ => None,
                    };
                    s.playing = false;
                }
                Err(e) => {
                    log_error!("stream {id}: cannot create output: {e}");
                    if req.session.is_none() {
                        st.streams.remove(&id);
                    }
                    return Err(ClientError::new(500));
                }
            }
        }
        let playing = {
            let s = st.streams.get_mut(&id).expect("stream exists");
            if let Some(ua) = req.user_agent {
                s.user_agent = ua.chars().take(64).collect();
                // Players that never send keep-alives (as minisatip does).
                if ua.contains("LIVE555") || ua.contains("Lavf") {
                    s.timeout = Duration::ZERO;
                }
            }
            if let Some(q) = req.query {
                s.tp.apply_query(q);
            }
            s.last_seen = Instant::now();
            s.playing
        };
        if rebuild || playing {
            // The output object changed or the PID set may have: re-sync.
            if let Some(a) = st.streams[&id].adapter {
                if rebuild {
                    self.release(&mut st, id);
                } else {
                    self.refresh_adapter(&mut st, a);
                }
            }
        }
        let s = &st.streams[&id];
        let timeout_secs = if s.timeout.is_zero() {
            self.cfg.session_timeout.as_secs()
        } else {
            s.timeout.as_secs()
        };
        let transport = match (&req.transport, s.dest) {
            (TransportSpec::Tcp, _) => "RTP/AVP/TCP;interleaved=0-1".to_string(),
            (TransportSpec::Udp { ttl, .. }, Some(d)) if d.ip().is_multicast() => format!(
                "RTP/AVP;multicast;destination={};port={}-{};ttl={}",
                d.ip(),
                d.port(),
                d.port() + 1,
                ttl
            ),
            (TransportSpec::Udp { .. }, Some(d)) => format!(
                "RTP/AVP;unicast;destination={};source={};client_port={}-{};server_port={}-{}",
                crate::util::canonical_ip(d.ip()),
                crate::util::canonical_ip(req.local),
                d.port(),
                d.port() + 1,
                s.server_ports.0,
                s.server_ports.1
            ),
            (TransportSpec::Udp { .. }, None) => return Err(ClientError::new(500)),
        };
        Ok(SetupReply {
            session: s.session,
            stream_id: id + 1,
            transport,
            timeout_secs,
        })
    }

    fn build_output(
        &self,
        id: usize,
        req: &SetupRequest<'_>,
    ) -> io::Result<(Output, (u16, u16), Option<SocketAddr>)> {
        match &req.transport {
            TransportSpec::Tcp => {
                let sink = req
                    .sink
                    .clone()
                    .ok_or_else(|| io::Error::other("no TCP connection"))?;
                Ok((Output::new(Transport::RtspTcp(sink)), (0, 0), None))
            }
            TransportSpec::Udp {
                client_port,
                destination,
                multicast,
                ttl,
            } => {
                let ip = if *multicast {
                    destination
                        .filter(|d| d.is_multicast())
                        .unwrap_or(IpAddr::V4(Ipv4Addr::new(239, 255, 1, (id + 1) as u8)))
                } else {
                    self.cfg
                        .remote_rtp
                        .or(*destination)
                        .map(crate::util::canonical_ip)
                        .unwrap_or_else(|| crate::util::canonical_ip(req.client))
                };
                let port = if *client_port > 0 {
                    *client_port
                } else {
                    self.cfg.start_rtp.saturating_add((id * 2) as u16)
                };
                let dest = SocketAddr::new(ip, port);
                let (rtp, rtcp) = self.bind_rtp_pair(id, ip)?;
                rtp.connect(dest)?;
                rtcp.connect(SocketAddr::new(ip, port.wrapping_add(1)))?;
                // Never let a slow network stall the shared adapter reader.
                rtp.set_nonblocking(true)?;
                rtcp.set_nonblocking(true)?;
                if *multicast {
                    rtp.set_multicast_ttl_v4((*ttl).max(1))?;
                    rtcp.set_multicast_ttl_v4((*ttl).max(1))?;
                }
                if self.cfg.client_send_buffer > 0 {
                    set_send_buffer(rtp.as_raw_fd(), self.cfg.client_send_buffer);
                }
                set_dscp(rtp.as_raw_fd(), 0x22);
                let ports = (rtp.local_addr()?.port(), rtcp.local_addr()?.port());
                let out = Output::new(Transport::Udp {
                    rtp,
                    rtcp,
                    dest,
                    multicast: *multicast,
                    ttl: *ttl,
                });
                Ok((out, ports, Some(dest)))
            }
        }
    }

    /// Binds the server RTP/RTCP pair (start_rtp + 2*id, like minisatip),
    /// falling back to the next free pair.
    fn bind_rtp_pair(&self, id: usize, dest: IpAddr) -> io::Result<(UdpSocket, UdpSocket)> {
        let bind_ip = match (self.cfg.bind, dest) {
            (Some(IpAddr::V4(b)), _) => b,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        if dest.is_ipv6() {
            let any: SocketAddr = (std::net::Ipv6Addr::UNSPECIFIED, 0).into();
            return Ok((UdpSocket::bind(any)?, UdpSocket::bind(any)?));
        }
        let base = self.cfg.start_rtp as usize;
        let tries = if base == 0 {
            0
        } else {
            self.cfg.max_streams * 2
        };
        for k in 0..tries {
            let p = base + ((id + k) % (self.cfg.max_streams * 2)) * 2;
            if p + 1 > u16::MAX as usize {
                break;
            }
            let Ok(a) = UdpSocket::bind((bind_ip, p as u16)) else {
                continue;
            };
            if let Ok(b) = UdpSocket::bind((bind_ip, (p + 1) as u16)) {
                return Ok((a, b));
            }
        }
        Ok((udp_bind_reuse(bind_ip, 0)?, udp_bind_reuse(bind_ip, 0)?))
    }

    /// RTSP PLAY: tunes (if needed) and starts sending.
    pub fn play(&self, session: u32, query: Option<&str>) -> Result<PlayReply, ClientError> {
        let mut st = lock(&self.state);
        let id = Self::find_session(&st, session).ok_or(ClientError::new(454))?;
        {
            let s = st.streams.get_mut(&id).expect("stream");
            if let Some(q) = query.filter(|q| !q.is_empty()) {
                s.tp.apply_query(q);
            }
            s.last_seen = Instant::now();
        }
        self.assign(&mut st, id)?;
        let s = st.streams.get_mut(&id).expect("stream");
        s.playing = true;
        let out = s.output.clone().ok_or(ClientError::new(503))?;
        log_info!(
            "stream {id}: play on adapter {} {}",
            s.adapter.map(|a| a as i64).unwrap_or(-1),
            s.tp.summary()
        );
        Ok(PlayReply {
            stream_id: id + 1,
            seq: out.seq(),
            output: out,
        })
    }

    /// HTTP `GET /?msys=...`: a self-contained stream bound to the connection.
    /// `header` is queued before any media data.
    pub fn http_stream(
        &self,
        query: &str,
        client: IpAddr,
        conn: u64,
        sink: TcpSink,
        header: Vec<u8>,
    ) -> Result<usize, ClientError> {
        let mut st = lock(&self.state);
        let id = self
            .alloc_stream_id(&st)
            .ok_or_else(|| ClientError::with(503, "No-More: sessions"))?;
        let session = Self::new_session_id(&st);
        let mut tp = Transponder::default();
        tp.apply_query(query);
        let output = Arc::new(Output::new(Transport::Http(sink.clone())));
        st.streams.insert(
            id,
            Stream {
                id,
                session,
                tp,
                adapter: None,
                output: Some(output.clone()),
                spec: None,
                server_ports: (0, 0),
                dest: None,
                playing: true,
                last_seen: Instant::now(),
                timeout: Duration::ZERO,
                client,
                conn: Some(conn),
                http: true,
                user_agent: String::new(),
            },
        );
        if let Err(e) = self.assign(&mut st, id) {
            st.streams.remove(&id);
            return Err(e);
        }
        sink.send(header);
        output.activate();
        log_info!(
            "stream {id}: HTTP stream to {client}: {}",
            st.streams[&id].tp.summary()
        );
        Ok(id)
    }

    pub fn teardown(&self, session: u32) -> Result<(), ClientError> {
        let mut st = lock(&self.state);
        let id = Self::find_session(&st, session).ok_or(ClientError::new(454))?;
        self.close_stream(&mut st, id, "teardown");
        Ok(())
    }

    /// Keep-alive (OPTIONS/GET_PARAMETER with a session).
    pub fn touch(&self, session: u32) -> bool {
        let mut st = lock(&self.state);
        match Self::find_session(&st, session) {
            Some(id) => {
                st.streams.get_mut(&id).expect("stream").last_seen = Instant::now();
                true
            }
            None => false,
        }
    }

    /// Ends every stream whose media goes through connection `conn`.
    pub fn connection_closed(&self, conn: u64) {
        let mut st = lock(&self.state);
        let ids: Vec<usize> = st
            .streams
            .values()
            .filter(|s| s.conn == Some(conn))
            .map(|s| s.id)
            .collect();
        for id in ids {
            self.close_stream(&mut st, id, "connection closed");
        }
    }

    pub fn close_stream_by_id(&self, id: usize) {
        let mut st = lock(&self.state);
        if st.streams.contains_key(&id) {
            self.close_stream(&mut st, id, "closed");
        }
    }

    fn close_stream(&self, st: &mut State, id: usize, why: &str) {
        self.release(st, id);
        if let Some(s) = st.streams.remove(&id) {
            if let Some(o) = &s.output {
                o.deactivate();
            }
            log_info!("stream {id}: session {:010} ended ({why})", s.session);
        }
    }

    /// Finds/tunes an adapter for stream `id` (minisatip `get_free_adapter`
    /// + `tune` + `update_pids`).
    fn assign(&self, st: &mut State, id: usize) -> Result<(), ClientError> {
        let tp = st.streams[&id].tp.clone();
        let msys = tp.sys.unwrap_or(sys::UNDEFINED);
        if let Some(a) = st.streams[&id].adapter {
            let ad = &self.adapters[a];
            let same = st.ctl[a].tuned_to(&tp);
            if !tp.has_tuning() || (same && ad.supports(msys)) {
                self.refresh_adapter(st, a);
                return Ok(());
            }
            let alone = st.ctl[a].users.len() == 1;
            let fe_ok = tp.fe.is_none_or(|f| f as usize == a + 1);
            if alone && fe_ok && ad.supports(msys) {
                st.ctl[a].tune(ad, &self.cfg, &tp).map_err(tune_error)?;
                self.refresh_adapter(st, a);
                return Ok(());
            }
            self.release(st, id);
        }
        if !tp.has_tuning() {
            return Err(ClientError::with(503, "No-More: frontends"));
        }
        let candidates: Vec<usize> = match tp.fe {
            Some(f) if f >= 1 && (f as usize) <= self.adapters.len() => vec![f as usize - 1],
            Some(f) if f >= 1 => return Err(ClientError::with(503, "No-More: frontends")),
            _ => (0..self.adapters.len()).collect(),
        };
        let usable = |a: usize| -> bool {
            let ad = &self.adapters[a];
            self.cfg.adapter_enabled(a) && !ad.delsys.is_empty() && ad.supports(msys)
        };
        // 1. share an adapter already tuned to this mux
        let shared = candidates.iter().copied().find(|&a| {
            usable(a)
                && !st.ctl[a].users.is_empty()
                && st.ctl[a].tuned_to(&tp)
        });
        // 2. a free adapter, preferring one already open (no re-init delay)
        let chosen = shared.or_else(|| {
            let mut free: Vec<usize> = candidates
                .iter()
                .copied()
                .filter(|&a| usable(a) && st.ctl[a].users.is_empty())
                .collect();
            free.sort_by_key(|&a| (!st.ctl[a].open, a));
            free.first().copied()
        });
        let Some(a) = chosen else {
            return Err(ClientError::with(503, "No-More: frontends"));
        };
        let ad = &self.adapters[a];
        let needs_tune = !st.ctl[a].tuned_to(&tp);
        if needs_tune {
            if let Err(e) = st.ctl[a].tune(ad, &self.cfg, &tp) {
                if st.ctl[a].users.is_empty() {
                    st.ctl[a].close(ad);
                }
                return Err(tune_error(e));
            }
        }
        st.ctl[a].users.insert(id);
        st.streams.get_mut(&id).expect("stream").adapter = Some(a);
        self.refresh_adapter(st, a);
        Ok(())
    }

    fn release(&self, st: &mut State, id: usize) {
        let Some(a) = st.streams.get_mut(&id).and_then(|s| s.adapter.take()) else {
            return;
        };
        st.ctl[a].users.remove(&id);
        self.refresh_adapter(st, a);
    }

    /// Recomputes hardware PID filters and the reader's subscriber list.
    fn refresh_adapter(&self, st: &mut State, a: usize) {
        let ad = &self.adapters[a];
        let users: Vec<usize> = st.ctl[a].users.iter().copied().collect();
        let mut wanted = BTreeSet::new();
        let mut subs = Vec::new();
        for id in users {
            let Some(s) = st.streams.get(&id) else {
                continue;
            };
            wanted.extend(s.tp.pids.iter().copied());
            if let Some(o) = &s.output {
                subs.push(Arc::new(Subscriber {
                    pids: PidSet::from_pids(&s.tp.pids),
                    output: o.clone(),
                }));
            }
        }
        let ctl = &mut st.ctl[a];
        if ctl.open {
            ctl.sync_filters(ad, &wanted);
        }
        ctl.idle_since = if ctl.users.is_empty() {
            Some(Instant::now())
        } else {
            None
        };
        ad.set_subscribers(subs);
    }

    /// RTCP reports, keep-alives, timeouts and idle adapter shutdown.
    /// Called every 200 ms.
    pub fn housekeeping(&self) {
        let mut st = lock(&self.state);
        let mut expired = Vec::new();
        for s in st.streams.values_mut() {
            let Some(out) = s.output.clone() else {
                continue;
            };
            if !out.is_alive() {
                expired.push((s.id, "client gone"));
                continue;
            }
            if out.poll_rtcp_input() {
                s.last_seen = Instant::now();
            }
            if s.playing {
                let (tuner, sig) = match s.adapter {
                    Some(a) => (a as u32 + 1, self.adapters[a].signal_level()),
                    None => (0, SignalLevel::UNKNOWN),
                };
                out.send_rtcp(&s.tp.describe(tuner, sig, &s.tp.pids_string()));
                out.keepalive_if_idle();
            }
            if s.conn.is_none()
                && !s.timeout.is_zero()
                && s.last_seen.elapsed() > s.timeout + Duration::from_secs(10)
            {
                expired.push((s.id, "timeout"));
            }
        }
        for (id, why) in expired {
            self.close_stream(&mut st, id, why);
        }
        self.recover_remote_sessions(&mut st);
        let timeout = self.cfg.adapter_timeout;
        for (i, ad) in self.adapters.iter().enumerate() {
            let ctl = &mut st.ctl[i];
            if ctl.open
                && ctl.users.is_empty()
                && ctl.idle_since.is_some_and(|t| t.elapsed() >= timeout)
            {
                ctl.close(ad);
            }
        }
    }

    /// Re-establishes dead SAT>IP client sessions that still have users
    /// (remote restarted, VPN hiccup...), at most every 10 s per adapter.
    fn recover_remote_sessions(&self, st: &mut State) {
        for a in 0..self.adapters.len() {
            let ctl = &st.ctl[a];
            if !ctl.open || ctl.users.is_empty() || !ctl.remote_failed() {
                continue;
            }
            if ctl
                .last_retry
                .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
            {
                continue;
            }
            let Some(tp) = ctl.tp.clone() else {
                continue;
            };
            let ad = &self.adapters[a];
            log_warn!("adapter {a}: remote SAT>IP session lost, reconnecting");
            st.ctl[a].last_retry = Some(Instant::now());
            match st.ctl[a].tune(ad, &self.cfg, &tp) {
                Ok(()) => {
                    self.refresh_adapter(st, a);
                    log_info!("adapter {a}: remote SAT>IP session restored");
                }
                Err(e) => {
                    // tune() cleared tp; keep it so the next retry knows
                    // what to tune.
                    st.ctl[a].tp = Some(tp);
                    st.ctl[a].last_retry = Some(Instant::now());
                    log_warn!("adapter {a}: reconnection failed: {e}");
                }
            }
        }
    }

    pub fn close_all(&self) {
        let mut st = lock(&self.state);
        let ids: Vec<usize> = st.streams.keys().copied().collect();
        for id in ids {
            self.close_stream(&mut st, id, "shutdown");
        }
        for (i, ad) in self.adapters.iter().enumerate() {
            st.ctl[i].close(ad);
        }
    }

    /// SDP for DESCRIBE: one session's stream, or all streams.
    pub fn sdp(
        &self,
        session: Option<u32>,
        stream_id: Option<usize>,
        local: IpAddr,
    ) -> Option<String> {
        let st = lock(&self.state);
        let n = self.tuner_counts();
        let sess = session.unwrap_or(0);
        let mut s = format!(
            "v=0\r\no=- {sess:010} {sess:010} IN IP4 {}\r\ns=SatIPServer:1 {},{},{}\r\nt=0 0\r\n",
            crate::util::canonical_ip(local),
            n[0],
            n[1] + n[3],
            n[2] + n[4]
        );
        let mut any = false;
        for s_ in st.streams.values() {
            let st = s_;
            if st.http {
                continue;
            }
            if session.is_some_and(|x| x != st.session) {
                continue;
            }
            if stream_id.is_some_and(|x| x != st.id + 1) {
                continue;
            }
            any = true;
            let (tuner, sig) = match st.adapter {
                Some(a) => (a as u32 + 1, self.adapters[a].signal_level()),
                None => (0, SignalLevel::UNKNOWN),
            };
            let port = st
                .dest
                .filter(|d| d.ip().is_multicast())
                .map(|d| d.port())
                .unwrap_or(0);
            let _ = write!(
                s,
                "m=video {port} RTP/AVP 33\r\nc=IN IP4 {}\r\na=control:stream={}\r\na=fmtp:33 {}\r\na={}\r\n",
                st.dest
                    .filter(|d| d.ip().is_multicast())
                    .map(|d| format!("{}/{}", d.ip(), 1))
                    .unwrap_or_else(|| "0.0.0.0".into()),
                st.id + 1,
                st.tp.describe(tuner, sig, &st.tp.pids_string()),
                if st.playing { "sendonly" } else { "inactive" }
            );
        }
        if !any && (session.is_some() || stream_id.is_some()) {
            return None;
        }
        Some(s)
    }

    /// `/state.json`: adapters and streams for monitoring.
    pub fn state_json(&self) -> String {
        let st = lock(&self.state);
        let mut j = String::with_capacity(2048);
        let _ = write!(
            j,
            "{{\"server\":{{\"name\":\"{}\",\"version\":\"{}\",\"uptime\":{},\"uuid\":\"{}\",\"bootid\":{},\"deviceid\":{}}},\"adapters\":[",
            json_escape(&self.cfg.name),
            crate::VERSION,
            self.started.elapsed().as_secs(),
            self.identity.uuid,
            self.identity.boot_id,
            self.identity.device_id.load(Relaxed)
        );
        for (i, ad) in self.adapters.iter().enumerate() {
            let ctl = &st.ctl[i];
            let sig = ad.signal_level();
            if i > 0 {
                j.push(',');
            }
            let wanted: BTreeSet<u16> = ctl.filters.keys().copied().collect();
            let _ = write!(
                j,
                "{{\"id\":{i},\"name\":\"{}\",\"delsys\":[{}],\"open\":{},\"tuned\":\"{}\",\"users\":{},\"pids\":\"{}\",\"strength\":{},\"quality\":{},\"lock\":{},\"snr_db\":{:.1},\"ber\":{},\"bytes\":{},\"sync_errors\":{},\"tunes\":{}}}",
                json_escape(&ad.name),
                ad.delsys
                    .iter()
                    .map(|s| format!("\"{}\"", crate::dvb::DELSYS.name(*s)))
                    .collect::<Vec<_>>()
                    .join(","),
                ctl.open,
                json_escape(&ctl.tp.as_ref().map(|t| t.summary()).unwrap_or_default()),
                ctl.users.len(),
                render_pids(&wanted),
                sig.strength,
                sig.quality,
                sig.lock,
                ad.signal.db10.load(Relaxed) as f64 / 10.0,
                ad.signal.ber.load(Relaxed),
                ad.bytes_in.load(Relaxed),
                ad.sync_losses.load(Relaxed),
                ctl.tunes
            );
        }
        j.push_str("],\"streams\":[");
        for (k, s) in st.streams.values().enumerate() {
            if k > 0 {
                j.push(',');
            }
            let (kind, dest, pk, by, dr) = match &s.output {
                Some(o) => (
                    o.kind(),
                    o.destination(),
                    o.packets.load(Relaxed),
                    o.bytes.load(Relaxed),
                    o.dropped.load(Relaxed),
                ),
                None => ("none", String::new(), 0, 0, 0),
            };
            let _ = write!(
                j,
                "{{\"id\":{},\"session\":\"{:010}\",\"client\":\"{}\",\"adapter\":{},\"type\":\"{}\",\"destination\":\"{}\",\"playing\":{},\"tp\":\"{}\",\"pids\":\"{}\",\"packets\":{},\"bytes\":{},\"dropped\":{},\"idle_ms\":{},\"useragent\":\"{}\"}}",
                s.id + 1,
                s.session,
                crate::util::canonical_ip(s.client),
                s.adapter.map(|a| a as i64).unwrap_or(-1),
                kind,
                dest,
                s.playing,
                json_escape(&s.tp.summary()),
                s.tp.pids_string(),
                pk,
                by,
                dr,
                s.last_seen.elapsed().as_millis(),
                json_escape(&s.user_agent)
            );
        }
        j.push_str("]}");
        j
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AdapterKind;
    use crate::dvb::frontend::DiseqcConfig;
    use crate::ts::testutil::packet;
    use std::io::Write;

    fn server_with_virtual(n: usize) -> (Arc<Server>, Vec<std::path::PathBuf>) {
        let mut paths = Vec::new();
        let mut adapters = Vec::new();
        for i in 0..n {
            let p = std::env::temp_dir().join(format!(
                "minisatip-rs-test-{}-{}-{i}.ts",
                std::process::id(),
                random_u32()
            ));
            let mut f = std::fs::File::create(&p).unwrap();
            for k in 0..700u16 {
                f.write_all(&packet(k % 4, k as u8)).unwrap();
            }
            adapters.push(Arc::new(Adapter::new(
                i,
                AdapterKind::Virtual {
                    path: p.clone(),
                    bitrate_bps: 50_000_000,
                },
                format!("v{i}"),
                vec![sys::DVBS, sys::DVBS2],
                DiseqcConfig::default(),
            )));
            paths.push(p);
        }
        let cfg = Config {
            start_rtp: 0,
            ..Config::default()
        };
        let id = Identity {
            uuid: "test".into(),
            boot_id: 1,
            device_id: AtomicU32::new(1),
        };
        let srv = Server::new(
            Arc::new(cfg),
            adapters,
            id,
            Arc::new(AtomicBool::new(false)),
        );
        (srv, paths)
    }

    fn setup(srv: &Server, query: &str, port: u16) -> Result<SetupReply, ClientError> {
        srv.setup(SetupRequest {
            session: None,
            query: Some(query),
            transport: TransportSpec::Udp {
                client_port: port,
                destination: None,
                multicast: false,
                ttl: 0,
            },
            client: IpAddr::V4(Ipv4Addr::LOCALHOST),
            local: IpAddr::V4(Ipv4Addr::LOCALHOST),
            conn: 1,
            sink: None,
            user_agent: Some("test"),
        })
    }

    const Q1: &str = "src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=0,1";
    const Q2: &str = "src=1&freq=12188&pol=h&msys=dvbs2&sr=27500&pids=0";

    #[test]
    fn allocation_sharing_and_exhaustion() {
        let (srv, paths) = server_with_virtual(1);
        let a = setup(&srv, Q1, 40000).unwrap();
        assert_eq!(a.stream_id, 1);
        assert!(a.transport.contains("client_port=40000-40001"));
        srv.play(a.session, None).unwrap();
        // Same mux shares the tuner.
        let b = setup(
            &srv,
            "src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=2",
            40002,
        )
        .unwrap();
        srv.play(b.session, None).unwrap();
        assert_eq!(srv.adapters[0].subscriber_count(), 2);
        // Other mux: no free tuner.
        let c = setup(&srv, Q2, 40004).unwrap();
        let e = srv.play(c.session, None).err().unwrap();
        assert_eq!(e.code, 503);
        assert_eq!(e.text.as_deref(), Some("No-More: frontends"));
        // DVB-T not supported by the adapter.
        let d = setup(&srv, "freq=506&msys=dvbt&bw=8&pids=0", 40006).unwrap();
        assert_eq!(srv.play(d.session, None).err().unwrap().code, 503);
        // Free both users, the mux becomes available.
        srv.teardown(a.session).unwrap();
        srv.teardown(b.session).unwrap();
        assert_eq!(srv.adapters[0].subscriber_count(), 0);
        srv.play(c.session, None).unwrap();
        assert_eq!(srv.teardown(a.session).err().unwrap().code, 454);
        let json = srv.state_json();
        assert!(json.contains("\"streams\":["));
        let sdp = srv
            .sdp(Some(c.session), None, IpAddr::V4(Ipv4Addr::LOCALHOST))
            .unwrap();
        assert!(sdp.contains("s=SatIPServer:1 1,0,0"));
        assert!(sdp.contains("a=fmtp:33 ver=1.0;src=1;tuner=1,"));
        assert!(sdp.contains("a=sendonly"));
        srv.close_all();
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn retune_single_user_and_pid_change() {
        let (srv, paths) = server_with_virtual(2);
        let a = setup(&srv, Q1, 40010).unwrap();
        srv.play(a.session, None).unwrap();
        srv.play(a.session, Some(Q2)).unwrap();
        srv.play(a.session, Some("addpids=5")).unwrap();
        {
            let st = lock(&srv.state);
            let s = &st.streams[&0];
            assert_eq!(s.adapter, Some(0));
            assert!(s.tp.pids.contains(&5));
            assert_eq!(st.ctl[0].tp.as_ref().unwrap().freq, Some(12_188_000));
        }
        // Forced frontend.
        let b = setup(&srv, &format!("{Q1}&fe=2"), 40012).unwrap();
        srv.play(b.session, None).unwrap();
        assert_eq!(lock(&srv.state).streams[&1].adapter, Some(1));
        srv.close_all();
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }

    #[test]
    fn delivers_rtp_from_virtual_tuner() {
        let (srv, paths) = server_with_virtual(1);
        let shutdown = srv.shutdown.clone();
        let reader = srv.adapters[0]
            .spawn_reader(&srv.cfg, shutdown.clone())
            .unwrap();
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let port = rx.local_addr().unwrap().port();
        let a = setup(
            &srv,
            "src=1&freq=11494&pol=h&msys=dvbs2&sr=22000&pids=1",
            port,
        )
        .unwrap();
        srv.play(a.session, None).unwrap().output.activate();
        let mut buf = [0u8; 2048];
        let n = rx.recv(&mut buf).unwrap();
        assert!(n > 12);
        assert_eq!(buf[0], 0x80);
        assert_eq!(buf[1] & 0x7f, 33);
        // Only PID 1 is delivered.
        for pkt in buf[12..n].chunks(188) {
            assert_eq!(crate::ts::pid_of(pkt), 1);
        }
        shutdown.store(true, Relaxed);
        srv.close_all();
        srv.adapters[0].wake();
        reader.join().unwrap();
        for p in paths {
            let _ = std::fs::remove_file(p);
        }
    }
}
