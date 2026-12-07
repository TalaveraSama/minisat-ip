//! End-to-end test: runs the real binary with a virtual tuner (a TS file)
//! and talks RTSP (UDP and interleaved TCP), HTTP and JSON to it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn ts_packet(pid: u16, cc: u8) -> [u8; 188] {
    let mut p = [0xffu8; 188];
    p[0] = 0x47;
    p[1] = (pid >> 8) as u8 & 0x1f;
    p[2] = pid as u8;
    p[3] = 0x10 | (cc & 0x0f);
    p
}

struct Daemon {
    child: Child,
    rtsp: u16,
    http: u16,
    dir: std::path::PathBuf,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn start() -> Daemon {
    start_with("main", 0, true, &[])
}

/// Spawns the daemon; `rtp_slot` keeps the RTP port ranges of concurrently
/// running daemons apart.
fn start_with(tag: &str, rtp_slot: u16, with_virtual: bool, extra: &[String]) -> Daemon {
    let dir = std::env::temp_dir().join(format!("minisatip-rs-e2e-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut args: Vec<String> = Vec::new();
    if with_virtual {
        let ts = dir.join("mux.ts");
        let mut f = std::fs::File::create(&ts).unwrap();
        for k in 0..4000u32 {
            f.write_all(&ts_packet((k % 4) as u16, k as u8)).unwrap();
        }
        drop(f);
        args.push("--virtual".into());
        args.push(format!("{}@20", ts.display()));
    }
    let (rtsp, http) = (free_port(), free_port());
    let rtp = 20000 + ((std::process::id() % 5000) as u16 * 2 + rtp_slot * 10000) % 40000;
    let child = Command::new(env!("CARGO_BIN_EXE_minisatip-rs"))
        .args(["-f", "-G", "-N", "-V", "127.0.0.1"])
        .args(["-y", &rtsp.to_string(), "-x", &http.to_string()])
        .args(["-P", &rtp.to_string(), "-z", dir.to_str().unwrap()])
        .args(&args)
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn daemon");
    let d = Daemon {
        child,
        rtsp,
        http,
        dir,
    };
    let t0 = Instant::now();
    while TcpStream::connect(("127.0.0.1", rtsp)).is_err() {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "daemon did not start"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    d
}

fn http_get(port: u16, path: &str) -> (String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "GET {path} HTTP/1.0\r\nHost: x\r\n\r\n").unwrap();
    read_response(&mut BufReader::new(s))
}

/// Reads one response (headers + Content-Length body).
fn read_response<R: BufRead>(r: &mut R) -> (String, String) {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        assert!(r.read_line(&mut line).unwrap() > 0, "connection closed");
        if line == "\r\n" {
            break;
        }
        head.push_str(&line);
    }
    let len = head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .map(|v| v.trim().parse::<usize>().unwrap())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).unwrap();
    (head, String::from_utf8(body).unwrap())
}

fn header<'a>(head: &'a str, name: &str) -> &'a str {
    head.lines()
        .find_map(|l| l.strip_prefix(&format!("{name}: ")))
        .unwrap_or_else(|| panic!("missing {name} in\n{head}"))
}

fn rtsp(w: &mut TcpStream, r: &mut BufReader<TcpStream>, req: &str, cseq: u32) -> (String, String) {
    write!(w, "{req}\r\nCSeq: {cseq}\r\n\r\n").unwrap();
    let (h, b) = read_response(r);
    assert!(h.contains(&format!("CSeq: {cseq}")), "{h}");
    (h, b)
}

const Q: &str = "src=1&freq=11494&pol=h&ro=0.35&msys=dvbs2&mtype=8psk&plts=on&sr=22000&fec=23";

