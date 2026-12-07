//! Command line configuration, compatible with the most used minisatip flags.

use crate::dvb::frontend::{DiseqcConfig, SwitchType};
use crate::dvb::DELSYS;
use crate::log::Level;
use crate::util::parse_int;
use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

/// A TS file served as if it were a tuner (testing without hardware).
#[derive(Clone, Debug)]
pub struct VirtualAdapter {
    pub path: PathBuf,
    pub bitrate_bps: u64,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub foreground: bool,
    pub log_file: PathBuf,
    pub log_level: Level,
    pub rtsp_port: u16,
    pub http_port: u16,
    pub bind: Option<IpAddr>,
    pub http_host: Option<String>,
    pub remote_rtp: Option<IpAddr>,
    pub start_rtp: u16,
    pub device_id: u32,
    pub name: String,
    pub xml_path: String,
    pub disable_ssdp: bool,
    pub disable_dvb: bool,
    pub enabled_adapters: Option<BTreeSet<usize>>,
    pub fake_tuners: Option<(u32, u32, u32)>,
    pub delsys_override: BTreeMap<usize, Vec<u32>>,
    pub diseqc_default: DiseqcConfig,
    pub diseqc: BTreeMap<usize, DiseqcConfig>,
    pub adapter_buffer: usize,
    pub dvr_buffer: usize,
    pub udp_threshold: Duration,
    pub tcp_threshold: Duration,
    pub session_timeout: Duration,
    pub adapter_timeout: Duration,
    pub max_streams: usize,
    pub tcp_queue: usize,
    pub client_send_buffer: usize,
    pub virtual_adapters: Vec<VirtualAdapter>,
    /// Remote SAT>IP servers whose tuners are replicated (`-s`).
    pub satip_servers: Vec<crate::satip::ServerSpec>,
    /// RTP over the RTSP TCP connection for remote servers (`-O`).
    pub satip_tcp: bool,
    /// HTTP port used to read the remote desc.xml.
    pub satip_http_port: u16,
    /// SO_RCVBUF for remote RTP/UDP sockets, bytes.
    pub satip_rcvbuf: usize,
    /// Request `pids=all` from remote servers (`--satip-all-pids`).
    pub satip_all_pids: bool,
    pub cache_dir: PathBuf,
    pub document_root: Option<PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            foreground: false,
            log_file: PathBuf::from("/tmp/minisatip.log"),
            log_level: Level::Info,
            rtsp_port: 554,
            http_port: 8080,
            bind: None,
            http_host: None,
            remote_rtp: None,
            start_rtp: 5500,
            device_id: 1,
            name: "minisatip".into(),
            xml_path: "desc.xml".into(),
            disable_ssdp: false,
            disable_dvb: false,
            enabled_adapters: None,
            fake_tuners: None,
            delsys_override: BTreeMap::new(),
            diseqc_default: DiseqcConfig::default(),
            diseqc: BTreeMap::new(),
            adapter_buffer: 2000 * 188,
            dvr_buffer: 30 * 1024 * 188,
            udp_threshold: Duration::from_millis(25),
            tcp_threshold: Duration::from_millis(50),
            session_timeout: Duration::from_secs(30),
            adapter_timeout: Duration::from_secs(30),
            max_streams: 64,
            tcp_queue: 256,
            client_send_buffer: 0,
            virtual_adapters: Vec::new(),
            satip_servers: Vec::new(),
            satip_tcp: false,
            satip_http_port: 8080,
            satip_rcvbuf: 32 * 1024 * 1024,
            satip_all_pids: false,
            cache_dir: PathBuf::from("/var/cache/minisatip-rs"),
            document_root: None,
        }
    }
}

pub enum ParseOutcome {
    Run(Box<Config>),
    Exit(String),
}

impl Config {
    /// Effective LNB/switch configuration for an adapter.
    pub fn diseqc_for(&self, adapter: usize) -> DiseqcConfig {
        self.diseqc
            .get(&adapter)
            .cloned()
            .unwrap_or_else(|| self.diseqc_default.clone())
    }

