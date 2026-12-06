//! RTSP server (SAT>IP control protocol): one thread per connection.

use crate::output::{Output, TcpSink};
use crate::proto::{parse_transport, Request, RequestReader, Response};
use crate::server::{ClientError, Server, SetupRequest};
use crate::util::{canonical_ip, host_for_url};
use std::io;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Duration;

pub const MAX_CONNECTIONS: usize = 256;

/// Accept loop shared by the RTSP and HTTP servers.
pub fn accept_loop(
    srv: Arc<Server>,
    listener: TcpListener,
    kind: &'static str,
    handler: fn(Arc<Server>, TcpStream),
) {
    let active = Arc::new(AtomicUsize::new(0));
    for conn in listener.incoming() {
        if srv.shutdown.load(Relaxed) {
            break;
        }
        let stream = match conn {
            Ok(s) => s,
            Err(e) => {
                log_warn!("{kind} accept failed: {e}");
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        if active.load(Relaxed) >= MAX_CONNECTIONS {
            log_warn!("{kind}: too many connections, rejecting");
            continue;
        }
        let peer = stream
            .peer_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        let srv = srv.clone();
        let count = active.clone();
        count.fetch_add(1, Relaxed);
        let spawned = std::thread::Builder::new()
            .name(format!("{kind}:{peer}"))
            .spawn(move || {
                handler(srv, stream);
                count.fetch_sub(1, Relaxed);
            });
        if let Err(e) = spawned {
            log_error!("{kind}: cannot spawn thread: {e}");
            active.fetch_sub(1, Relaxed);
        }
    }
}

pub fn handle_connection(srv: Arc<Server>, stream: TcpStream) {
    let Ok(peer) = stream.peer_addr() else {
        return;
    };
    let local = stream
        .local_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::from([0, 0, 0, 0]));
    let conn = srv.connection_id();
    let writer = match stream
        .try_clone()
        .and_then(|w| TcpSink::spawn(w, format!("rtsp-w{conn}"), srv.cfg.tcp_queue))
    {
        Ok(s) => s,
        Err(e) => {
            log_error!("rtsp: {e}");
            return;
        }
    };
    log_debug!("rtsp: connection {conn} from {peer}");
    let mut rd = stream;
    let _ = rd.set_read_timeout(Some(Duration::from_secs(1)));
    let mut reader = RequestReader::default();
    loop {
        match reader.next(&mut rd) {
            Ok(Some(req)) => {
                log_debug!("rtsp {conn}: {} {}", req.method, req.uri);
                let (reply, start) = handle_request(&srv, &req, peer.ip(), local, conn, &writer);
                if !writer.send(reply) {
                    break;
                }
                if let Some(out) = start {
                    out.activate();
                }
            }
            Ok(None) => break,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if srv.shutdown.load(Relaxed) || !writer.is_alive() {
                    break;
                }
            }
            Err(e) => {
                log_debug!("rtsp {conn}: read error {e}");
                break;
            }
        }
    }
    log_debug!("rtsp: connection {conn} closed");
    srv.connection_closed(conn);
}

fn error_response(e: &ClientError) -> Response {
    Response::error(e.code, e.text.as_deref())
}

/// Processes one RTSP request and returns the serialized reply plus the
/// output to start once that reply has been queued.
pub fn handle_request(
    srv: &Server,
    req: &Request,
    client: IpAddr,
    local: IpAddr,
    conn: u64,
    sink: &TcpSink,
) -> (Vec<u8>, Option<Arc<Output>>) {
    let mut start = None;
    let cseq = req.cseq();
    let mut session = req.session();
    let proto = "RTSP/1.0";
    let host = format!(
        "{}:{}",
        host_for_url(canonical_ip(local)),
        srv.cfg.rtsp_port
    );
    let resp = match req.method.as_str() {
        "OPTIONS" => {
            if session.is_some_and(|s| !srv.touch(s)) {
                Response::new(454)
            } else {
                Response::new(200).header("Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN")
            }
        }
        "GET_PARAMETER" => match session {
            Some(s) if srv.touch(s) => Response::new(200),
            _ => Response::new(454),
        },
        "DESCRIBE" => match srv.sdp(session, req.stream_id(), local) {
            Some(sdp) => Response::new(200)
                .header(format!("Content-Base: rtsp://{host}/"))
                .body("application/sdp", sdp),
            None => Response::new(404),
        },
        "SETUP" => match req.header("Transport").and_then(parse_transport) {
            None => Response::new(400),
            Some(transport) => {
                let tcp = matches!(transport, crate::proto::TransportSpec::Tcp);
                let r = srv.setup(SetupRequest {
                    session,
                    query: req.query(),
                    transport,
                    client,
                    local,
                    conn,
                    sink: tcp.then(|| sink.clone()),
                    user_agent: req.user_agent(),
                });
                match r {
                    Ok(r) => {
                        session = Some(r.session);
                        Response::new(200)
                            .header(format!("Transport: {}", r.transport))
                            .header(format!(
                                "Session: {:010};timeout={}",
                                r.session, r.timeout_secs
                            ))
                            .header(format!("com.ses.streamID: {}", r.stream_id))
                    }
                    Err(e) => error_response(&e),
                }
            }
        },
        "PLAY" => match session {
            None => Response::new(454),
            Some(s) => match srv.play(s, req.query()) {
                Ok(p) => {
                    start = Some(p.output);
                    Response::new(200)
                        .header(format!(
                            "RTP-Info: url=rtsp://{host}/stream={};seq={}",
                            p.stream_id, p.seq
                        ))
                        .header("Range: npt=0.000-")
                }
                Err(e) => error_response(&e),
            },
        },
        "TEARDOWN" => match session.map(|s| srv.teardown(s)) {
            Some(Ok(())) => Response::new(200),
            _ => Response::new(454),
        },
        _ => Response::new(501),
    };
    (resp.render(proto, cseq, session, false), start)
}
