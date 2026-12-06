//! DVB domain model: delivery systems, modulation enums and SAT>IP
//! transponder parameters (URL query parsing and description strings).

pub mod api;
pub mod frontend;

use crate::util::{parse_int, parse_scaled};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// Bidirectional mapping between SAT>IP URL tokens and kernel enum values.
pub struct EnumMap(pub &'static [(&'static str, u32)]);

impl EnumMap {
    /// Case-insensitive lookup; AUTO entries (empty names) never match.
    pub fn lookup(&self, s: &str) -> Option<u32> {
        if s.is_empty() {
            return None;
        }
        self.0
            .iter()
            .find(|(k, _)| !k.is_empty() && k.eq_ignore_ascii_case(s))
            .map(|&(_, v)| v)
    }

    /// Name used in SAT>IP descriptions ("" for AUTO/unknown).
    pub fn name(&self, v: u32) -> &'static str {
        self.0
            .iter()
            .find(|&&(_, x)| x == v)
            .map(|&(k, _)| k)
            .unwrap_or("")
    }
}

pub mod sys {
    pub const UNDEFINED: u32 = 0;
    pub const DVBC_ANNEX_A: u32 = 1;
    pub const DVBC_ANNEX_B: u32 = 2;
    pub const DVBT: u32 = 3;
    pub const DSS: u32 = 4;
    pub const DVBS: u32 = 5;
    pub const DVBS2: u32 = 6;
    pub const DVBH: u32 = 7;
    pub const ISDBT: u32 = 8;
    pub const ISDBS: u32 = 9;
    pub const ISDBC: u32 = 10;
    pub const ATSC: u32 = 11;
    pub const ATSCMH: u32 = 12;
    pub const DTMB: u32 = 13;
    pub const CMMB: u32 = 14;
    pub const DAB: u32 = 15;
    pub const DVBT2: u32 = 16;
    pub const TURBO: u32 = 17;
    pub const DVBC_ANNEX_C: u32 = 18;
    pub const DVBC2: u32 = 19;
}

pub const QPSK: u32 = 0;
pub const QAM_16: u32 = 1;
pub const QAM_64: u32 = 3;
pub const QAM_256: u32 = 5;
pub const QAM_AUTO: u32 = 6;
pub const PSK_8: u32 = 9;

pub const FEC_AUTO: u32 = 9;
pub const ROLLOFF_AUTO: u32 = 3;
pub const PILOT_AUTO: u32 = 2;
pub const INVERSION_AUTO: u32 = 2;
pub const GUARD_INTERVAL_AUTO: u32 = 4;
pub const TRANSMISSION_MODE_AUTO: u32 = 2;
pub const PLS_MODE_ROOT: u32 = 0;

pub static DELSYS: EnumMap = EnumMap(&[
    ("undefined", sys::UNDEFINED),
    ("dvbc", sys::DVBC_ANNEX_A),
    ("dvbcb", sys::DVBC_ANNEX_B),
    ("dvbt", sys::DVBT),
    ("dss", sys::DSS),
    ("dvbs", sys::DVBS),
    ("dvbs2", sys::DVBS2),
    ("dvbh", sys::DVBH),
    ("isdbt", sys::ISDBT),
    ("isdbs", sys::ISDBS),
    ("isdbc", sys::ISDBC),
    ("atsc", sys::ATSC),
    ("atscmh", sys::ATSCMH),
    ("dmbth", sys::DTMB),
    ("cmmb", sys::CMMB),
    ("dab", sys::DAB),
    ("dvbt2", sys::DVBT2),
    ("turbo", sys::TURBO),
    ("dvbcc", sys::DVBC_ANNEX_C),
    ("dvbc2", sys::DVBC2),
]);

pub static POLARIZATION: EnumMap =
    EnumMap(&[("none", 0), ("v", 1), ("h", 2), ("r", 3), ("l", 4)]);

pub static ROLLOFF: EnumMap = EnumMap(&[
    ("0.35", 0),
    ("0.20", 1),
    ("0.25", 2),
    ("", ROLLOFF_AUTO),
    ("0.15", 4),
    ("0.10", 5),
    ("0.05", 6),
]);

pub static MODULATION: EnumMap = EnumMap(&[
    ("qpsk", QPSK),
    ("16qam", QAM_16),
    ("32qam", 2),
    ("64qam", QAM_64),
    ("128qam", 4),
    ("256qam", QAM_256),
    ("", QAM_AUTO),
    ("8vsb", 7),
    ("16vsb", 8),
    ("8psk", PSK_8),
    ("16apsk", 10),
    ("32apsk", 11),
    ("dqpsk", 12),
    ("qam_4_nr", 13),
    ("64apsk", 14),
    ("128apsk", 15),
    ("256apsk", 16),
]);

