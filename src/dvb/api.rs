//! Linux DVB v5 kernel ABI (frontend.h / dmx.h), declared by hand.
//!
//! Layouts and ioctl numbers are checked by unit tests against values
//! obtained from the real kernel headers.

use crate::sys::{io, ior, iow};
use std::mem::size_of;

// ---- DTV property commands ----
pub const DTV_TUNE: u32 = 1;
pub const DTV_CLEAR: u32 = 2;
pub const DTV_FREQUENCY: u32 = 3;
pub const DTV_MODULATION: u32 = 4;
pub const DTV_BANDWIDTH_HZ: u32 = 5;
pub const DTV_INVERSION: u32 = 6;
pub const DTV_SYMBOL_RATE: u32 = 8;
pub const DTV_INNER_FEC: u32 = 9;
pub const DTV_PILOT: u32 = 12;
pub const DTV_ROLLOFF: u32 = 13;
pub const DTV_DELIVERY_SYSTEM: u32 = 17;
pub const DTV_ISDBT_PARTIAL_RECEPTION: u32 = 18;
pub const DTV_CODE_RATE_HP: u32 = 36;
pub const DTV_CODE_RATE_LP: u32 = 37;
pub const DTV_GUARD_INTERVAL: u32 = 38;
pub const DTV_TRANSMISSION_MODE: u32 = 39;
pub const DTV_HIERARCHY: u32 = 40;
pub const DTV_STREAM_ID: u32 = 42;
pub const DTV_ENUM_DELSYS: u32 = 44;
pub const DTV_STAT_SIGNAL_STRENGTH: u32 = 62;
pub const DTV_STAT_CNR: u32 = 63;
pub const DTV_STAT_ERROR_BLOCK_COUNT: u32 = 68;
pub const DTV_SCRAMBLING_SEQUENCE_INDEX: u32 = 70;

pub const HIERARCHY_AUTO: u32 = 4;

// ---- fe_status ----
pub const FE_HAS_SIGNAL: u32 = 0x01;
pub const FE_HAS_CARRIER: u32 = 0x02;
pub const FE_HAS_VITERBI: u32 = 0x04;
pub const FE_HAS_SYNC: u32 = 0x08;
pub const FE_HAS_LOCK: u32 = 0x10;

// ---- fe_caps / fe_type (DVB API v3 fallback for delivery systems) ----
pub const FE_CAN_2G_MODULATION: u32 = 0x1000_0000;
pub const FE_QPSK: u32 = 0;
pub const FE_QAM: u32 = 1;
pub const FE_OFDM: u32 = 2;
pub const FE_ATSC: u32 = 3;

// ---- stats scale ----
pub const FE_SCALE_DECIBEL: u8 = 1;
pub const FE_SCALE_RELATIVE: u8 = 2;

// ---- SEC (LNB) control ----
pub const SEC_VOLTAGE_13: u64 = 0;
pub const SEC_VOLTAGE_18: u64 = 1;
pub const SEC_TONE_ON: u64 = 0;
pub const SEC_TONE_OFF: u64 = 1;
pub const SEC_MINI_A: u64 = 0;
pub const SEC_MINI_B: u64 = 1;

// ---- demux ----
pub const DMX_IN_FRONTEND: u32 = 0;
pub const DMX_OUT_TS_TAP: u32 = 2;
pub const DMX_PES_OTHER: u32 = 20;
pub const DMX_IMMEDIATE_START: u32 = 4;

/// Bytes in the `u` union of `struct dtv_property` (56 on 64-bit, 52 on 32-bit).
pub const DTV_U_SIZE: usize = 48 + size_of::<usize>();

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct DtvProperty {
    pub cmd: u32,
    pub reserved: [u32; 3],
    pub u: [u8; DTV_U_SIZE],
    pub result: i32,
}

impl DtvProperty {
    pub fn new(cmd: u32, data: u32) -> Self {
        let mut u = [0u8; DTV_U_SIZE];
        u[..4].copy_from_slice(&data.to_ne_bytes());
        DtvProperty {
            cmd,
            reserved: [0; 3],
            u,
            result: 0,
        }
    }

    pub fn data(&self) -> u32 {
        let u = self.u;
        u32::from_ne_bytes([u[0], u[1], u[2], u[3]])
    }

    /// `u.buffer`: (bytes, len) as filled by DTV_ENUM_DELSYS.
    pub fn buffer(&self) -> Vec<u8> {
        let u = self.u;
        let len = u32::from_ne_bytes([u[32], u[33], u[34], u[35]]).min(32) as usize;
        u[..len].to_vec()
    }

    /// Number of entries in `u.st`.
    pub fn stat_len(&self) -> usize {
        let u = self.u;
        u[0] as usize
    }

