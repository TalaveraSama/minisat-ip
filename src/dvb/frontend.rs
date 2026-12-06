//! Linux DVB device access: frontend tuning, LNB/DiSEqC/Unicable control,
//! signal statistics and demux PID filters.

use super::api::*;
use super::{is_cable, is_satellite, sys, Transponder, FEC_AUTO, GUARD_INTERVAL_AUTO};
use super::{INVERSION_AUTO, PILOT_AUTO, QAM_AUTO, ROLLOFF_AUTO, TRANSMISSION_MODE_AUTO};
use crate::sys::{ioctl_ptr, ioctl_val, O_NONBLOCK};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;

pub const MIN_FRQ_DVBT: u32 = 174_000;
pub const MAX_FRQ_DVBT: u32 = 858_000;
pub const MIN_FRQ_DVBC: u32 = 51_000;
pub const MAX_FRQ_DVBC: u32 = 860_000;
pub const MIN_FRQ_DVBS: u32 = 950_000;
pub const MAX_FRQ_DVBS: u32 = 2_150_000;

pub fn dev_path(adapter: u32, kind: &str, index: u32) -> PathBuf {
    PathBuf::from(format!("/dev/dvb/adapter{adapter}/{kind}{index}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchType {
    Diseqc,
    Unicable,
    Jess,
}

/// Per-adapter LNB and switch configuration (minisatip `diseqc` struct).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiseqcConfig {
    pub switch_type: SwitchType,
    pub addr: u8,
    pub committed_no: u32,
    pub uncommitted_no: u32,
    pub fast: bool,
    pub before_cmd: u64,
    pub after_cmd: u64,
    pub after_repeated_cmd: u64,
    pub after_switch: u64,
    pub after_burst: u64,
    pub after_tone: u64,
    /// LNB local oscillators in kHz.
    pub lnb_low: u32,
    pub lnb_high: u32,
    pub lnb_switch: u32,
    pub lnb_circular: u32,
    /// Unicable/JESS user band slot and frequency (MHz).
    pub uslot: u32,
    pub ufreq: u32,
    pub pin: Option<u8>,
    pub only13v: bool,
}

impl Default for DiseqcConfig {
    fn default() -> Self {
        DiseqcConfig {
            switch_type: SwitchType::Diseqc,
            addr: 0x10,
            committed_no: 1,
            uncommitted_no: 0,
            fast: false,
            before_cmd: 15,
            after_cmd: 54,
            after_repeated_cmd: 15,
            after_switch: 15,
            after_burst: 15,
            after_tone: 0,
            lnb_low: 9_750_000,
            lnb_high: 10_600_000,
            lnb_switch: 11_700_000,
            lnb_circular: 10_750_000,
            uslot: 0,
            ufreq: 0,
            pin: None,
            only13v: false,
        }
    }
}

/// Last switch settings sent, to skip redundant DiSEqC sequences.
#[derive(Clone, Copy, Debug)]
pub struct SwitchState {
    pub pol: i32,
    pub hiband: i32,
    pub pos: i32,
    pub tuned_once: bool,
}

impl Default for SwitchState {
    fn default() -> Self {
        SwitchState {
            pol: -1,
            hiband: -1,
            pos: -1,
            tuned_once: false,
        }
    }
}

pub fn lnb_hiband(tp: &Transponder, d: &DiseqcConfig) -> bool {
    if tp.pol.unwrap_or(0) > 2 && d.lnb_circular > 0 {
        return false;
    }
    d.lnb_switch > 0 && tp.freq.unwrap_or(0) > d.lnb_switch
}

/// Intermediate frequency (kHz) the tuner must use for a satellite frequency.
pub fn lnb_if_freq(tp: &Transponder, d: &DiseqcConfig) -> i64 {
    let freq = tp.freq.unwrap_or(0) as i64;
    if tp.pol.unwrap_or(0) > 2 && d.lnb_circular > 0 {
        return freq - d.lnb_circular as i64;
    }
    if d.lnb_switch > 0 && freq > d.lnb_switch as i64 {
        return freq - d.lnb_high as i64;
    }
    (freq - d.lnb_low as i64).abs()
}

/// 18V for horizontal/left, 13V for vertical/right (minisatip convention).
pub fn pol_bit(tp: &Transponder) -> bool {
    ((tp.pol.unwrap_or(0) as i32 - 1) & 1) == 1
}

/// DiSEqC 1.0 committed switch command.
pub fn cmd_committed(d: &DiseqcConfig, posc: u32, pol: bool, hiband: bool) -> DiseqcMasterCmd {
    let b3 = 0xf0 | ((posc << 2) & 0x0c) as u8 | hiband as u8 | (if pol { 2 } else { 0 });
    DiseqcMasterCmd {
        msg: [0xe0, d.addr, 0x38, b3, 0, 0],
        msg_len: 4,
    }
}

/// DiSEqC 1.1 uncommitted switch command.
pub fn cmd_uncommitted(d: &DiseqcConfig, posu: u32) -> DiseqcMasterCmd {
    DiseqcMasterCmd {
        msg: [0xe0, d.addr, 0x39, 0xf0 | (posu & 0x0f) as u8, 0, 0],
        msg_len: 4,
    }
}

/// EN50494 (Unicable I) ODU_Channel_change. `if_mhz` is the LNB IF.
pub fn cmd_unicable(
    d: &DiseqcConfig,
    if_mhz: u32,
    pos: u32,
    pol: bool,
    hiband: bool,
) -> DiseqcMasterCmd {
    let t = ((if_mhz + d.ufreq + 2) / 4).saturating_sub(350);
    let b3 = ((t & 0x300) >> 8)
        | (d.uslot << 5)
        | (if pos > 0 { 0x10 } else { 0 })
        | (if hiband { 4 } else { 0 })
        | (if pol { 8 } else { 0 });
    let mut c = DiseqcMasterCmd {
        msg: [0xe0, d.addr, 0x5a, b3 as u8, (t & 0xff) as u8, 0],
        msg_len: 5,
    };
    if let Some(pin) = d.pin {
        c.msg_len = 6;
        c.msg[2] = 0x5c;
        c.msg[5] = pin;
    }
    c
}

/// EN50607 (JESS / Unicable II) channel change.
pub fn cmd_jess(
    d: &DiseqcConfig,
    if_mhz: u32,
    pos: u32,
    pol: bool,
    hiband: bool,
) -> DiseqcMasterCmd {
    let t = if_mhz.saturating_sub(100);
    let mut c = DiseqcMasterCmd {
        msg: [
            0x70,
            ((d.uslot << 3) | ((t >> 8) & 0x07)) as u8,
            (t & 0xff) as u8,
            (((pos & 0x3f) << 2) | (if pol { 2 } else { 0 }) | hiband as u32) as u8,
            0,
            0,
        ],
        msg_len: 4,
    };
    if let Some(pin) = d.pin {
        c.msg_len = 5;
        c.msg[0] = 0x71;
        c.msg[4] = pin;
    }
    c
}

#[derive(Debug)]
pub enum TuneError {
    /// Parameters outside the frontend range (RTSP 403).
    OutOfRange(String),
    /// Kernel refused the request (RTSP 503).
    Io(io::Error),
}

impl std::fmt::Display for TuneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TuneError::OutOfRange(s) => write!(f, "out of range: {s}"),
            TuneError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Raw signal statistics, strength/snr scaled to 0..65535.
#[derive(Clone, Copy, Debug, Default)]
pub struct RawSignal {
    pub status: u32,
    pub strength: u16,
    pub snr: u16,
    pub ber: u32,
    /// SNR in dB*10 when the driver reports decibels.
    pub db10: Option<u32>,
}

/// An opened DVB frontend device.
pub struct Frontend {
    file: File,
    pub adapter: u32,
    pub index: u32,
}

/// Static description of a frontend found during probing.
#[derive(Clone, Debug)]
pub struct ProbedFrontend {
    pub adapter: u32,
    pub frontend: u32,
    pub name: String,
    pub delsys: Vec<u32>,
}

impl Frontend {
    pub fn open(adapter: u32, index: u32, write: bool) -> io::Result<Frontend> {
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .custom_flags(O_NONBLOCK)
            .open(dev_path(adapter, "frontend", index))?;
        Ok(Frontend {
            file,
            adapter,
            index,
        })
    }

    pub fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    pub fn info(&self) -> io::Result<(String, u32, u32)> {
        // SAFETY: plain-integer struct, all-zero is a valid value.
        let mut info: FrontendInfo = unsafe { std::mem::zeroed() };
        ioctl_ptr(self.fd(), FE_GET_INFO, &mut info)?;
        let end = info
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(info.name.len());
        let name = String::from_utf8_lossy(&info.name[..end])
            .trim()
            .to_string();
        Ok((name, info.fe_type, info.caps))
    }

    /// Supported delivery systems (DTV_ENUM_DELSYS, falling back to v3 type).
    pub fn delivery_systems(&self) -> Vec<u32> {
        let mut prop = [DtvProperty::new(DTV_ENUM_DELSYS, 0)];
        let mut props = DtvProperties {
            num: 1,
            props: prop.as_mut_ptr(),
        };
        let mut out: Vec<u32> = Vec::new();
        if ioctl_ptr(self.fd(), FE_GET_PROPERTY, &mut props).is_ok() {
            out = prop[0].buffer().into_iter().map(u32::from).collect();
        }
        out.retain(|&s| s != sys::UNDEFINED);
        if out.is_empty() {
            if let Ok((_, ty, caps)) = self.info() {
                let g2 = caps & FE_CAN_2G_MODULATION != 0;
                match ty {
                    FE_QPSK => {
                        out.push(sys::DVBS);
                        if g2 {
                            out.push(sys::DVBS2);
                        }
                    }
                    FE_QAM => out.push(sys::DVBC_ANNEX_A),
                    FE_OFDM => {
                        out.push(sys::DVBT);
                        if g2 {
                            out.push(sys::DVBT2);
                        }
                    }
                    FE_ATSC => out.push(sys::ATSC),
                    _ => {}
                }
            }
        }
        out
    }

    fn set_tone(&self, on: bool) {
        let v = if on { SEC_TONE_ON } else { SEC_TONE_OFF };
        if let Err(e) = ioctl_val(self.fd(), FE_SET_TONE, v as _) {
            log_warn!("FE_SET_TONE failed: {e}");
        }
    }

    fn set_voltage(&self, v18: bool) {
        let v = if v18 { SEC_VOLTAGE_18 } else { SEC_VOLTAGE_13 };
        if let Err(e) = ioctl_val(self.fd(), FE_SET_VOLTAGE, v as _) {
            log_warn!("FE_SET_VOLTAGE failed: {e}");
        }
    }

    fn send_cmd(&self, times: u32, mut cmd: DiseqcMasterCmd, d: &DiseqcConfig, what: &str) {
        ms(d.before_cmd);
        for i in 0..times {
            if let Err(e) = ioctl_ptr(self.fd(), FE_DISEQC_SEND_MASTER_CMD, &mut cmd) {
                log_warn!("FE_DISEQC_SEND_MASTER_CMD {what} failed: {e}");
            }
            ms(if i > 0 {
                d.after_repeated_cmd
            } else {
                d.after_cmd
            });
        }
    }

    fn send_diseqc(&self, d: &DiseqcConfig, pos: u32, pos_change: bool, pol: bool, hiband: bool) {
        let mut committed = d.committed_no;
        let uncommitted = d.uncommitted_no;
        let uncommitted_first = uncommitted > committed;
        if committed == 0 && uncommitted == 0 {
            committed = 1;
        }
        let (posc, posu) = if uncommitted > 0 && committed > 0 {
            (pos % 4, pos / 4)
        } else {
            (pos, pos)
        };
        log_debug!(
            "diseqc fe{}: pos={pos} (c {posc} u {posu}) pol={} hiband={}",
            self.adapter,
            pol as u8,
            hiband as u8
        );
        self.set_tone(false);
        self.set_voltage(pol);
        if !d.fast || pos_change {
            let cmd = cmd_committed(d, posc, pol, hiband);
            let ucmd = cmd_uncommitted(d, posu);
            if uncommitted_first {
                self.send_cmd(uncommitted, ucmd, d, "uncommitted");
            }
            self.send_cmd(committed, cmd, d, "committed");
            if !uncommitted_first {
                self.send_cmd(uncommitted, ucmd, d, "uncommitted");
            }
            ms(d.after_switch);
            let burst = if pos & 1 == 1 { SEC_MINI_B } else { SEC_MINI_A };
            if let Err(e) = ioctl_val(self.fd(), FE_DISEQC_SEND_BURST, burst as _) {
                log_warn!("FE_DISEQC_SEND_BURST failed: {e}");
            }
        }
        ms(d.after_burst);
        self.set_tone(hiband);
        ms(d.after_tone);
    }

    fn send_single_cable(&self, cmd: DiseqcMasterCmd, d: &DiseqcConfig, st: &SwitchState) {
        if !st.tuned_once {
            self.set_voltage(false);
            self.set_tone(false);
            ms(d.after_tone);
        }
        if !d.only13v {
            self.set_voltage(true);
        }
        self.send_cmd(d.committed_no.max(1), cmd, d, "single-cable");
        self.set_voltage(false);
    }

    /// Configures LNB/switch and returns the frequency (kHz) to tune.
    fn setup_switch(&self, tp: &Transponder, d: &DiseqcConfig, st: &mut SwitchState) -> i64 {
        let pos = tp.diseqc.unwrap_or(1).saturating_sub(1);
        let hiband = lnb_hiband(tp, d);
        let pol = pol_bit(tp);
        let freq = lnb_if_freq(tp, d);
        let result = match d.switch_type {
            SwitchType::Unicable => {
                let cmd = cmd_unicable(d, (freq / 1000).max(0) as u32, pos, pol, hiband);
                self.send_single_cable(cmd, d, st);
                d.ufreq as i64 * 1000
            }
            SwitchType::Jess => {
                let cmd = cmd_jess(d, (freq / 1000).max(0) as u32, pos, pol, hiband);
                self.send_single_cable(cmd, d, st);
                d.ufreq as i64 * 1000
            }
            SwitchType::Diseqc => {
                let changed =
                    st.pol != pol as i32 || st.hiband != hiband as i32 || st.pos != pos as i32;
                if changed || !st.tuned_once {
                    let pos_change = !st.tuned_once || st.pos != pos as i32;
                    self.send_diseqc(d, pos, pos_change, pol, hiband);
                } else {
                    log_debug!("switch unchanged (pos {pos}), skipping DiSEqC");
                }
                freq
            }
        };
        st.pol = pol as i32;
        st.hiband = hiband as i32;
        st.pos = pos as i32;
        st.tuned_once = true;
        result
    }

    /// Tunes the frontend (minisatip `dvb_tune`, DVB API 5.11 path).
    pub fn tune(
        &self,
        tp: &Transponder,
        d: &DiseqcConfig,
        st: &mut SwitchState,
    ) -> Result<(), TuneError> {
        let fd = self.fd();
        let mut clear = [DtvProperty::new(DTV_CLEAR, 0)];
        let mut cp = DtvProperties {
            num: 1,
            props: clear.as_mut_ptr(),
        };
        if let Err(e) = ioctl_ptr(fd, FE_SET_PROPERTY, &mut cp) {
            log_debug!("DTV_CLEAR failed: {e}, continuing");
        }

        let s = tp.sys.unwrap_or(sys::UNDEFINED);
        let f = tp.freq.unwrap_or(0);
        let mut p: Vec<DtvProperty> = Vec::with_capacity(20);
        let mut add = |cmd: u32, v: u32| p.push(DtvProperty::new(cmd, v));
        let range = |lo: u32, hi: u32| {
            if f < lo || f > hi {
                Err(TuneError::OutOfRange(format!(
                    "freq {f} kHz not in {lo}-{hi}"
                )))
            } else {
                Ok(())
            }
        };
        let freq: u32 = if is_satellite(s) {
            let ifreq = self.setup_switch(tp, d, st);
            if ifreq < MIN_FRQ_DVBS as i64 || ifreq > MAX_FRQ_DVBS as i64 {
                return Err(TuneError::OutOfRange(format!(
                    "intermediate frequency {ifreq} kHz not in L-band"
                )));
            }
            add(DTV_SYMBOL_RATE, tp.sr.unwrap_or(0));
            add(DTV_INNER_FEC, tp.fec.unwrap_or(FEC_AUTO));
            add(DTV_PILOT, tp.plts.unwrap_or(PILOT_AUTO));
            add(DTV_ROLLOFF, tp.ro.unwrap_or(ROLLOFF_AUTO));
            if let Some(isi) = tp.plp_isi {
                add(DTV_STREAM_ID, isi);
            }
            if let Some(code) = tp.pls_code {
                add(DTV_SCRAMBLING_SEQUENCE_INDEX, code);
            }
            ifreq as u32
        } else if s == sys::DVBT || s == sys::DVBT2 {
            range(MIN_FRQ_DVBT, MAX_FRQ_DVBT)?;
            add(DTV_BANDWIDTH_HZ, tp.bw.unwrap_or(8_000_000));
            add(DTV_CODE_RATE_HP, tp.fec.unwrap_or(FEC_AUTO));
            add(DTV_CODE_RATE_LP, tp.fec.unwrap_or(FEC_AUTO));
            add(DTV_GUARD_INTERVAL, tp.gi.unwrap_or(GUARD_INTERVAL_AUTO));
            add(
                DTV_TRANSMISSION_MODE,
                tp.tmode.unwrap_or(TRANSMISSION_MODE_AUTO),
            );
            add(DTV_HIERARCHY, HIERARCHY_AUTO);
            if let Some(plp) = tp.plp_isi {
                add(DTV_STREAM_ID, plp & 0xff);
            }
            f * 1000
        } else if is_cable(s) {
            range(MIN_FRQ_DVBC, MAX_FRQ_DVBC)?;
            add(DTV_SYMBOL_RATE, tp.sr.unwrap_or(0));
            if let Some(plp) = tp.plp_isi {
                add(
                    DTV_STREAM_ID,
                    (plp & 0xff) | ((tp.ds.unwrap_or(0) & 0xff) << 8),
                );
            }
            f * 1000
        } else if s == sys::ATSC || s == sys::DVBC_ANNEX_B {
            range(MIN_FRQ_DVBC, MAX_FRQ_DVBC)?;
            f * 1000
        } else if s == sys::ISDBT {
            range(MIN_FRQ_DVBT, MAX_FRQ_DVBT)?;
            add(DTV_BANDWIDTH_HZ, tp.bw.unwrap_or(8_000_000));
            add(DTV_ISDBT_PARTIAL_RECEPTION, 0);
            f * 1000
        } else {
            f
        };
        add(DTV_FREQUENCY, freq);
        add(DTV_INVERSION, tp.inversion.unwrap_or(INVERSION_AUTO));
        add(DTV_MODULATION, tp.mtype.unwrap_or(QAM_AUTO));
        add(DTV_DELIVERY_SYSTEM, s);
        add(DTV_TUNE, 0);

        // Discard stale frontend events (non-blocking fd).
        let mut ev = [0u32; 10];
        for _ in 0..64 {
            if ioctl_ptr(fd, FE_GET_EVENT, ev.as_mut_ptr()).is_err() {
                break;
            }
        }
        log_info!(
            "tuning adapter{}/frontend{}: {} (tuner freq {freq})",
            self.adapter,
            self.index,
            tp.summary()
        );
        let mut props = DtvProperties {
            num: p.len() as u32,
            props: p.as_mut_ptr(),
        };
        if ioctl_ptr(fd, FE_SET_PROPERTY, &mut props).is_err() {
            ioctl_ptr(fd, FE_SET_PROPERTY, &mut props).map_err(TuneError::Io)?;
        }
        Ok(())
    }

    pub fn read_status(&self) -> io::Result<u32> {
        let mut st: u32 = 0;
        ioctl_ptr(self.fd(), FE_READ_STATUS, &mut st)?;
        Ok(st)
    }

    /// Reads signal statistics: DVBv5 stats first, v3 ioctls as fallback.
    pub fn read_signal(&self, snr_ref_db10: u32, prefer_v5: &mut bool) -> io::Result<RawSignal> {
        let status = self.read_status()?;
        let mut out = RawSignal {
            status,
            ..Default::default()
        };
        if *prefer_v5 {
            let mut p = [
                DtvProperty::new(DTV_STAT_SIGNAL_STRENGTH, 0),
                DtvProperty::new(DTV_STAT_CNR, 0),
                DtvProperty::new(DTV_STAT_ERROR_BLOCK_COUNT, 0),
            ];
            let mut props = DtvProperties {
                num: 3,
                props: p.as_mut_ptr(),
            };
            let ok = ioctl_ptr(self.fd(), FE_GET_PROPERTY, &mut props).is_ok()
                && p.iter().any(|x| x.stat_len() > 0);
            if ok {
                let (sc, sv) = p[0].stat(0);
                out.strength = match sc {
                    FE_SCALE_RELATIVE => sv.min(65535) as u16,
                    FE_SCALE_DECIBEL => strength_from_dbm(sv as i64),
                    _ => 0,
                };
                let (cc, cv) = p[1].stat(0);
                match cc {
                    FE_SCALE_RELATIVE => out.snr = cv.min(65535) as u16,
                    FE_SCALE_DECIBEL => {
                        let (snr, db10) = snr_from_db(cv as i64, snr_ref_db10);
                        out.snr = snr;
                        out.db10 = Some(db10);
                    }
                    _ => {}
                }
                out.ber = (p[2].stat(0).1 & 0x7fff) as u32;
                return Ok(out);
            }
            *prefer_v5 = false;
        }
        let mut strength: u16 = 0;
        let mut snr: u16 = 0;
        let mut ber: u32 = 0;
        let _ = ioctl_ptr(self.fd(), FE_READ_SIGNAL_STRENGTH, &mut strength);
        let _ = ioctl_ptr(self.fd(), FE_READ_SNR, &mut snr);
        let _ = ioctl_ptr(self.fd(), FE_READ_BER, &mut ber);
        out.strength = strength;
        out.snr = snr;
        out.ber = ber;
        Ok(out)
    }
}

/// dBm*1000 -> 0..65535 (-100 dBm = 0%, 0 dBm = 100%).
pub fn strength_from_dbm(milli_dbm: i64) -> u16 {
    let v = (milli_dbm + 100_000) as f64 * 65535.0 / 100_000.0;
    v.clamp(0.0, 65535.0) as u16
}

/// dB*1000 -> (0..65535 relative to the modulation reference, dB*10).
pub fn snr_from_db(milli_db: i64, ref_db10: u32) -> (u16, u32) {
    let ref_db = (ref_db10.max(1)) as f64 / 10.0;
    let v = milli_db as f64 * 65535.0 / (1000.0 * ref_db);
    let db10 = (milli_db / 100).clamp(0, 999) as u32;
    (v.clamp(0.0, 65535.0) as u16, db10)
}

/// Enumerates /dev/dvb/adapterN/frontendM devices.
pub fn probe_frontends() -> Vec<ProbedFrontend> {
    let mut out = Vec::new();
    for a in 0..32u32 {
        if !std::path::Path::new(&format!("/dev/dvb/adapter{a}")).exists() {
            continue;
        }
        for f in 0..8u32 {
            let fe = match Frontend::open(a, f, false) {
                Ok(fe) => fe,
                Err(_) => continue,
            };
            let name = fe
                .info()
                .map(|i| i.0)
                .unwrap_or_else(|_| format!("adapter{a}/frontend{f}"));
            let delsys = fe.delivery_systems();
            out.push(ProbedFrontend {
                adapter: a,
                frontend: f,
                name,
                delsys,
            });
        }
    }
    out
}

/// Opens the DVR device for reading the multiplexed transport stream.
pub fn open_dvr(adapter: u32, index: u32, kernel_buffer: usize) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(dev_path(adapter, "dvr", index))?;
    if kernel_buffer > 0 {
        if let Err(e) = ioctl_val(file.as_raw_fd(), DMX_SET_BUFFER_SIZE, kernel_buffer as _) {
            log_warn!("DMX_SET_BUFFER_SIZE({kernel_buffer}) failed: {e}");
        }
    }
    Ok(file)
}