    pub fn adapter_enabled(&self, adapter: usize) -> bool {
        self.enabled_adapters
            .as_ref()
            .map(|s| s.contains(&adapter))
            .unwrap_or(true)
    }

    /// Applies `ADAPTER:VALUE[,ADAPTER:VALUE]` (`*` = all adapters).
    fn per_adapter(
        &mut self,
        arg: &str,
        what: &str,
        f: impl Fn(&mut DiseqcConfig, &str) -> bool,
    ) -> Result<(), String> {
        for token in arg.split(',').filter(|t| !t.is_empty()) {
            let (who, rest) = token
                .split_once(':')
                .ok_or_else(|| format!("{what}: missing ':' in '{token}'"))?;
            if who == "*" {
                if !f(&mut self.diseqc_default, rest) {
                    return Err(format!("{what}: invalid value '{token}'"));
                }
                for d in self.diseqc.values_mut() {
                    f(d, rest);
                }
            } else {
                let id = parse_int(who)
                    .filter(|v| (0..64).contains(v))
                    .ok_or_else(|| format!("{what}: invalid adapter in '{token}'"))?
                    as usize;
                let mut d = self.diseqc_for(id);
                if !f(&mut d, rest) {
                    return Err(format!("{what}: invalid value '{token}'"));
                }
                self.diseqc.insert(id, d);
            }
        }
        Ok(())
    }

    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Result<ParseOutcome, String> {
        let mut cfg = Config::default();
        let mut it = args.into_iter().skip(1).peekable();
        while let Some(arg) = it.next() {
            let (name, inline): (String, Option<String>) =
                if let Some(long) = arg.strip_prefix("--") {
                    match long.split_once('=') {
                        Some((n, v)) => (n.to_string(), Some(v.to_string())),
                        None => (long.to_string(), None),
                    }
                } else if let Some(short) = arg.strip_prefix('-') {
                    let mut ch = short.chars();
                    let c = ch.next().ok_or("empty option")?;
                    let rest: String = ch.collect();
                    (
                        c.to_string(),
                        if rest.is_empty() { None } else { Some(rest) },
                    )
                } else {
                    return Err(format!("unexpected argument '{arg}'"));
                };
            let takes_value = !matches!(
                name.as_str(),
                "f" | "foreground"
                    | "G"
                    | "disable-ssdp"
                    | "N"
                    | "disable-dvb"
                    | "h"
                    | "help"
                    | "version"
                    | "g"
                    | "syslog"
                    | "O"
                    | "satip-tcp"
                    | "satip-all-pids"
            );
            let mut value = || -> Result<String, String> {
                if let Some(v) = inline.clone() {
                    return Ok(v);
                }
                it.next()
                    .ok_or_else(|| format!("option '{name}' needs a value"))
            };
            if !takes_value && inline.is_some() && name.len() == 1 {
                return Err(format!("option '-{name}' does not take a value"));
            }
            match name.as_str() {
                "h" | "help" => return Ok(ParseOutcome::Exit(usage())),
                "version" => {
                    return Ok(ParseOutcome::Exit(format!(
                        "{} {}",
                        crate::APP_NAME,
                        crate::VERSION
                    )))
                }
                "f" | "foreground" => cfg.foreground = true,
                "g" | "syslog" => {}
                "G" | "disable-ssdp" => cfg.disable_ssdp = true,
                "N" | "disable-dvb" => cfg.disable_dvb = true,
                "F" | "logfile" => cfg.log_file = PathBuf::from(value()?),
                "l" | "log" => {
                    let _modules = value()?;
                    cfg.log_level = cfg.log_level.max(Level::Debug);
                }
                "v" | "debug" => {
                    let _modules = value()?;
                    cfg.log_level = Level::Trace;
                }
                "y" | "rtsp-port" => cfg.rtsp_port = port(&value()?)?,
                "x" | "http-port" => cfg.http_port = port(&value()?)?,
                "P" | "udp" => cfg.start_rtp = port(&value()?)?,
                "V" | "bind" => {
                    let v = value()?;
                    cfg.bind = Some(v.parse().map_err(|_| format!("invalid --bind '{v}'"))?);
                }
                "w" | "http-host" => cfg.http_host = Some(value()?),
                "r" | "remote-rtp" => {
                    let v = value()?;
                    cfg.remote_rtp = Some(
                        v.parse()
                            .map_err(|_| format!("invalid --remote-rtp '{v}'"))?,
                    );
                }
                "D" | "device-id" => {
                    cfg.device_id = parse_int(&value()?)
                        .filter(|v| (1..=255).contains(v))
                        .ok_or("device id must be 1-255")?
                        as u32
                }
                "I" | "name-app" => cfg.name = value()?,
                "X" | "xml" => cfg.xml_path = value()?.trim_start_matches('/').to_string(),
                "R" | "document-root" => cfg.document_root = Some(PathBuf::from(value()?)),
                "z" | "cache-dir" => cfg.cache_dir = PathBuf::from(value()?),
                "e" | "enable-adapters" => cfg.enabled_adapters = Some(parse_ranges(&value()?)?),
                "a" | "adapters" => {
                    let v = value()?;
                    let n: Vec<u32> = v
                        .split(':')
                        .map(|x| parse_int(x).unwrap_or(0).max(0) as u32)
                        .collect();
                    cfg.fake_tuners = Some((
                        n.first().copied().unwrap_or(0),
                        n.get(1).copied().unwrap_or(0),
                        n.get(2).copied().unwrap_or(0),
                    ));
                }
                "Y" | "delsys" => {
                    for tok in value()?.split(',') {
                        let (a, s) = tok.split_once(':').ok_or("--delsys: use ADAPTER:SYS")?;
                        let a = parse_int(a).ok_or("--delsys: bad adapter")? as usize;
                        let s = DELSYS
                            .lookup(s)
                            .ok_or_else(|| format!("--delsys: unknown system '{s}'"))?;
                        cfg.delsys_override.entry(a).or_default().push(s);
                    }
                }
                "b" | "buffer" => {
                    let v = value()?;
                    let mut parts = v.split(':');
                    if let Some(a) = parts.next().and_then(parse_int) {
                        cfg.adapter_buffer = ((a.max(0) as usize) / 188 * 188).max(7 * 188);
                    }
                    if let Some(d) = parts.next().and_then(parse_int).filter(|d| *d > 0) {
                        cfg.dvr_buffer = d as usize;
                    }
                }
                "H" | "threshold" => {
                    let v = value()?;
                    let mut parts = v.split(':');
                    if let Some(u) = parts.next().and_then(parse_int) {
                        cfg.udp_threshold = Duration::from_millis(u.clamp(0, 200) as u64);
                    }
                    if let Some(t) = parts.next().and_then(parse_int) {
                        cfg.tcp_threshold = Duration::from_millis(t.clamp(0, 200) as u64);
                    }
                }
                "Z" | "adapter-timeout" => {
                    let v = value()?;
                    let secs = v.rsplit(':').next().and_then(parse_int).unwrap_or(30);
                    cfg.adapter_timeout = Duration::from_secs(secs.max(0) as u64);
                }
                "session-timeout" => {
                    let secs = parse_int(&value()?).ok_or("bad --session-timeout")?;
                    cfg.session_timeout = Duration::from_secs(secs.clamp(5, 3600) as u64);
                }
                "max-streams" => {
                    cfg.max_streams = parse_int(&value()?)
                        .filter(|v| (1..=1024).contains(v))
                        .ok_or("--max-streams must be 1-1024")?
                        as usize
                }
                "client-send-buffer" => {
                    cfg.client_send_buffer =
                        parse_int(&value()?).unwrap_or(0).max(0) as usize * 1024
                }
                "virtual" => {
                    let v = value()?;
                    let (path, rate) = match v.rsplit_once('@') {
                        Some((p, r)) => (p.to_string(), crate::util::parse_scaled(r, 1e6)),
                        None => (v.clone(), None),
                    };
                    cfg.virtual_adapters.push(VirtualAdapter {
                        path: PathBuf::from(path),
                        bitrate_bps: rate.filter(|r| *r > 0).unwrap_or(8_000_000) as u64,
                    });
                }
                "s" | "satip-servers" | "satip" => {
                    for v in value()?.split(',').filter(|v| !v.trim().is_empty()) {
                        cfg.satip_servers.push(crate::satip::parse_server(v)?);
                    }
                }
                "6" | "satip-xml" => {
                    for v in value()?.split(',').filter(|v| !v.trim().is_empty()) {
                        cfg.satip_servers
                            .push(crate::satip::parse_xml_url(v.trim())?);
                    }
                }
                "O" | "satip-tcp" => cfg.satip_tcp = true,
                "satip-all-pids" => cfg.satip_all_pids = true,
                "satip-http" => cfg.satip_http_port = port(&value()?)?,
                "satip-receive-buffer" => {
                    cfg.satip_rcvbuf = parse_int(&value()?)
                        .filter(|v| *v >= 0)
                        .ok_or("bad --satip-receive-buffer")?
                        as usize
                        * 1024
                }
                "L" | "lnb" => {
                    let v = value()?;
                    cfg.per_adapter(&v, "--lnb", |d, rest| {
                        let n: Vec<i64> = rest.split('-').filter_map(parse_int).collect();
                        if n.len() != 3 || n.iter().any(|x| *x < 0) {
                            return false;
                        }
                        d.lnb_low = n[0] as u32 * 1000;
                        d.lnb_high = n[1] as u32 * 1000;
                        d.lnb_switch = n[2] as u32 * 1000;
                        d.lnb_circular = 0;
                        true
                    })?;
                }
                "d" | "diseqc" => {
                    let v = value()?;
                    cfg.per_adapter(&v, "--diseqc", |d, rest| {
                        let mut fast = false;
                        let mut addr = 0x10;
                        let mut r = rest;
                        while let Some(c) = r.chars().next() {
                            match c {
                                '*' => fast = true,
                                '@' => addr = 0,
                                '.' => addr = 0x11,
                                _ => break,
                            }
                            r = &r[1..];
                        }
                        let Some((c, u)) = r.split_once('-') else {
                            return false;
                        };
                        match (parse_int(c), parse_int(u)) {
                            (Some(c), Some(u)) if c >= 0 && u >= 0 => {
                                d.fast = fast;
                                d.addr = addr;
                                d.committed_no = c as u32;
                                d.uncommitted_no = u as u32;
                                true
                            }
                            _ => false,
                        }
                    })?;
                }
                "q" | "diseqc-timing" => {
                    let v = value()?;
                    cfg.per_adapter(&v, "--diseqc-timing", |d, rest| {
                        let n: Vec<i64> = rest.split('-').filter_map(parse_int).collect();
                        if n.len() != 6 || n.iter().any(|x| *x < 0) {
                            return false;
                        }
                        d.before_cmd = n[0] as u64;
                        d.after_cmd = n[1] as u64;
                        d.after_repeated_cmd = n[2] as u64;
                        d.after_switch = n[3] as u64;
                        d.after_burst = n[4] as u64;
                        d.after_tone = n[5] as u64;
                        true
                    })?;
                }
                "u" | "unicable" | "j" | "jess" => {
                    let ty = if name == "u" || name == "unicable" {
                        SwitchType::Unicable
                    } else {
                        SwitchType::Jess
                    };
                    let v = value()?;
                    cfg.per_adapter(&v, "--unicable/--jess", |d, rest| {
                        parse_single_cable(d, rest, ty)
                    })?;
                }
                other => return Err(format!("unknown option '{other}' (see --help)")),
            }
        }
        Ok(ParseOutcome::Run(Box::new(cfg)))
    }
}