pub static FEC: EnumMap = EnumMap(&[
    ("none", 0),
    ("12", 1),
    ("23", 2),
    ("34", 3),
    ("45", 4),
    ("56", 5),
    ("67", 6),
    ("78", 7),
    ("89", 8),
    ("", FEC_AUTO),
    ("35", 10),
    ("910", 11),
    ("25", 12),
    ("14", 13),
    ("13", 14),
]);

pub static PILOT: EnumMap = EnumMap(&[("on", 0), ("off", 1), ("", PILOT_AUTO)]);

pub static GUARD_INTERVAL: EnumMap = EnumMap(&[
    ("132", 0),
    ("116", 1),
    ("18", 2),
    ("14", 3),
    ("", GUARD_INTERVAL_AUTO),
    ("1128", 5),
    ("19128", 6),
    ("19256", 7),
    ("pn420", 8),
    ("pn595", 9),
    ("pn945", 10),
]);

pub static TRANSMISSION_MODE: EnumMap = EnumMap(&[
    ("2k", 0),
    ("8k", 1),
    ("", TRANSMISSION_MODE_AUTO),
    ("4k", 3),
    ("1k", 4),
    ("16k", 5),
    ("32k", 6),
    ("c1", 7),
    ("c3780", 8),
]);

pub static PLS_MODE: EnumMap = EnumMap(&[("root", 0), ("gold", 1), ("combo", 2)]);

pub static INVERSION: EnumMap = EnumMap(&[("0", 0), ("1", 1), ("", INVERSION_AUTO)]);

/// Pseudo-PID meaning "the whole transport stream".
pub const PID_ALL: u16 = 8192;

/// True for satellite delivery systems.
pub fn is_satellite(s: u32) -> bool {
    s == sys::DVBS || s == sys::DVBS2
}

pub fn is_terrestrial(s: u32) -> bool {
    s == sys::DVBT || s == sys::DVBT2 || s == sys::ISDBT
}

pub fn is_cable(s: u32) -> bool {
    s == sys::DVBC_ANNEX_A || s == sys::DVBC2 || s == sys::DVBC_ANNEX_C
}

/// Tuning request as described by SAT>IP URL parameters.
///
/// Frequencies are kHz, symbol rates symbols/s, bandwidth Hz (as minisatip).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Transponder {
    pub sys: Option<u32>,
    pub freq: Option<u32>,
    pub inversion: Option<u32>,
    pub tmode: Option<u32>,
    pub gi: Option<u32>,
    pub bw: Option<u32>,
    pub sm: Option<u32>,
    pub t2id: Option<u32>,
    pub fe: Option<u32>,
    pub ro: Option<u32>,
    pub mtype: Option<u32>,
    pub plts: Option<u32>,
    pub fec: Option<u32>,
    pub sr: Option<u32>,
    pub pol: Option<u32>,
    pub diseqc: Option<u32>,
    pub c2tft: Option<u32>,
    pub ds: Option<u32>,
    pub plp_isi: Option<u32>,
    pub pls_mode: Option<u32>,
    pub pls_code: Option<u32>,
    pub pids: BTreeSet<u16>,
}

/// Parses `pids=` style lists: `all`, `none`, `0,16,17`.
pub fn parse_pid_list(val: &str) -> Vec<u16> {
    let mut out = Vec::new();
    for tok in val.split(',') {
        match tok {
            "all" => out.push(PID_ALL),
            "none" | "" => {}
            t => {
                if let Some(p) = parse_int(t) {
                    if (0..=PID_ALL as i64).contains(&p) {
                        out.push(p as u16);
                    }
                }
            }
        }
    }
    out
}

/// Converts a PLS ROOT code into the equivalent GOLD code.
pub fn pls_root_to_gold(root: u32) -> u32 {
    let mut x: u32 = 1;
    for g in 0..0x3ffff {
        if x == root {
            return g;
        }
        x = (((x ^ (x >> 7)) & 1) << 17) | (x >> 1);
    }
    0x3ffff
}

impl Transponder {
    /// True when the request asks for the full transport stream.
    pub fn wants_all_pids(&self) -> bool {
        self.pids.contains(&PID_ALL)
    }

