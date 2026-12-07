//! Tuner adapters: device control state plus a dedicated reader thread
//! that reads the transport stream and fans it out to subscribed outputs.
//!
//! The data path never takes the global control lock: the reader works on
//! an `Arc` snapshot of its subscribers that is swapped on every change.

use crate::config::Config;
use crate::dvb::frontend::{
    delsys_compatible, open_dvr, DemuxFilter, DiseqcConfig, Frontend, SwitchState, TuneError,
};
use crate::dvb::{snr_reference_db10, sys, SignalLevel, Transponder, PID_ALL};
use crate::output::{Output, Scratch};
use crate::satip::{RemoteSession, RemoteTarget, TsBuffer};
use crate::sys::{poll_one, POLLIN};
use crate::ts::{find_sync, PidSet, TS_PACKET};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub enum AdapterKind {
    Dvb {
        adapter: u32,
        frontend: u32,
    },
    Virtual {
        path: PathBuf,
        bitrate_bps: u64,
    },
    /// A tuner of a remote SAT>IP server (replica mode, `-s`).
    SatIp {
        target: Arc<RemoteTarget>,
        index: u32,
    },
}

/// One output subscribed to an adapter, with its precomputed PID bitmap.
pub struct Subscriber {
    pub pids: PidSet,
    pub output: Arc<Output>,
}

#[derive(Clone)]
enum SourceDesc {
    Dvr(Arc<File>),
    File(PathBuf, u64),
    Remote(Arc<TsBuffer>),
}

struct SourceSlot {
    generation: u64,
    src: Option<SourceDesc>,
}

/// Latest frontend readings, published lock-free for RTCP/state.json.
#[derive(Default)]
pub struct SignalStats {
    pub status: AtomicU32,
    pub strength: AtomicU32,
    pub quality: AtomicU32,
    pub ber: AtomicU32,
    pub db10: AtomicU32,
    pub valid: AtomicBool,
}

pub struct Adapter {
    pub id: usize,
    pub kind: AdapterKind,
    pub name: String,
    pub delsys: Vec<u32>,
    pub diseqc: DiseqcConfig,
    subs: Mutex<Arc<Vec<Arc<Subscriber>>>>,
    source: Mutex<SourceSlot>,
    source_cv: Condvar,
    frontend: Mutex<Option<Arc<Frontend>>>,
    snr_ref_db10: AtomicU32,
    prefer_v5: AtomicBool,
    pub signal: Arc<SignalStats>,
    pub bytes_in: AtomicU64,
    pub sync_losses: AtomicU64,
}

impl Adapter {
    pub fn new(
        id: usize,
        kind: AdapterKind,
        name: String,
        delsys: Vec<u32>,
        diseqc: DiseqcConfig,
    ) -> Adapter {
        Adapter {
            id,
            kind,
            name,
            delsys,
            diseqc,
            subs: Mutex::new(Arc::new(Vec::new())),
            source: Mutex::new(SourceSlot {
                generation: 0,
                src: None,
            }),
            source_cv: Condvar::new(),
            frontend: Mutex::new(None),
            snr_ref_db10: AtomicU32::new(800),
            prefer_v5: AtomicBool::new(true),
            signal: Arc::new(SignalStats::default()),
            bytes_in: AtomicU64::new(0),
            sync_losses: AtomicU64::new(0),
        }
    }