/// A hardware PID filter routed to the DVR device; stopped on drop.
pub struct DemuxFilter {
    file: File,
    pub pid: u16,
}

impl DemuxFilter {
    pub fn open(adapter: u32, index: u32, pid: u16) -> io::Result<DemuxFilter> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(dev_path(adapter, "demux", index))?;
        let mut params = DmxPesFilterParams {
            pid,
            input: DMX_IN_FRONTEND,
            output: DMX_OUT_TS_TAP,
            pes_type: DMX_PES_OTHER,
            flags: DMX_IMMEDIATE_START,
        };
        ioctl_ptr(file.as_raw_fd(), DMX_SET_PES_FILTER, &mut params)?;
        Ok(DemuxFilter { file, pid })
    }
}

impl Drop for DemuxFilter {
    fn drop(&mut self) {
        let _ = ioctl_val(self.file.as_raw_fd(), DMX_STOP, 0);
    }
}

fn ms(v: u64) {
    if v > 0 {
        sleep(Duration::from_millis(v));
    }
}

/// Delivery systems implied by a SAT>IP msys request.
pub fn delsys_compatible(supported: &[u32], requested: u32) -> bool {
    if requested == sys::UNDEFINED {
        return true;
    }
    supported.contains(&requested)
        || (requested == sys::DVBS && supported.contains(&sys::DVBS2))
        || (requested == sys::DVBT && supported.contains(&sys::DVBT2))
        || (requested == sys::DVBC2 && supported.contains(&sys::DVBC_ANNEX_A))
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
    fn universal_lnb() {
        let d = DiseqcConfig::default();
        let lo = tp("?freq=10847&pol=v&msys=dvbs");
        assert!(!lnb_hiband(&lo, &d));
        assert_eq!(lnb_if_freq(&lo, &d), 1_097_000);
        assert!(!pol_bit(&lo));
        let hi = tp("?freq=11778&pol=h&msys=dvbs2");
        assert!(lnb_hiband(&hi, &d));
        assert_eq!(lnb_if_freq(&hi, &d), 1_178_000);
        assert!(pol_bit(&hi));
    }

    #[test]
    fn diseqc_commands() {
        let d = DiseqcConfig::default();
        let c = cmd_committed(&d, 1, true, true);
        assert_eq!(c.msg[..4], [0xe0, 0x10, 0x38, 0xf7]);
        let u = cmd_uncommitted(&d, 2);
        assert_eq!(u.msg[..4], [0xe0, 0x10, 0x39, 0xf2]);
    }

    #[test]
    fn unicable_commands() {
        let d = DiseqcConfig {
            switch_type: SwitchType::Unicable,
            uslot: 1,
            ufreq: 1210,
            ..Default::default()
        };
        // IF 1178 MHz: t = (1178 + 1210 + 2) / 4 - 350 = 247
        let c = cmd_unicable(&d, 1178, 0, true, true);
        assert_eq!(c.msg_len, 5);
        assert_eq!(c.msg[..5], [0xe0, 0x10, 0x5a, 0x20 | 0x0c, 247]);
        let j = cmd_jess(&d, 1178, 0, true, true);
        assert_eq!(j.msg[..4], [0x70, 0x08 | 0x04, (1078 & 0xff) as u8, 0x03]);
    }

    #[test]
    fn signal_scaling() {
        assert_eq!(strength_from_dbm(-100_000), 0);
        assert_eq!(strength_from_dbm(0), 65535);
        let (snr, db10) = snr_from_db(9_000, 90);
        assert_eq!(snr, 65535);
        assert_eq!(db10, 90);
    }

    #[test]
    fn delsys_match() {
        assert!(delsys_compatible(&[sys::DVBS, sys::DVBS2], sys::DVBS));
        assert!(delsys_compatible(&[sys::DVBS2], sys::DVBS));
        assert!(!delsys_compatible(&[sys::DVBT], sys::DVBS2));
    }
}