/// `SLOT-FREQ[-PIN]`, a `*` before FREQ selects 13V only.
fn parse_single_cable(d: &mut DiseqcConfig, rest: &str, ty: SwitchType) -> bool {
    let mut parts = rest.split('-');
    let slot = parts.next().and_then(parse_int);
    let freq_s = parts.next().unwrap_or("");
    let only13v = freq_s.starts_with('*');
    let freq = parse_int(freq_s.trim_start_matches('*'));
    let pin = parts.next().and_then(parse_int);
    match (slot, freq) {
        (Some(s), Some(f)) if s >= 0 && f > 0 => {
            d.switch_type = ty;
            d.uslot = s as u32;
            d.ufreq = f as u32;
            d.only13v = only13v;
            d.pin = pin.filter(|p| (0..256).contains(p)).map(|p| p as u8);
            true
        }
        _ => false,
    }
}

fn port(v: &str) -> Result<u16, String> {
    v.parse::<u16>().map_err(|_| format!("invalid port '{v}'"))
}

/// Parses `0-2,5,7`.
pub fn parse_ranges(v: &str) -> Result<BTreeSet<usize>, String> {
    let mut out = BTreeSet::new();
    for tok in v.split(',').filter(|t| !t.is_empty()) {
        let (a, b) = match tok.split_once('-') {
            Some((a, b)) => (parse_int(a), parse_int(b)),
            None => (parse_int(tok), parse_int(tok)),
        };
        match (a, b) {
            (Some(a), Some(b)) if a >= 0 && b >= a && b < 64 => {
                out.extend(a as usize..=b as usize);
            }
            _ => return Err(format!("invalid adapter range '{tok}'")),
        }
    }
    Ok(out)
}