    pub fn is_virtual(&self) -> bool {
        matches!(self.kind, AdapterKind::Virtual { .. })
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.kind, AdapterKind::SatIp { .. })
    }

    pub fn supports(&self, msys: u32) -> bool {
        delsys_compatible(&self.delsys, msys)
    }

    pub fn subscriber_count(&self) -> usize {
        lock(&self.subs).len()
    }

    /// Atomically replaces the set of outputs fed by this adapter.
    pub fn set_subscribers(&self, subs: Vec<Arc<Subscriber>>) {
        *lock(&self.subs) = Arc::new(subs);
        self.source_cv.notify_all();
    }

    fn set_source(&self, src: Option<SourceDesc>) {
        let mut slot = lock(&self.source);
        slot.generation += 1;
        slot.src = src;
        self.source_cv.notify_all();
    }

    /// Makes the reader drop buffered data (after a retune).
    fn bump_generation(&self) {
        let mut slot = lock(&self.source);
        slot.generation += 1;
        self.source_cv.notify_all();
    }

    /// Wakes the reader so it can observe shutdown.
    pub fn wake(&self) {
        self.source_cv.notify_all();
    }

    pub fn signal_level(&self) -> SignalLevel {
        if self.is_virtual() {
            return SignalLevel {
                strength: 240,
                quality: 15,
                lock: true,
            };
        }
        if !self.signal.valid.load(Relaxed) {
            if self.is_remote() && lock(&self.source).src.is_some() {
                // No RTCP from the remote yet: report a locked tuner.
                return SignalLevel {
                    strength: 200,
                    quality: 12,
                    lock: true,
                };
            }
            return SignalLevel::UNKNOWN;
        }
        SignalLevel {
            strength: self.signal.strength.load(Relaxed),
            quality: self.signal.quality.load(Relaxed),
            lock: self.signal.status.load(Relaxed) & crate::dvb::api::FE_HAS_LOCK != 0,
        }
    }

    /// Reads frontend statistics (called from the signal thread).
    pub fn poll_signal(&self) {
        if self.is_remote() {
            // Updated from the remote RTCP reports.
            return;
        }
        let fe = lock(&self.frontend).clone();
        let Some(fe) = fe else {
            self.signal.valid.store(false, Relaxed);
            return;
        };
        let mut v5 = self.prefer_v5.load(Relaxed);
        match fe.read_signal(self.snr_ref_db10.load(Relaxed), &mut v5) {
            Ok(raw) => {
                self.prefer_v5.store(v5, Relaxed);
                let s = &self.signal;
                s.status.store(raw.status, Relaxed);
                s.strength.store(raw.strength as u32 * 255 / 65535, Relaxed);
                s.quality.store(raw.snr as u32 * 15 / 65535, Relaxed);
                s.ber.store(raw.ber, Relaxed);
                s.db10.store(raw.db10.unwrap_or(0), Relaxed);
                s.valid.store(true, Relaxed);
            }
            Err(e) => {
                log_debug!("adapter {}: signal read failed: {e}", self.id);
                self.signal.valid.store(false, Relaxed);
            }
        }
    }

    pub fn spawn_reader(
        self: &Arc<Self>,
        cfg: &Config,
        shutdown: Arc<AtomicBool>,
    ) -> io::Result<thread::JoinHandle<()>> {
        let ad = self.clone();
        let threshold = cfg.udp_threshold.min(cfg.tcp_threshold);
        let size = cfg.adapter_buffer;
        thread::Builder::new()
            .name(format!("adapter{}", self.id))
            .spawn(move || ad.reader_loop(threshold, size, shutdown))
    }

    fn reader_loop(&self, threshold: Duration, size: usize, shutdown: Arc<AtomicBool>) {
        let size = (size / TS_PACKET).max(28) * TS_PACKET;
        let mut buf = vec![0u8; size];
        let mut fill = 0usize;
        let mut generation = u64::MAX;
        let mut src: Option<Source> = None;
        let mut last_flush = Instant::now();
        let mut scratch = Scratch::default();
        while !shutdown.load(Relaxed) {
            {
                let slot = lock(&self.source);
                if slot.generation != generation {
                    generation = slot.generation;
                    src = slot.src.clone().and_then(|d| Source::open(d).ok());
                    fill = 0;
                    if let Some(s) = src.as_mut() {
                        s.drain();
                    }
                }
                if src.is_none() || self.subscriber_count() == 0 {
                    let _guard = self
                        .source_cv
                        .wait_timeout(slot, Duration::from_millis(500));
                    continue;
                }
            }
            let n = match src.as_mut() {
                Some(s) => s.read(&mut buf[fill..]),
                None => 0,
            };
            fill += n;
            let full = fill + 7 * TS_PACKET > buf.len();
            if fill >= TS_PACKET && (full || last_flush.elapsed() >= threshold) {
                let start = match find_sync(&buf[..fill]) {
                    Some(0) => 0,
                    Some(p) => {
                        self.sync_losses.fetch_add(1, Relaxed);
                        p
                    }
                    None => {
                        self.sync_losses.fetch_add(1, Relaxed);
                        fill
                    }
                };
                let usable = (fill - start) / TS_PACKET * TS_PACKET;
                if usable > 0 {
                    self.dispatch(&buf[start..start + usable], &mut scratch);
                    self.bytes_in.fetch_add(usable as u64, Relaxed);
                }
                buf.copy_within(start + usable..fill, 0);
                fill -= start + usable;
                last_flush = Instant::now();
            }
        }
    }

    fn dispatch(&self, data: &[u8], scratch: &mut Scratch) {
        let subs = lock(&self.subs).clone();
        for s in subs.iter() {
            s.output.deliver(data, &s.pids, scratch);
        }
    }
}