    /// `u.st.stat[i]` as (scale, raw 64-bit value).
    pub fn stat(&self, i: usize) -> (u8, u64) {
        let u = self.u;
        let o = 1 + 9 * i;
        let mut v = [0u8; 8];
        v.copy_from_slice(&u[o + 1..o + 9]);
        (u[o], u64::from_ne_bytes(v))
    }
}

#[repr(C)]
pub struct DtvProperties {
    pub num: u32,
    pub props: *mut DtvProperty,
}

#[repr(C)]
pub struct FrontendInfo {
    pub name: [u8; 128],
    pub fe_type: u32,
    pub frequency_min: u32,
    pub frequency_max: u32,
    pub frequency_stepsize: u32,
    pub frequency_tolerance: u32,
    pub symbol_rate_min: u32,
    pub symbol_rate_max: u32,
    pub symbol_rate_tolerance: u32,
    pub notifier_delay: u32,
    pub caps: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct DiseqcMasterCmd {
    pub msg: [u8; 6],
    pub msg_len: u8,
}

#[repr(C)]
pub struct DmxPesFilterParams {
    pub pid: u16,
    pub input: u32,
    pub output: u32,
    pub pes_type: u32,
    pub flags: u32,
}

pub const FE_GET_INFO: u32 = ior(b'o', 61, size_of::<FrontendInfo>());
pub const FE_DISEQC_SEND_MASTER_CMD: u32 = iow(b'o', 63, size_of::<DiseqcMasterCmd>());
pub const FE_DISEQC_SEND_BURST: u32 = io(b'o', 65);
pub const FE_SET_TONE: u32 = io(b'o', 66);
pub const FE_SET_VOLTAGE: u32 = io(b'o', 67);
pub const FE_READ_STATUS: u32 = ior(b'o', 69, 4);
pub const FE_READ_BER: u32 = ior(b'o', 70, 4);
pub const FE_READ_SIGNAL_STRENGTH: u32 = ior(b'o', 71, 2);
pub const FE_READ_SNR: u32 = ior(b'o', 72, 2);
pub const FE_GET_EVENT: u32 = ior(b'o', 78, 40);
pub const FE_SET_PROPERTY: u32 = iow(b'o', 82, size_of::<DtvProperties>());
pub const FE_GET_PROPERTY: u32 = ior(b'o', 83, size_of::<DtvProperties>());

pub const DMX_STOP: u32 = io(b'o', 42);
pub const DMX_SET_PES_FILTER: u32 = iow(b'o', 44, size_of::<DmxPesFilterParams>());
pub const DMX_SET_BUFFER_SIZE: u32 = io(b'o', 45);

const _: () = assert!(size_of::<DtvProperty>() == 20 + DTV_U_SIZE);
const _: () = assert!(size_of::<FrontendInfo>() == 168);
const _: () = assert!(size_of::<DiseqcMasterCmd>() == 7);
const _: () = assert!(size_of::<DmxPesFilterParams>() == 20);

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn ioctls_match_kernel_headers_x86_64() {
        assert_eq!(size_of::<DtvProperty>(), 76);
        assert_eq!(size_of::<DtvProperties>(), 16);
        assert_eq!(FE_SET_PROPERTY, 0x4010_6f52);
        assert_eq!(FE_GET_PROPERTY, 0x8010_6f53);
        assert_eq!(FE_READ_STATUS, 0x8004_6f45);
        assert_eq!(FE_GET_INFO, 0x80a8_6f3d);
        assert_eq!(FE_DISEQC_SEND_MASTER_CMD, 0x4007_6f3f);
        assert_eq!(FE_DISEQC_SEND_BURST, 0x0000_6f41);
        assert_eq!(FE_SET_TONE, 0x0000_6f42);
        assert_eq!(FE_SET_VOLTAGE, 0x0000_6f43);
        assert_eq!(FE_GET_EVENT, 0x8028_6f4e);
        assert_eq!(FE_READ_SIGNAL_STRENGTH, 0x8002_6f47);
        assert_eq!(FE_READ_SNR, 0x8002_6f48);
        assert_eq!(FE_READ_BER, 0x8004_6f46);
        assert_eq!(DMX_SET_PES_FILTER, 0x4014_6f2c);
        assert_eq!(DMX_STOP, 0x0000_6f2a);
        assert_eq!(DMX_SET_BUFFER_SIZE, 0x0000_6f2d);
    }

    #[test]
    fn property_accessors() {
        let p = DtvProperty::new(DTV_FREQUENCY, 11_494_000);
        assert_eq!(p.data(), 11_494_000);
        let mut q = DtvProperty::new(DTV_ENUM_DELSYS, 0);
        q.u[0] = 5;
        q.u[1] = 6;
        q.u[32..36].copy_from_slice(&2u32.to_ne_bytes());
        assert_eq!(q.buffer(), vec![5, 6]);
    }
}
