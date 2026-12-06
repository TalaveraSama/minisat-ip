//! Data-path micro-benchmarks. Run with:
//! `cargo test --release --test bench -- --ignored --nocapture`

use minisatip_rs::output::{filter_ts, packetize, send_batch, UDP_MAX_TS};
use minisatip_rs::ts::PidSet;
use std::collections::BTreeSet;
use std::net::UdpSocket;
use std::sync::atomic::AtomicU16;
use std::time::Instant;

fn mux(packets: usize, pids: u16) -> Vec<u8> {
    let mut v = Vec::with_capacity(packets * 188);
    for k in 0..packets {
        let pid = (k as u16 * 7) % pids;
        let mut p = [0xffu8; 188];
        p[0] = 0x47;
        p[1] = (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x10 | (k as u8 & 0x0f);
        v.extend_from_slice(&p);
    }
    v
}

fn mbps(bytes: usize, secs: f64) -> f64 {
    bytes as f64 * 8.0 / secs / 1e6
}

#[test]
#[ignore]
fn bench_filter_and_packetize() {
    // A 40 Mbit/s-like mux with 64 PIDs; a client wants 4 of them.
    let data = mux(2000 * 7, 64);
    let wanted: BTreeSet<u16> = [0u16, 7, 14, 21].into_iter().collect();
    let some = PidSet::from_pids(&wanted);
    let all = PidSet::from_pids(&[8192u16].into_iter().collect());
    let seq = AtomicU16::new(0);
    let (mut out, mut bounds) = (Vec::new(), Vec::new());
    for (name, pids) in [("4 of 64 pids", &some), ("all pids", &all)] {
        let iters = 400;
        let t = Instant::now();
        let mut ts = 0;
        for _ in 0..iters {
            out.clear();
            bounds.clear();
            ts += packetize(
                &data,
                pids,
                UDP_MAX_TS,
                &seq,
                0,
                1,
                false,
                &mut out,
                &mut bounds,
            );
        }
        let s = t.elapsed().as_secs_f64();
        println!(
            "packetize RTP ({name}): input {:.0} Mbit/s, {:.1} M TS packets/s",
            mbps(data.len() * iters, s),
            ts as f64 / s / 1e6
        );
        let t = Instant::now();
        for _ in 0..iters {
            out.clear();
            filter_ts(&data, pids, &mut out);
        }
        let s = t.elapsed().as_secs_f64();
        println!(
            "filter HTTP   ({name}): input {:.0} Mbit/s",
            mbps(data.len() * iters, s)
        );
    }
}

#[test]
#[ignore]
fn bench_udp_send() {
    let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
    let tx = UdpSocket::bind("127.0.0.1:0").unwrap();
    tx.connect(rx.local_addr().unwrap()).unwrap();
    rx.set_nonblocking(true).unwrap();
    let data = mux(64 * 7, 8);
    let all = PidSet::from_pids(&[8192u16].into_iter().collect());
    let seq = AtomicU16::new(0);
    let (mut out, mut bounds) = (Vec::new(), Vec::new());
    packetize(
        &data,
        &all,
        UDP_MAX_TS,
        &seq,
        0,
        1,
        false,
        &mut out,
        &mut bounds,
    );
    let drain = |rx: &UdpSocket| {
        let mut b = [0u8; 2048];
        while rx.recv(&mut b).is_ok() {}
    };
    let rounds = 2000;
    let t = Instant::now();
    let mut sent = 0;
    for _ in 0..rounds {
        sent += send_batch(&tx, &out, &bounds);
        drain(&rx);
    }
    let s1 = t.elapsed().as_secs_f64();
    let t = Instant::now();
    let mut sent2 = 0;
    for _ in 0..rounds {
        for &(o, l) in &bounds {
            if tx.send(&out[o..o + l]).is_ok() {
                sent2 += 1;
            }
        }
        drain(&rx);
    }
    let s2 = t.elapsed().as_secs_f64();
    println!(
        "UDP batched (sendmmsg): {:.0} k datagrams/s; one send() per datagram: {:.0} k datagrams/s",
        sent as f64 / s1 / 1e3,
        sent2 as f64 / s2 / 1e3
    );
}