#[test]
fn end_to_end() {
    let mut d = start();
    let url = format!("rtsp://127.0.0.1:{}/", d.rtsp);

    // --- HTTP: description and state
    let mut s = TcpStream::connect(("127.0.0.1", d.http)).unwrap();
    s.write_all(b"GET /desc.xml HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let (h, xml) = read_response(&mut BufReader::new(s));
    assert!(h.starts_with("HTTP/1.1 200 OK"), "{h}");
    assert!(xml.contains("DVBS2-1"), "{xml}");
    assert_eq!(header(&h, "X-SATIP-RTSP-Port"), d.rtsp.to_string());

    // --- RTSP over UDP
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let cport = rx.local_addr().unwrap().port();
    let mut w = TcpStream::connect(("127.0.0.1", d.rtsp)).unwrap();
    w.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut r = BufReader::new(w.try_clone().unwrap());
    let (h, _) = rtsp(&mut w, &mut r, &format!("OPTIONS {url} RTSP/1.0"), 1);
    assert!(h.contains("Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN"));
    let (h, _) = rtsp(
        &mut w,
        &mut r,
        &format!(
            "SETUP {url}?{Q}&pids=0,1 RTSP/1.0\r\nTransport: RTP/AVP;unicast;client_port={cport}-{}",
            cport + 1
        ),
        2,
    );
    assert!(h.starts_with("RTSP/1.0 200 OK"), "{h}");
    let session = header(&h, "Session").split(';').next().unwrap().to_string();
    assert_eq!(session.len(), 10);
    assert_eq!(header(&h, "com.ses.streamID"), "1");
    assert!(header(&h, "Transport").contains(&format!("client_port={cport}-")));
    let (h, _) = rtsp(
        &mut w,
        &mut r,
        &format!("PLAY {url}stream=1?delpids=0 RTSP/1.0\r\nSession: {session}"),
        3,
    );
    assert!(h.starts_with("RTSP/1.0 200 OK"), "{h}");
    assert!(header(&h, "RTP-Info").contains("stream=1;seq="));
    let mut buf = [0u8; 2048];
    let mut got = 0;
    while got < 20 {
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(buf[0], 0x80);
        if n == 12 {
            continue; // keep-alive
        }
        assert_eq!((n - 12) % 188, 0);
        for p in buf[12..n].chunks(188) {
            assert_eq!(p[0], 0x47);
            assert_eq!(((p[1] as u16 & 0x1f) << 8) | p[2] as u16, 1, "only pid 1");
        }
        got += 1;
    }
    let (h, sdp) = rtsp(
        &mut w,
        &mut r,
        &format!("DESCRIBE {url} RTSP/1.0\r\nSession: {session}"),
        4,
    );
    assert!(h.contains("Content-Type: application/sdp"));
    assert!(sdp.contains("a=control:stream=1"), "{sdp}");
    assert!(sdp.contains("ver=1.0;src=1;tuner=1,"), "{sdp}");
    assert!(sdp.contains("pids=1"), "{sdp}");
    assert!(sdp.contains("a=sendonly"));

    // A second session on the same mux shares the tuner; another mux fails.
    let (h, _) = rtsp(
        &mut w,
        &mut r,
        &format!(
            "SETUP {url}?src=1&freq=12188&pol=v&msys=dvbs2&sr=27500&pids=0 RTSP/1.0\r\nTransport: RTP/AVP;unicast;client_port=40000-40001"
        ),
        5,
    );
    let s2 = header(&h, "Session").split(';').next().unwrap().to_string();
    let (h, body) = rtsp(
        &mut w,
        &mut r,
        &format!("PLAY {url}stream=2 RTSP/1.0\r\nSession: {s2}"),
        6,
    );
    assert!(h.starts_with("RTSP/1.0 503"), "{h}");
    assert_eq!(body, "No-More: frontends");
    let (h, _) = rtsp(
        &mut w,
        &mut r,
        &format!("TEARDOWN {url}stream=2 RTSP/1.0\r\nSession: {s2}"),
        7,
    );
    assert!(h.starts_with("RTSP/1.0 200"), "{h}");

    // --- RTSP interleaved over TCP (shares the tuned adapter)
    let mut tw = TcpStream::connect(("127.0.0.1", d.rtsp)).unwrap();
    tw.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut tr = BufReader::new(tw.try_clone().unwrap());
    let (h, _) = rtsp(
        &mut tw,
        &mut tr,
        &format!("SETUP {url}?{Q}&pids=2 RTSP/1.0\r\nTransport: RTP/AVP/TCP;interleaved=0-1"),
        1,
    );
    assert!(header(&h, "Transport").starts_with("RTP/AVP/TCP;interleaved=0-1"));
    let ts = header(&h, "Session").split(';').next().unwrap().to_string();
    let (h, _) = rtsp(
        &mut tw,
        &mut tr,
        &format!("PLAY {url}stream=2 RTSP/1.0\r\nSession: {ts}"),
        2,
    );
    assert!(h.starts_with("RTSP/1.0 200"), "{h}");
    let mut frames = 0;
    while frames < 5 {
        let mut hdr = [0u8; 4];
        tr.read_exact(&mut hdr).unwrap();
        assert_eq!(hdr[0], b'$', "interleaved frame expected");
        let len = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
        let mut body = vec![0u8; len];
        tr.read_exact(&mut body).unwrap();
        if hdr[1] == 0 && len > 12 {
            for p in body[12..].chunks(188) {
                assert_eq!(((p[1] as u16 & 0x1f) << 8) | p[2] as u16, 2);
            }
            frames += 1;
        }
    }

    // --- HTTP streaming
    let mut hs = TcpStream::connect(("127.0.0.1", d.http)).unwrap();
    hs.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    hs.write_all(format!("GET /?{Q}&pids=0,3 HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .unwrap();
    let mut hr = BufReader::new(hs);
    let mut status = String::new();
    hr.read_line(&mut status).unwrap();
    assert!(status.starts_with("HTTP/1.1 200 OK"), "{status}");
    loop {
        let mut l = String::new();
        hr.read_line(&mut l).unwrap();
        if l == "\r\n" {
            break;
        }
    }
    let mut data = vec![0u8; 188 * 50];
    hr.read_exact(&mut data).unwrap();
    for p in data.chunks(188) {
        assert_eq!(p[0], 0x47);
        let pid = ((p[1] as u16 & 0x1f) << 8) | p[2] as u16;
        assert!(pid == 0 || pid == 3, "unexpected pid {pid}");
    }

    // --- state.json shows the three streams
    let mut s = TcpStream::connect(("127.0.0.1", d.http)).unwrap();
    s.write_all(b"GET /state.json HTTP/1.0\r\n\r\n").unwrap();
    let (_, json) = read_response(&mut BufReader::new(s));
    assert_eq!(json.matches("\"session\"").count(), 3, "{json}");
    assert!(json.contains("\"type\":\"rtp-udp\""));
    assert!(json.contains("\"type\":\"rtp-tcp\""));
    assert!(json.contains("\"type\":\"http\""));

    let (h, _) = rtsp(
        &mut w,
        &mut r,
        &format!("TEARDOWN {url}stream=1 RTSP/1.0\r\nSession: {session}"),
        8,
    );
    assert!(h.starts_with("RTSP/1.0 200"), "{h}");
    let (h, _) = rtsp(
        &mut w,
        &mut r,
        &format!("PLAY {url}stream=1 RTSP/1.0\r\nSession: {session}"),
        9,
    );
    assert!(h.starts_with("RTSP/1.0 454"), "{h}");

    // --- graceful shutdown on SIGTERM
    let ok = Command::new("kill")
        .args(["-TERM", &d.child.id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let t0 = Instant::now();
    loop {
        if let Some(st) = d.child.try_wait().unwrap() {
            assert!(st.success(), "exit status {st}");
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "no exit after SIGTERM"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Replica mode: a second instance re-serves the tuner of the first one
/// (`-s`), over RTP/UDP and over RTP interleaved in RTSP/TCP (`-O`).
#[test]
fn replica_of_remote_server() {
    let home = start_with("home", 1, true, &[]);
    for (tag, slot, tcp) in [("replica-udp", 2, false), ("replica-tcp", 3, true)] {
        let mut extra = vec![
            "-s".to_string(),
            format!("127.0.0.1:{}", home.rtsp),
            "--satip-http".to_string(),
            home.http.to_string(),
        ];
        if tcp {
            extra.push("-O".into());
        }
        let rep = start_with(tag, slot, false, &extra);
        let (_, xml) = http_get(rep.http, "/desc.xml");
        assert!(xml.contains("DVBS2-1"), "{tag}: {xml}");

        // A normal client of the replica.
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let cport = rx.local_addr().unwrap().port();
        let url = format!("rtsp://127.0.0.1:{}/", rep.rtsp);
        let mut w = TcpStream::connect(("127.0.0.1", rep.rtsp)).unwrap();
        w.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let mut r = BufReader::new(w.try_clone().unwrap());
        let (h, _) = rtsp(
            &mut w,
            &mut r,
            &format!(
                "SETUP {url}?{Q}&pids=0,1 RTSP/1.0\r\nTransport: RTP/AVP;unicast;client_port={cport}-{}",
                cport + 1
            ),
            1,
        );
        assert!(h.starts_with("RTSP/1.0 200 OK"), "{tag}: {h}");
        let session = header(&h, "Session").split(';').next().unwrap().to_string();
        let (h, _) = rtsp(
            &mut w,
            &mut r,
            &format!("PLAY {url}stream=1?delpids=0 RTSP/1.0\r\nSession: {session}"),
            2,
        );
        assert!(h.starts_with("RTSP/1.0 200 OK"), "{tag}: {h}");
        let mut buf = [0u8; 2048];
        let mut got = 0;
        while got < 20 {
            let n = rx.recv(&mut buf).expect("RTP from the replica");
            if n == 12 {
                continue;
            }
            assert_eq!((n - 12) % 188, 0);
            for p in buf[12..n].chunks(188) {
                assert_eq!(p[0], 0x47);
                assert_eq!(
                    ((p[1] as u16 & 0x1f) << 8) | p[2] as u16,
                    1,
                    "{tag}: only pid 1"
                );
            }
            got += 1;
        }
        // Only the needed PIDs are requested from the home server.
        let t0 = Instant::now();
        let json = loop {
            let (_, json) = http_get(home.http, "/state.json");
            if json.contains("\"pids\":\"1\"") || t0.elapsed() > Duration::from_secs(5) {
                break json;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(json.contains("\"pids\":\"1\""), "{tag}: {json}");
        let kind = if tcp { "rtp-tcp" } else { "rtp-udp" };
        assert!(
            json.contains(&format!("\"type\":\"{kind}\"")),
            "{tag}: {json}"
        );
        let (h, _) = rtsp(
            &mut w,
            &mut r,
            &format!("TEARDOWN {url}stream=1 RTSP/1.0\r\nSession: {session}"),
            3,
        );
        assert!(h.starts_with("RTSP/1.0 200"), "{tag}: {h}");
        drop(rep);
    }
}