/// Runtime data source owned by the reader thread.
enum Source {
    Dvr(Arc<File>),
    Remote(Arc<TsBuffer>),
    Paced {
        file: File,
        bytes_per_sec: u64,
        start: Instant,
        sent: u64,
    },
}

impl Source {
    fn open(d: SourceDesc) -> io::Result<Source> {
        Ok(match d {
            SourceDesc::Dvr(f) => Source::Dvr(f),
            SourceDesc::Remote(b) => Source::Remote(b),
            SourceDesc::File(p, bps) => Source::Paced {
                file: File::open(&p)?,
                bytes_per_sec: (bps / 8).max(TS_PACKET as u64),
                start: Instant::now(),
                sent: 0,
            },
        })
    }

    /// Discards stale data left in the kernel buffer from the old tuning.
    fn drain(&mut self) {
        if let Source::Remote(b) = self {
            b.clear();
        }
        if let Source::Dvr(f) = self {
            let mut b = [0u8; 16 * 1024];
            for _ in 0..512 {
                match (&**f).read(&mut b) {
                    Ok(n) if n > 0 => {}
                    _ => break,
                }
            }
        }
    }

    fn read(&mut self, buf: &mut [u8]) -> usize {
        match self {
            Source::Remote(b) => b.pop(buf, Duration::from_millis(50)),
            Source::Dvr(f) => {
                match poll_one(f.as_raw_fd(), POLLIN, 50) {
                    Ok(r) if r & POLLIN != 0 => {}
                    Ok(_) => return 0,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(10));
                        return 0;
                    }
                }
                match (&**f).read(buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
                    Err(e) => {
                        // EOVERFLOW: the kernel ring overflowed, data was lost.
                        log_debug!("dvr read: {e}");
                        0
                    }
                }
            }
            Source::Paced {
                file,
                bytes_per_sec,
                start,
                sent,
            } => {
                let due = start.elapsed().as_micros() as u64 * *bytes_per_sec / 1_000_000;
                if due.saturating_sub(*sent) > *bytes_per_sec {
                    // We were paused (no subscribers): restart the clock
                    // instead of bursting the backlog.
                    *start = Instant::now();
                    *sent = 0;
                    return 0;
                }
                let allowed = due.saturating_sub(*sent) as usize;
                let want = allowed.min(buf.len()) / TS_PACKET * TS_PACKET;
                if want < 7 * TS_PACKET {
                    thread::sleep(Duration::from_millis(5));
                    return 0;
                }
                match file.read(&mut buf[..want]) {
                    Ok(0) => {
                        let _ = file.seek(SeekFrom::Start(0));
                        0
                    }
                    Ok(n) => {
                        *sent += n as u64;
                        n
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                        0
                    }
                }
            }
        }
    }
}

/// Control-plane state of an adapter, guarded by the server's core lock.
#[derive(Default)]
pub struct AdapterCtl {
    pub open: bool,
    pub fe: Option<Arc<Frontend>>,
    pub tp: Option<Transponder>,
    pub users: BTreeSet<usize>,
    pub filters: BTreeMap<u16, DemuxFilter>,
    pub switch: SwitchState,
    pub idle_since: Option<Instant>,
    pub tunes: u64,
    /// RTSP session with the remote server (replica adapters only).
    pub remote: Option<RemoteSession>,
    remote_buf: Option<Arc<TsBuffer>>,
    /// Last automatic reconnection attempt of a dead remote session.
    pub last_retry: Option<Instant>,
}

impl AdapterCtl {
    /// True when the adapter currently delivers `tp` (a dead remote
    /// session counts as not tuned, so it gets re-established).
    pub fn tuned_to(&self, tp: &Transponder) -> bool {
        self.open && !self.remote_failed() && self.tp.as_ref().is_some_and(|t| t.same_mux(tp))
    }

