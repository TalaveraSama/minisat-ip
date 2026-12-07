//! minisatip-rs daemon entry point.

use minisatip_rs::config::{Config, ParseOutcome};
use minisatip_rs::server::{Identity, Server};
use minisatip_rs::{
    adapter, http, log, log_debug, log_error, log_info, log_warn, rtsp, ssdp, sys, util, APP_NAME,
    VERSION,
};
use std::fs::{self, OpenOptions};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::os::raw::c_int;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: c_int) {
    // Only an atomic store: async-signal-safe.
    STOP.store(true, Relaxed);
}

fn install_signals() {
    let handler = on_signal as extern "C" fn(c_int) as usize;
    for sig in [sys::SIGINT, sys::SIGTERM, sys::SIGHUP] {
        // SAFETY: the handler only performs an atomic store.
        unsafe {
            sys::signal(sig, handler);
        }
    }
}

/// Random RFC 4122 version 4 UUID.
fn uuid4() -> String {
    let mut b = [0u8; 16];
    for chunk in b.chunks_mut(4) {
        chunk.copy_from_slice(&util::random_u32().to_le_bytes());
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

/// Reads/updates `<cache>/bootid` ("bootid deviceid uuid", minisatip format).
fn load_identity(cfg: &Config) -> Identity {
    let path = cfg.cache_dir.join("bootid");
    let text = fs::read_to_string(&path).unwrap_or_default();
    let mut it = text.split_whitespace();
    let boot_id = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0) + 1;
    let stored_did = it.next().and_then(|v| v.parse::<u32>().ok()).unwrap_or(1);
    let uuid = it
        .next()
        .filter(|u| u.len() == 36)
        .map(str::to_string)
        .unwrap_or_else(uuid4);
    let device_id = cfg.device_id.max(stored_did).clamp(1, 255);
    save_identity(&path, boot_id, device_id, &uuid);
    Identity {
        uuid,
        boot_id,
        device_id: AtomicU32::new(device_id),
    }
}

fn save_identity(path: &Path, boot_id: u32, device_id: u32, uuid: &str) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Err(e) = fs::write(path, format!("{boot_id} {device_id} {uuid}")) {
        log_debug!("cannot write {}: {e}", path.display());
    }
}

fn listen(cfg: &Config, port: u16, what: &str) -> Option<TcpListener> {
    let ip = cfg.bind.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    match TcpListener::bind(SocketAddr::new(ip, port)) {
        Ok(l) => {
            log_info!("{what} listening on {ip}:{port}");
            Some(l)
        }
        Err(e) => {
            log_error!("{what}: cannot bind {ip}:{port}: {e}");
            None
        }
    }
}

fn spawn_named(name: &str, f: impl FnOnce() + Send + 'static) -> Option<thread::JoinHandle<()>> {
    match thread::Builder::new().name(name.into()).spawn(f) {
        Ok(h) => Some(h),
        Err(e) => {
            log_error!("cannot start thread {name}: {e}");
            None
        }
    }
}

fn main() {
    let cfg = match Config::parse(std::env::args()) {
        Ok(ParseOutcome::Run(c)) => *c,
        Ok(ParseOutcome::Exit(text)) => {
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
            return;
        }
        Err(e) => {
            eprintln!("{APP_NAME}: {e}\nTry '{APP_NAME} --help'.");
            std::process::exit(2);
        }
    };
    log::set_level(cfg.log_level);
    if !cfg.foreground {
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&cfg.log_file)
        {
            Ok(f) => log::set_file(f),
            Err(e) => eprintln!("cannot open log file {}: {e}", cfg.log_file.display()),
        }
        // Must happen before any thread is started.
        // SAFETY: plain daemon(3) call, single-threaded at this point.
        if unsafe { sys::daemon(1, 0) } != 0 {
            log_error!("daemon() failed: {}", std::io::Error::last_os_error());
            std::process::exit(1);
        }
    }
    install_signals();
    log_info!("{APP_NAME} {VERSION} starting (pid {})", std::process::id());

    let cfg = Arc::new(cfg);
    let adapters = adapter::discover(&cfg);
    if adapters.is_empty() {
        log_warn!("no adapters found (use --virtual FILE.ts to test, or -s HOST to replicate a remote SAT>IP server)");
    }
    let identity = load_identity(&cfg);
    let shutdown = Arc::new(AtomicBool::new(false));
    let srv = Server::new(cfg.clone(), adapters, identity, shutdown.clone());

    let mut readers = Vec::new();
    for ad in &srv.adapters {
        if ad.delsys.is_empty() {
            continue;
        }
        match ad.spawn_reader(&cfg, shutdown.clone()) {
            Ok(h) => readers.push(h),
            Err(e) => log_error!("adapter {}: cannot start reader: {e}", ad.id),
        }
    }

    let Some(rtsp_l) = listen(&cfg, cfg.rtsp_port, "RTSP") else {
        log_error!(
            "RTSP port unavailable (port 554 needs root or CAP_NET_BIND_SERVICE; try -y 8554)"
        );
        std::process::exit(1);
    };
    let s = srv.clone();
    spawn_named("rtsp", move || {
        rtsp::accept_loop(s, rtsp_l, "rtsp", rtsp::handle_connection)
    });
    if let Some(http_l) = listen(&cfg, cfg.http_port, "HTTP") {
        let s = srv.clone();
        spawn_named("http", move || {
            rtsp::accept_loop(s, http_l, "http", http::handle_connection)
        });
    }

    let ssdp_thread = if cfg.disable_ssdp {
        None
    } else {
        let s = srv.clone();
        let path = cfg.cache_dir.join("bootid");
        spawn_named("ssdp", move || {
            let (boot, uuid) = (s.identity.boot_id, s.identity.uuid.clone());
            ssdp::run(s.clone(), |did| save_identity(&path, boot, did, &uuid))
        })
    };

    let s = srv.clone();
    spawn_named("signal", move || {
        while !s.shutdown.load(Relaxed) {
            for ad in &s.adapters {
                ad.poll_signal();
            }
            thread::sleep(Duration::from_millis(1000));
        }
    });

    // Main thread: 200 ms housekeeping tick (RTCP, keep-alive, timeouts).
    while !STOP.load(Relaxed) {
        srv.housekeeping();
        thread::sleep(Duration::from_millis(200));
    }
    log_info!("shutting down");
    shutdown.store(true, Relaxed);
    if let Some(h) = ssdp_thread {
        let _ = h.join();
    }
    srv.close_all();
    for ad in &srv.adapters {
        ad.wake();
    }
    for h in readers {
        let _ = h.join();
    }
    log_info!("exit OK");
}

#[cfg(test)]
mod tests {
    #[test]
    fn uuid_format() {
        let u = super::uuid4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(u, super::uuid4());
    }
}