    /// Applies a SAT>IP query string (`msys=dvbs2&freq=11494&...`).
    ///
    /// Semantics follow minisatip: `freq=` starts a fresh tuning request,
    /// otherwise only the given parameters change; `addpids`/`delpids`
    /// edit the current PID set.
    pub fn apply_query(&mut self, query: &str) {
        let query = query.split_once('?').map(|(_, q)| q).unwrap_or(query);
        let fresh = query.split('&').any(|kv| kv.starts_with("freq="));
        if fresh {
            *self = Transponder::default();
        }
        let mut req = Transponder {
            pids: std::mem::take(&mut self.pids),
            ..Default::default()
        };
        for token in query.split('&') {
            let (key, val) = token.split_once('=').unwrap_or((token, ""));
            let num = || parse_int(val).filter(|v| *v >= 0).map(|v| v as u32);
            match key {
                "msys" => req.sys = DELSYS.lookup(val),
                "freq" => {
                    req.freq = parse_scaled(val, 1000.0)
                        .filter(|f| *f > 0 && *f < u32::MAX as i64)
                        .map(|f| f as u32)
                }
                "pol" => req.pol = POLARIZATION.lookup(val),
                "sr" => {
                    let sr = parse_int(val).unwrap_or(0);
                    let sr = if (0..=1_000_000).contains(&sr) { sr } else { 0 };
                    req.sr = Some(sr as u32 * 1000);
                }
                "fe" => req.fe = num(),
                "src" => req.diseqc = num().filter(|v| *v > 0),
                "ro" => req.ro = ROLLOFF.lookup(val),
                "mtype" => req.mtype = MODULATION.lookup(val),
                "fec" => req.fec = FEC.lookup(val),
                "plts" => req.plts = PILOT.lookup(val),
                "gi" => req.gi = GUARD_INTERVAL.lookup(val),
                "tmode" => req.tmode = TRANSMISSION_MODE.lookup(val),
                "bw" => {
                    let ok = |v: &i64| (0..=100_000_000).contains(v);
                    req.bw = parse_scaled(val, 1_000_000.0)
                        .filter(ok)
                        .or_else(|| parse_scaled(val, 1000.0).filter(ok))
                        .or_else(|| parse_scaled(val, 1.0).filter(ok))
                        .map(|v| v as u32);
                }
                "specinv" => req.inversion = num(),
                "c2tft" => req.c2tft = num(),
                "ds" => req.ds = num(),
                "plp" | "isi" => req.plp_isi = num(),
                "plsm" => req.pls_mode = PLS_MODE.lookup(val),
                "plsc" => req.pls_code = num(),
                "pids" => {
                    req.pids.clear();
                    req.pids.extend(parse_pid_list(val));
                }
                "addpids" => req.pids.extend(parse_pid_list(val)),
                "delpids" => {
                    for p in parse_pid_list(val) {
                        req.pids.remove(&p);
                    }
                }
                _ => {}
            }
        }
        if req.pls_mode == Some(PLS_MODE_ROOT) {
            if let Some(code) = req.pls_code {
                req.pls_code = Some(pls_root_to_gold(code));
            }
        }
        self.merge(req);
    }

    /// Copies every parameter set in `s` (minisatip `copy_dvb_parameters`).
    fn merge(&mut self, s: Transponder) {
        macro_rules! take {
            ($($f:ident),*) => { $( if s.$f.is_some() { self.$f = s.$f; } )* };
        }
        take!(
            sys, freq, inversion, tmode, gi, bw, sm, t2id, fe, ro, mtype, plts, fec, sr, pol,
            diseqc, c2tft, ds, plp_isi, pls_mode, pls_code
        );
        self.pids = s.pids;
        if self.diseqc.unwrap_or(0) < 1 {
            self.diseqc = Some(1);
        }
        if self.mtype.is_none() {
            match self.sys {
                Some(sys::DVBS2) => self.mtype = Some(PSK_8),
                Some(sys::DVBS) => self.mtype = Some(QPSK),
                _ => {}
            }
        }
    }

    /// True when there is enough information to tune a frontend.
    pub fn has_tuning(&self) -> bool {
        self.freq.unwrap_or(0) > 0
    }