    /// True when the remote SAT>IP session died (connection lost, 454...).
    pub fn remote_failed(&self) -> bool {
        self.remote.as_ref().is_some_and(|r| r.is_failed())
    }

    /// Opens the devices if needed (frontend + DVR, or the virtual file).
    pub fn ensure_open(&mut self, ad: &Adapter, cfg: &Config) -> io::Result<()> {
        if self.open {
            return Ok(());
        }
        match &ad.kind {
            AdapterKind::Dvb { adapter, frontend } => {
                let fe = Arc::new(Frontend::open(*adapter, *frontend, true)?);
                let dvr = Arc::new(open_dvr(*adapter, *frontend, cfg.dvr_buffer)?);
                *lock(&ad.frontend) = Some(fe.clone());
                ad.prefer_v5.store(true, Relaxed);
                ad.set_source(Some(SourceDesc::Dvr(dvr)));
                self.fe = Some(fe);
                log_info!("adapter {} opened ({})", ad.id, ad.name);
            }
            AdapterKind::Virtual { path, bitrate_bps } => {
                File::open(path)?;
                ad.set_source(Some(SourceDesc::File(path.clone(), *bitrate_bps)));
                log_info!("virtual adapter {} opened ({})", ad.id, path.display());
            }
            AdapterKind::SatIp { .. } => {
                // The RTSP session is created by tune(); here only the
                // buffer the reader consumes.
                let buf = Arc::new(TsBuffer::new(crate::satip::BUFFER_MAX));
                ad.set_source(Some(SourceDesc::Remote(buf.clone())));
                self.remote_buf = Some(buf);
                log_info!("adapter {} opened ({})", ad.id, ad.name);
            }
        }
        self.open = true;
        self.switch = SwitchState::default();
        Ok(())
    }

    pub fn tune(&mut self, ad: &Adapter, cfg: &Config, tp: &Transponder) -> Result<(), TuneError> {
        self.ensure_open(ad, cfg).map_err(TuneError::Io)?;
        // New mux: drop the old PID filters and stale buffered data.
        self.filters.clear();
        if let Some(fe) = &self.fe {
            fe.tune(tp, &ad.diseqc, &mut self.switch)?;
        }
        if let AdapterKind::SatIp { target, .. } = &ad.kind {
            // Close the old session first so the remote tuner is free.
            self.remote = None;
            self.tp = None;
            let buf = self.remote_buf.clone().expect("opened");
            buf.clear();
            let query = crate::satip::tuning_query(tp, target.fe);
            let label = format!("adapter{}", ad.id);
            let sess = RemoteSession::open(target, &query, buf, ad.signal.clone(), &label)
                .map_err(|e| {
                    log_warn!(
                        "adapter {}: SAT>IP {}:{}: {e}",
                        ad.id,
                        target.host,
                        target.port
                    );
                    TuneError::Io(io::Error::other(e.to_string()))
                })?;
            self.remote = Some(sess);
            self.last_retry = None;
        }
        ad.snr_ref_db10.store(snr_reference_db10(tp), Relaxed);
        ad.signal.valid.store(false, Relaxed);
        ad.bump_generation();
        self.tp = Some(tp.clone());
        self.tunes += 1;
        Ok(())
    }

    /// Adds/removes hardware PID filters to match `wanted`.
    pub fn sync_filters(&mut self, ad: &Adapter, wanted: &BTreeSet<u16>) {
        if let (Some(r), AdapterKind::SatIp { target, .. }) = (self.remote.as_mut(), &ad.kind) {
            // Only the PIDs our clients need cross the network.
            r.set_pids(&crate::satip::pids_param(wanted, target.all_pids));
            return;
        }
        let AdapterKind::Dvb { adapter, frontend } = ad.kind else {
            return;
        };
        let wanted: BTreeSet<u16> = if wanted.contains(&PID_ALL) {
            [PID_ALL].into_iter().collect()
        } else {
            wanted.clone()
        };
        self.filters.retain(|pid, _| wanted.contains(pid));
        for &pid in &wanted {
            if self.filters.contains_key(&pid) {
                continue;
            }
            match DemuxFilter::open(adapter, frontend, pid) {
                Ok(f) => {
                    log_debug!("adapter {}: filter on pid {pid}", ad.id);
                    self.filters.insert(pid, f);
                }
                Err(e) => log_warn!("adapter {}: cannot filter pid {pid}: {e}", ad.id),
            }
        }
    }

