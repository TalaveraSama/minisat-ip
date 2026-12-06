//! HTTP server: UPnP description, JSON state, a status page and
//! `GET /?msys=...` transport stream delivery.

use crate::output::TcpSink;
use crate::proto::{Request, RequestReader, Response};
use crate::server::Server;
use crate::util::{canonical_ip, host_for_url, xml_escape};
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::path::{Component, Path};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;

/// `host:port` announced to clients (desc.xml, SSDP LOCATION).
pub fn http_host(srv: &Server, local: IpAddr) -> String {
    srv.cfg.http_host.clone().unwrap_or_else(|| {
        format!(
            "{}:{}",
            host_for_url(canonical_ip(local)),
            srv.cfg.http_port
        )
    })
}

pub fn description_xml(srv: &Server, host: &str) -> String {
    let name = xml_escape(&srv.cfg.name);
    format!(
        "<?xml version=\"1.0\"?>\
<root xmlns=\"urn:schemas-upnp-org:device-1-0\" configId=\"1\">\
<specVersion><major>1</major><minor>1</minor></specVersion>\
<device><deviceType>urn:ses-com:device:SatIPServer:1</deviceType>\
<friendlyName>{name}</friendlyName><manufacturer>minisatip-rs</manufacturer>\
<manufacturerURL>https://github.com/TalaveraSama/minisat-ip</manufacturerURL>\
<modelDescription>{app} for Linux</modelDescription><modelName>{name}</modelName>\
<modelNumber>{ver}</modelNumber><modelURL></modelURL><serialNumber>1</serialNumber>\
<UDN>uuid:{uuid}</UDN>\
<presentationURL>http://{host}/</presentationURL>\r\n\
<satip:X_SATIPCAP xmlns:satip=\"urn:ses-com:satip\">{caps}</satip:X_SATIPCAP>\
</device></root>",
        app = crate::APP_NAME,
        ver = crate::VERSION,
        uuid = srv.identity.uuid,
        host = xml_escape(host),
        caps = srv.capabilities(),
    )
}