    /// True when `other` can be served by a frontend already tuned to `self`
    /// (minisatip `compare_tunning_parameters` == 0).
    pub fn same_mux(&self, other: &Transponder) -> bool {
        let f1 = self.freq.unwrap_or(0) as i64;
        let f2 = other.freq.unwrap_or(0) as i64;
        if (f1 - f2).abs() > 1000 {
            return false;
        }
        if self.plp_isi != other.plp_isi || self.diseqc != other.diseqc {
            return false;
        }
        if other.pol.unwrap_or(0) > 0 && other.pol != self.pol {
            return false;
        }
        let (sr1, sr2) = (self.sr.unwrap_or(0), other.sr.unwrap_or(0));
        if sr1 > 1000 && sr2 > 1000 && sr1 != sr2 {
            return false;
        }
        let (m1, m2) = (
            self.mtype.unwrap_or(QAM_AUTO),
            other.mtype.unwrap_or(QAM_AUTO),
        );
        if m1 != QAM_AUTO && m2 != QAM_AUTO && m1 != m2 {
            return false;
        }
        if let (Some(a), Some(b)) = (self.sys, other.sys) {
            if a != b && !(is_satellite(a) && is_satellite(b)) {
                return false;
            }
        }
        true
    }

    /// The PID list as rendered in `pids=`.
    pub fn pids_string(&self) -> String {
        render_pids(&self.pids)
    }

    /// SAT>IP `fmtp`/RTCP description (minisatip `describe_adapter`).
    pub fn describe(&self, tuner: u32, sig: SignalLevel, pids: &str) -> String {
        let mut s = String::with_capacity(128);
        let sys = self.sys.unwrap_or(sys::UNDEFINED);
        let opt = |v: Option<u32>| v.map(|x| x.to_string()).unwrap_or_default();
        if sys == sys::UNDEFINED {
            let _ = write!(s, "ver=1.0;src=1;tuner={tuner},0,0,0,0,,,,,,,;pids=");
        } else if is_satellite(sys) {
            let _ = write!(
                s,
                "ver=1.0;src={};tuner={},{},{},{},{},{},{},{},{},{},{},{};pids=",
                self.diseqc.unwrap_or(0),
                tuner,
                sig.strength,
                sig.lock as u8,
                sig.quality,
                self.freq.unwrap_or(0) / 1000,
                POLARIZATION.name(self.pol.unwrap_or(0)),
                DELSYS.name(sys),
                MODULATION.name(self.mtype.unwrap_or(QAM_AUTO)),
                PILOT.name(self.plts.unwrap_or(PILOT_AUTO)),
                ROLLOFF.name(self.ro.unwrap_or(ROLLOFF_AUTO)),
                self.sr.unwrap_or(0) / 1000,
                FEC.name(self.fec.unwrap_or(FEC_AUTO)),
            );
        } else if sys == sys::DVBT || sys == sys::DVBT2 {
            let _ = write!(
                s,
                "ver=1.1;tuner={},{},{},{},{:.2},{},{},{},{},{},{},{},{},{};pids=",
                tuner,
                sig.strength,
                sig.lock as u8,
                sig.quality,
                self.freq.unwrap_or(0) as f64 / 1000.0,
                self.bw.unwrap_or(8_000_000) / 1_000_000,
                DELSYS.name(sys),
                TRANSMISSION_MODE.name(self.tmode.unwrap_or(TRANSMISSION_MODE_AUTO)),
                MODULATION.name(self.mtype.unwrap_or(QAM_AUTO)),
                GUARD_INTERVAL.name(self.gi.unwrap_or(GUARD_INTERVAL_AUTO)),
                FEC.name(self.fec.unwrap_or(FEC_AUTO)),
                opt(self.plp_isi),
                self.t2id.unwrap_or(0),
                self.sm.unwrap_or(0),
            );
        } else {
            let _ = write!(
                s,
                "ver=1.2;tuner={},{},{},{},{:.2},{},{},{},{},{},{},{},{};pids=",
                tuner,
                sig.strength,
                sig.lock as u8,
                sig.quality,
                self.freq.unwrap_or(0) as f64 / 1000.0,
                self.bw.unwrap_or(8_000_000) / 1_000_000,
                DELSYS.name(sys),
                MODULATION.name(self.mtype.unwrap_or(QAM_AUTO)),
                self.sr.unwrap_or(0) / 1000,
                self.c2tft.unwrap_or(0),
                opt(self.ds),
                opt(self.plp_isi),
                INVERSION.name(self.inversion.unwrap_or(INVERSION_AUTO)),
            );
        }
        s.push_str(pids);
        s
    }