    /// Releases all devices.
    pub fn close(&mut self, ad: &Adapter) {
        if !self.open {
            return;
        }
        self.filters.clear();
        self.remote = None;
        self.remote_buf = None;
        ad.set_subscribers(Vec::new());
        ad.set_source(None);
        *lock(&ad.frontend) = None;
        ad.signal.valid.store(false, Relaxed);
        self.fe = None;
        self.tp = None;
        self.open = false;
        self.idle_since = None;
        log_info!("adapter {} closed", ad.id);
    }
}

/// Builds the adapter list from local hardware and virtual sources.
pub fn discover(cfg: &Config) -> Vec<Arc<Adapter>> {
    let mut out: Vec<Arc<Adapter>> = Vec::new();
    if !cfg.disable_dvb {
        for p in crate::dvb::frontend::probe_frontends() {
            let id = out.len();
            if !cfg.adapter_enabled(id) {
                log_info!("adapter {id} ({}) disabled by -e", p.name);
                out.push(Arc::new(Adapter::new(
                    id,
                    AdapterKind::Dvb {
                        adapter: p.adapter,
                        frontend: p.frontend,
                    },
                    p.name,
                    Vec::new(),
                    cfg.diseqc_for(id),
                )));
                continue;
            }
            let delsys = cfg.delsys_override.get(&id).cloned().unwrap_or(p.delsys);
            log_info!(
                "adapter {id}: /dev/dvb/adapter{}/frontend{} \"{}\" [{}]",
                p.adapter,
                p.frontend,
                p.name,
                delsys
                    .iter()
                    .map(|s| crate::dvb::DELSYS.name(*s))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            out.push(Arc::new(Adapter::new(
                id,
                AdapterKind::Dvb {
                    adapter: p.adapter,
                    frontend: p.frontend,
                },
                p.name,
                delsys,
                cfg.diseqc_for(id),
            )));
        }
    }
    for v in &cfg.virtual_adapters {
        let id = out.len();
        let delsys = cfg.delsys_override.get(&id).cloned().unwrap_or_else(|| {
            vec![
                sys::DVBS,
                sys::DVBS2,
                sys::DVBT,
                sys::DVBT2,
                sys::DVBC_ANNEX_A,
            ]
        });
        log_info!(
            "adapter {id}: virtual tuner {} @ {} bit/s",
            v.path.display(),
            v.bitrate_bps
        );
        out.push(Arc::new(Adapter::new(
            id,
            AdapterKind::Virtual {
                path: v.path.clone(),
                bitrate_bps: v.bitrate_bps,
            },
            format!("virtual:{}", v.path.display()),
            delsys,
            cfg.diseqc_for(id),
        )));
    }
    if !cfg.satip_servers.is_empty() {
        let remotes = crate::satip::resolve_servers(
            &cfg.satip_servers,
            cfg.satip_tcp,
            cfg.satip_http_port,
            cfg.satip_rcvbuf,
            cfg.satip_all_pids,
        );
        for (target, delsys, count) in remotes {
            if !target.tcp {
                if let Ok(ip) = target.host.parse() {
                    if !crate::satip::is_private(ip) {
                        log_warn!(
                            "SAT>IP {}: RTP over UDP across the Internet loses packets, \
                             consider --satip-tcp",
                            target.host
                        );
                    }
                }
            }
            for index in 0..count {
                let id = out.len();
                let ds = cfg
                    .delsys_override
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| vec![delsys]);
                let name = format!("SAT>IP {}:{} #{index}", target.host, target.port);
                log_info!(
                    "adapter {id}: {name} [{}] via {}",
                    crate::dvb::DELSYS.name(delsys),
                    if target.tcp { "RTP/TCP" } else { "RTP/UDP" }
                );
                out.push(Arc::new(Adapter::new(
                    id,
                    AdapterKind::SatIp {
                        target: target.clone(),
                        index,
                    },
                    name,
                    ds,
                    cfg.diseqc_for(id),
                )));
            }
        }
    }
    out
}

/// Locks a mutex, recovering from poisoning (a panicked client thread must
/// not take the whole server down).
pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}