pub fn usage() -> String {
    format!(
        "{name} {ver} - SAT>IP server for Linux DVB adapters (Rust rewrite of minisatip)

Usage: {name} [options]

  -f, --foreground            run in foreground (default: daemonize)
  -F, --logfile FILE          log file when running in background (/tmp/minisatip.log)
  -l, --log MODULES           more verbose logging (debug)
  -v, --debug MODULES         maximum verbosity (trace)
  -y, --rtsp-port PORT        RTSP port (554)
  -x, --http-port PORT        HTTP port (8080)
  -P, --udp PORT              first local RTP port (5500)
  -V, --bind IP               bind RTSP/HTTP/RTP to this address
  -w, --http-host HOST:PORT   address announced in SSDP/desc.xml
  -r, --remote-rtp IP         force RTP destination
  -D, --device-id N           SAT>IP DEVICEID.SES.COM (1)
  -I, --name-app NAME         friendly name (minisatip)
  -X, --xml PATH              description path (desc.xml)
  -G, --disable-ssdp          do not announce via SSDP
  -N, --disable-dvb           ignore local DVB adapters
  -e, --enable-adapters LIST  only use these adapters, e.g. 0-2,5
  -a, --adapters S:T:C        report S DVB-S2, T DVB-T2, C DVB-C tuners
  -Y, --delsys A:SYS[,..]     force delivery systems, e.g. 0:dvbt,1:dvbs2
  -b, --buffer X:Y            read buffer X bytes, kernel DVR buffer Y bytes
  -H, --threshold U:T         max batching delay ms for UDP:TCP (25:50)
  -Z, --adapter-timeout SECS  close idle adapters after SECS (30)
  -L, --lnb A:LOW-HIGH-SWITCH LNB in MHz (*:9750-10600-11700)
  -d, --diseqc A:C-U          committed/uncommitted repeats ([*@.]1-0)
  -q, --diseqc-timing A:B-C-R-S-U-T   DiSEqC delays in ms (15-54-15-15-15-0)
  -u, --unicable A:SLOT-FREQ[-PIN]    EN50494 single cable
  -j, --jess A:SLOT-FREQ[-PIN]        EN50607 single cable
  -R, --document-root DIR     serve extra static files from DIR
  -z, --cache-dir DIR         state directory (/var/cache/minisatip-rs)
      --session-timeout SECS  RTSP session timeout (30)
      --max-streams N         maximum concurrent streams (64)
      --client-send-buffer KB socket send buffer for clients
      --virtual FILE[@MBPS]   add a virtual tuner playing a TS file in a loop

 Replica / SAT>IP client (re-serve the tuners of another SAT>IP server):
  -s, --satip-servers [*][DELSYS[-N]:][FE@]HOST[:PORT][,..]
                              use the tuners of a remote SAT>IP server; the
                              count is read from its desc.xml (DVBS2-8 = 8);
                              repeatable. dvbs2-4:HOST forces 4 DVB-S2 tuners
                              without probing; * inverts --satip-tcp
  -O, --satip-tcp             receive RTP inside the RTSP TCP connection
                              (recommended over Internet/VPN links)
  -6, --satip-xml URL         like -s, from http://HOST:PORT/desc.xml
      --satip-http PORT       HTTP port of the remote desc.xml (8080)
      --satip-receive-buffer KB  UDP receive buffer (32768)
      --satip-all-pids        always request the full TS (pids=all) instead
                              of only the PIDs the local clients need
  -h, --help                  this help
      --version               print version
",
        name = crate::APP_NAME,
        ver = crate::VERSION
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Config {
        let v = std::iter::once("prog".to_string()).chain(args.iter().map(|s| s.to_string()));
        match Config::parse(v).unwrap() {
            ParseOutcome::Run(c) => *c,
            ParseOutcome::Exit(_) => panic!("unexpected exit"),
        }
    }

    #[test]
    fn basic_flags() {
        let c = parse(&["-f", "-y", "8554", "--http-port=8081", "-G", "-e", "0-2,5"]);
        assert!(c.foreground && c.disable_ssdp);
        assert_eq!(c.rtsp_port, 8554);
        assert_eq!(c.http_port, 8081);
        assert_eq!(
            c.enabled_adapters.unwrap().into_iter().collect::<Vec<_>>(),
            vec![0, 1, 2, 5]
        );
        let c = parse(&["-y8554"]);
        assert_eq!(c.rtsp_port, 8554);
    }

    #[test]
    fn lnb_and_diseqc() {
        let c = parse(&[
            "-L",
            "*:10750-0-0",
            "-L",
            "1:9750-10600-11700",
            "-d",
            "0:*@2-1",
        ]);
        assert_eq!(c.diseqc_default.lnb_low, 10_750_000);
        assert_eq!(c.diseqc_for(1).lnb_switch, 11_700_000);
        let d0 = c.diseqc_for(0);
        assert!(d0.fast);
        assert_eq!(d0.addr, 0);
        assert_eq!((d0.committed_no, d0.uncommitted_no), (2, 1));
        assert_eq!(d0.lnb_low, 10_750_000);
    }

    #[test]
    fn unicable() {
        let c = parse(&["-u", "0:1-1210-5", "-j", "1:2-*1400"]);
        let d = c.diseqc_for(0);
        assert_eq!(d.switch_type, SwitchType::Unicable);
        assert_eq!((d.uslot, d.ufreq, d.pin), (1, 1210, Some(5)));
        let j = c.diseqc_for(1);
        assert_eq!(j.switch_type, SwitchType::Jess);
        assert!(j.only13v);
    }

    #[test]
    fn satip_client_options() {
        let c = parse(&[
            "-N",
            "-O",
            "-s",
            "10.0.20.19",
            "--satip",
            "dvbs2-4:casa:8554,otro",
        ]);
        assert!(c.satip_tcp && c.disable_dvb && !c.satip_all_pids);
        assert!(parse(&["--satip-all-pids"]).satip_all_pids);
        assert_eq!(c.satip_servers.len(), 3);
        assert_eq!(c.satip_servers[1].count, 4);
        assert_eq!(c.satip_servers[1].rtsp_port, Some(8554));
        let c = parse(&[
            "--satip-http",
            "8081",
            "-6",
            "http://h:81/x.xml",
            "--satip-receive-buffer",
            "1024",
        ]);
        assert_eq!((c.satip_http_port, c.satip_rcvbuf), (8081, 1024 * 1024));
        assert_eq!(c.satip_servers[0].http_port, Some(81));
        assert!(Config::parse(vec!["p".into(), "-s".into(), "h:x".into()]).is_err());
    }

    #[test]
    fn virtual_and_errors() {
        let c = parse(&["--virtual", "/tmp/a.ts@12.5"]);
        assert_eq!(c.virtual_adapters[0].bitrate_bps, 12_500_000);
        let bad = Config::parse(vec!["p".to_string(), "--nope".to_string()]);
        assert!(bad.is_err());
    }
}