const INDEX_HTML: &str = r#"<!doctype html><html><head><meta charset="utf-8">
<title>minisatip-rs</title><style>
body{font-family:system-ui,sans-serif;margin:2em;background:#111;color:#eee}
table{border-collapse:collapse;margin-bottom:2em}td,th{border:1px solid #444;padding:4px 8px;font-size:14px}
th{background:#222}.ok{color:#6c6}.bad{color:#c66}</style></head><body>
<h1>minisatip-rs</h1><div id="srv"></div><h2>Adapters</h2><table id="ad"></table>
<h2>Streams</h2><table id="st"></table>
<script>
function row(c,h){return '<tr>'+c.map(x=>h?'<th>'+x+'</th>':'<td>'+x+'</td>').join('')+'</tr>'}
function esc(s){return String(s).replace(/[&<>"]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]))}
async function upd(){try{const j=await (await fetch('state.json')).json();
document.getElementById('srv').textContent=j.server.name+' '+j.server.version+' - uptime '+j.server.uptime+'s';
document.getElementById('ad').innerHTML=row(['#','Name','Systems','Tuned','Users','PIDs','Signal','Quality','Lock','SNR dB','MB'],1)+
j.adapters.map(a=>row([a.id,esc(a.name),a.delsys.join(','),esc(a.tuned),a.users,esc(a.pids),a.strength,a.quality,
'<span class='+(a.lock?'ok>yes':'bad>no')+'</span>',a.snr_db,(a.bytes/1048576).toFixed(1)])).join('');
document.getElementById('st').innerHTML=row(['ID','Client','Type','Adapter','Transponder','Packets','MB','Dropped','Agent'],1)+
j.streams.map(s=>row([s.id,esc(s.client),s.type,s.adapter,esc(s.tp),s.packets,(s.bytes/1048576).toFixed(1),s.dropped,esc(s.useragent)])).join('');
}catch(e){}}
upd();setInterval(upd,2000);
</script></body></html>"#;

pub fn handle_connection(srv: Arc<Server>, stream: TcpStream) {
    let Ok(peer) = stream.peer_addr() else {
        return;
    };
    let local = stream
        .local_addr()
        .map(|a| a.ip())
        .unwrap_or(IpAddr::from([0, 0, 0, 0]));
    let mut rd = stream;
    let _ = rd.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = rd.set_write_timeout(Some(Duration::from_secs(10)));
    let mut reader = RequestReader::default();
    while let Ok(Some(req)) = reader.next(&mut rd) {
        if srv.shutdown.load(Relaxed) {
            return;
        }
        log_debug!("http {peer}: {} {}", req.method, req.uri);
        let head = req.method == "HEAD";
        if req.method != "GET" && !head {
            let _ = rd.write_all(&Response::new(405).render(&http_proto(&req), None, None, false));
            return;
        }
        let path = req.path().to_string();
        if !head
            && path == "/"
            && req
                .query()
                .is_some_and(|q| q.contains("freq=") || q.contains("msys="))
        {
            stream_ts(&srv, &req, rd, peer.ip());
            return;
        }
        let resp = route(&srv, &req, &path, local);
        let keep = req
            .header("Connection")
            .is_some_and(|c| c.eq_ignore_ascii_case("keep-alive"));
        let resp = resp.header(if keep {
            "Connection: keep-alive"
        } else {
            "Connection: close"
        });
        if rd
            .write_all(&resp.render(&http_proto(&req), None, None, head))
            .is_err()
            || !keep
        {
            return;
        }
    }
}

fn http_proto(req: &Request) -> String {
    if req.protocol.starts_with("HTTP/") {
        req.protocol.clone()
    } else {
        "HTTP/1.0".into()
    }
}

fn route(srv: &Server, req: &Request, path: &str, local: IpAddr) -> Response {
    let xml = format!("/{}", srv.cfg.xml_path);
    if path == xml || path == "/desc.xml" {
        let host = http_host(srv, local);
        return Response::new(200)
            .header("Cache-Control: no-cache")
            .header(format!("X-SATIP-RTSP-Port: {}", srv.cfg.rtsp_port))
            .body("text/xml", description_xml(srv, &host));
    }
    match path {
        "/state.json" => Response::new(200)
            .header("Cache-Control: no-cache")
            .header("Access-Control-Allow-Origin: *")
            .body("application/json", srv.state_json()),
        "/" | "/index.html" => Response::new(200).body("text/html; charset=utf-8", INDEX_HTML),
        _ => match static_file(srv, path) {
            Some((ct, data)) => Response::new(200).body(ct, data),
            None => {
                log_debug!("http: 404 {}", req.uri);
                Response::new(404)
            }
        },
    }
}

/// Serves files from `--document-root`, refusing path traversal.
fn static_file(srv: &Server, path: &str) -> Option<(&'static str, Vec<u8>)> {
    let root = srv.cfg.document_root.as_ref()?;
    let rel = Path::new(path.trim_start_matches('/'));
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let full = root.join(rel);
    let meta = std::fs::metadata(&full).ok()?;
    if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
        return None;
    }
    let ct = match full.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "html" | "htm" => "text/html",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "xml" => "text/xml",
        "json" => "application/json",
        "js" => "application/javascript",
        "css" => "text/css",
        "m3u" | "m3u8" => "audio/x-mpegurl",
        _ => "application/octet-stream",
    };
    std::fs::read(&full).ok().map(|d| (ct, d))
}

/// `GET /?msys=...&freq=...&pids=...`: the connection becomes a TS pipe.
fn stream_ts(srv: &Arc<Server>, req: &Request, stream: TcpStream, client: IpAddr) {
    let conn = srv.connection_id();
    let proto = http_proto(req);
    let sink = match stream
        .try_clone()
        .and_then(|w| TcpSink::spawn(w, format!("http-w{conn}"), srv.cfg.tcp_queue))
    {
        Ok(s) => s,
        Err(e) => {
            log_error!("http: {e}");
            return;
        }
    };
    if srv.cfg.client_send_buffer > 0 {
        use std::os::unix::io::AsRawFd;
        crate::sys::set_send_buffer(stream.as_raw_fd(), srv.cfg.client_send_buffer);
    }
    let header = format!(
        "{proto} 200 OK\r\nServer: {}/{}\r\nContent-Type: video/mp2t\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        crate::APP_NAME,
        crate::VERSION
    )
    .into_bytes();
    let query = req.query().unwrap_or("");
    let id = match srv.http_stream(query, client, conn, sink.clone(), header) {
        Ok(id) => id,
        Err(e) => {
            let r = Response::error(e.code, e.text.as_deref()).header("Connection: close");
            sink.send(r.render(&proto, None, None, false));
            return;
        }
    };
    // Wait for the client to go away (EOF), the writer to fail or shutdown.
    let mut rd = stream;
    let _ = rd.set_read_timeout(Some(Duration::from_secs(1)));
    let mut b = [0u8; 1024];
    loop {
        match rd.read(&mut b) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            }
            Err(_) => break,
        }
        if srv.shutdown.load(Relaxed) || !sink.is_alive() {
            break;
        }
    }
    srv.close_stream_by_id(id);
    srv.connection_closed(conn);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_shape() {
        let cfg = crate::config::Config {
            fake_tuners: Some((2, 1, 0)),
            name: "a&b".into(),
            ..Default::default()
        };
        let srv = Server::new(
            Arc::new(cfg),
            Vec::new(),
            crate::server::Identity {
                uuid: "u-1".into(),
                boot_id: 3,
                device_id: std::sync::atomic::AtomicU32::new(1),
            },
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let x = description_xml(&srv, "10.0.0.2:8080");
        assert!(x.contains(">DVBS2-2,DVBT-1</satip:X_SATIPCAP>"));
        assert!(x.contains("<friendlyName>a&amp;b</friendlyName>"));
        assert!(x.contains("<UDN>uuid:u-1</UDN>"));
        assert!(x.contains("http://10.0.0.2:8080/"));
        assert_eq!(
            http_host(&srv, "192.168.1.5".parse().unwrap()),
            "192.168.1.5:8080"
        );
    }
}