    /// Short human readable summary for logs.
    pub fn summary(&self) -> String {
        format!(
            "{} {}MHz pol={} sr={} src={} pids={}",
            DELSYS.name(self.sys.unwrap_or(0)),
            self.freq.unwrap_or(0) as f64 / 1000.0,
            POLARIZATION.name(self.pol.unwrap_or(0)),
            self.sr.unwrap_or(0) / 1000,
            self.diseqc.unwrap_or(0),
            self.pids_string()
        )
    }
}

/// Renders a PID set as SAT>IP text (`all`, `none` or `0,16,17`).
pub fn render_pids(pids: &BTreeSet<u16>) -> String {
    if pids.contains(&PID_ALL) {
        "all".into()
    } else if pids.is_empty() {
        "none".into()
    } else {
        let mut s = String::new();
        for (i, p) in pids.iter().enumerate() {
            if i > 0 {
                s.push(',');
            }
            let _ = write!(s, "{p}");
        }
        s
    }
}

/// Signal as reported to SAT>IP clients: strength 0-255, quality 0-15.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SignalLevel {
    pub strength: u32,
    pub quality: u32,
    pub lock: bool,
}

impl SignalLevel {
    /// Placeholder used before a frontend reports (minisatip defaults).
    pub const UNKNOWN: SignalLevel = SignalLevel {
        strength: 255,
        quality: 15,
        lock: true,
    };
}

/// Reference SNR (dB*10) that maps to 100% quality for a modulation.
pub fn snr_reference_db10(tp: &Transponder) -> u32 {
    let sys = tp.sys.unwrap_or(sys::UNDEFINED);
    let m = tp.mtype.unwrap_or(QAM_AUTO);
    let f = tp.fec.unwrap_or(FEC_AUTO);
    match sys {
        sys::DVBC_ANNEX_A | sys::DVBC_ANNEX_B | sys::DVBC_ANNEX_C => match m {
            QAM_256 => 340,
            QAM_64 => 300,
            _ => 360,
        },
        sys::DVBS => match (m, f) {
            (QPSK, 1) => 70,
            (QPSK, 2) => 90,
            (QPSK, 3) => 100,
            (QPSK, 5) => 110,
            (QPSK, 7) => 120,
            _ => 130,
        },
        sys::DVBS2 => match (m, f) {
            (QPSK, 1) => 90,
            (QPSK, 2) => 110,
            (QPSK, 3) => 120,
            (QPSK, 4) => 130,
            (QPSK, 5) => 120,
            (QPSK, 8) => 130,
            (QPSK, 11) => 135,
            (QPSK, _) => 130,
            (PSK_8, 1) => 128,
            (PSK_8, 2) => 145,
            (PSK_8, 3) => 160,
            (PSK_8, 4) => 180,
            (PSK_8, 5) => 175,
            (PSK_8, 8) => 190,
            (PSK_8, 11) => 200,
            (PSK_8, _) => 180,
            _ => 800,
        },
        sys::DVBT => match (m, f) {
            (QPSK, 1) => 41,
            (QPSK, 2) => 61,
            (QPSK, 3) => 72,
            (QPSK, 5) => 85,
            (QPSK, 7) => 92,
            (QPSK, _) => 110,
            (QAM_16, 1) => 98,
            (QAM_16, 2) => 121,
            (QAM_16, 3) => 134,
            (QAM_16, 5) => 148,
            (QAM_16, 7) => 157,
            (QAM_16, _) => 180,
            (QAM_64, 1) => 140,
            (QAM_64, 2) => 199,
            (QAM_64, 3) => 249,
            (QAM_64, 5) => 213,
            (QAM_64, 7) => 220,
            (QAM_64, _) => 250,
            _ => 800,
        },
        sys::DVBT2 => match (m, f) {
            (QPSK, 1) => 28,
            (QPSK, 10) => 47,
            (QPSK, 2) => 59,
            (QPSK, 3) => 76,
            (QPSK, 4) => 89,
            (QPSK, 5) => 98,
            (QPSK, _) => 110,
            (QAM_16, 1) => 81,
            (QAM_16, 10) => 101,
            (QAM_16, 2) => 115,
            (QAM_16, 3) => 133,
            (QAM_16, 4) => 147,
            (QAM_16, 5) => 156,
            (QAM_16, _) => 180,
            (QAM_64, 1) => 126,
            (QAM_64, 10) => 147,
            (QAM_64, 2) => 162,
            (QAM_64, 3) => 182,
            (QAM_64, 4) => 197,
            (QAM_64, 5) => 207,
            (QAM_64, _) => 230,
            (QAM_256, 1) => 165,
            (QAM_256, 10) => 190,
            (QAM_256, 2) => 206,
            (QAM_256, 3) => 229,
            (QAM_256, 4) => 246,
            (QAM_256, 5) => 256,
            (QAM_256, _) => 280,
            _ => 800,
        },
        _ => 800,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tp(q: &str) -> Transponder {
        let mut t = Transponder::default();
        t.apply_query(q);
        t
    }

    #[test]
    fn parse_dvbs2() {
        let t = tp("/?src=1&freq=11494&pol=h&ro=0.35&msys=dvbs2&mtype=8psk&plts=off&sr=22000&fec=23&pids=0,17,18");
        assert_eq!(t.sys, Some(sys::DVBS2));
        assert_eq!(t.freq, Some(11_494_000));
        assert_eq!(t.pol, Some(2));
        assert_eq!(t.ro, Some(0));
        assert_eq!(t.mtype, Some(PSK_8));
        assert_eq!(t.plts, Some(1));
        assert_eq!(t.sr, Some(22_000_000));
        assert_eq!(t.fec, Some(2));
        assert_eq!(t.diseqc, Some(1));
        assert_eq!(t.pids.iter().copied().collect::<Vec<_>>(), vec![0, 17, 18]);
    }

    #[test]
    fn defaults_and_pid_edits() {
        let mut t = tp("?freq=12188&msys=dvbs&sr=27500&pol=h&pids=0");
        assert_eq!(t.mtype, Some(QPSK));
        t.apply_query("?addpids=100,101");
        assert_eq!(t.pids_string(), "0,100,101");
        assert_eq!(t.freq, Some(12_188_000));
        t.apply_query("?delpids=0");
        assert_eq!(t.pids_string(), "100,101");
        t.apply_query("?pids=all");
        assert!(t.wants_all_pids());
        assert_eq!(t.pids_string(), "all");
        t.apply_query("?freq=11000&msys=dvbs2&pol=v");
        assert_eq!(t.pids_string(), "none");
        assert_eq!(t.sr, None);
    }

    #[test]
    fn parse_dvbt_bandwidth() {
        let t = tp("?freq=506&bw=8&msys=dvbt2&plp=1&pids=0");
        assert_eq!(t.bw, Some(8_000_000));
        assert_eq!(t.plp_isi, Some(1));
        let t = tp("?freq=506&bw=1.712&msys=dvbt2");
        assert_eq!(t.bw, Some(1_712_000));
    }

    #[test]
    fn describe_strings() {
        let t = tp("?src=1&freq=11494&pol=h&ro=0.35&msys=dvbs2&mtype=8psk&plts=off&sr=22000&fec=23&pids=0,17");
        let sig = SignalLevel {
            strength: 200,
            quality: 12,
            lock: true,
        };
        assert_eq!(
            t.describe(1, sig, &t.pids_string()),
            "ver=1.0;src=1;tuner=1,200,1,12,11494,h,dvbs2,8psk,off,0.35,22000,23;pids=0,17"
        );
        let t = tp("?freq=506&bw=8&msys=dvbt&pids=0");
        assert_eq!(
            t.describe(2, sig, "0"),
            "ver=1.1;tuner=2,200,1,12,506.00,8,dvbt,,,,,,0,0;pids=0"
        );
        let t = tp("?freq=346&sr=6900&msys=dvbc&mtype=256qam&pids=all");
        assert_eq!(
            t.describe(3, sig, "all"),
            "ver=1.2;tuner=3,200,1,12,346.00,8,dvbc,256qam,6900,0,,,;pids=all"
        );
    }

    #[test]
    fn mux_sharing() {
        let a = tp("?freq=11494&pol=h&msys=dvbs2&sr=22000&pids=0");
        let b = tp("?freq=11494&pol=h&msys=dvbs2&sr=22000&pids=100");
        let c = tp("?freq=11494&pol=v&msys=dvbs2&sr=22000&pids=0");
        assert!(a.same_mux(&b));
        assert!(!a.same_mux(&c));
    }

    #[test]
    fn pls_gold() {
        assert_eq!(pls_root_to_gold(1), 0);
        assert_eq!(pls_root_to_gold(0), 0x3ffff);
    }

    #[test]
    fn enum_maps() {
        assert_eq!(FEC.lookup("910"), Some(11));
        assert_eq!(FEC.name(FEC_AUTO), "");
        assert_eq!(DELSYS.lookup("DVBS2"), Some(sys::DVBS2));
        assert_eq!(MODULATION.lookup(""), None);
    }
}
