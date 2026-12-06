//! MPEG transport stream helpers and O(1) PID filtering.

use crate::dvb::PID_ALL;
use std::collections::BTreeSet;

pub const TS_PACKET: usize = 188;
pub const TS_SYNC: u8 = 0x47;

/// PID of a TS packet (13 bits).
#[inline(always)]
pub fn pid_of(pkt: &[u8]) -> u16 {
    (((pkt[1] & 0x1f) as u16) << 8) | pkt[2] as u16
}

/// Offset of the first plausible sync byte (confirmed by the next packet).
pub fn find_sync(buf: &[u8]) -> Option<usize> {
    (0..buf.len()).find(|&i| {
        buf[i] == TS_SYNC && (i + TS_PACKET >= buf.len() || buf[i + TS_PACKET] == TS_SYNC)
    })
}

/// 8192-bit PID bitmap: one bit test per packet instead of list scans.
#[derive(Clone)]
pub struct PidSet {
    bits: [u64; 128],
    all: bool,
    count: usize,
}

impl PidSet {
    pub fn new() -> Self {
        PidSet {
            bits: [0; 128],
            all: false,
            count: 0,
        }
    }

    pub fn from_pids(pids: &BTreeSet<u16>) -> Self {
        let mut s = Self::new();
        for &p in pids {
            s.insert(p);
        }
        s
    }

    pub fn insert(&mut self, pid: u16) {
        if pid >= PID_ALL {
            self.all = true;
            return;
        }
        let (w, b) = ((pid >> 6) as usize, pid & 63);
        if self.bits[w] & (1 << b) == 0 {
            self.bits[w] |= 1 << b;
            self.count += 1;
        }
    }

    #[inline(always)]
    pub fn contains(&self, pid: u16) -> bool {
        self.all || (self.bits[(pid as usize >> 6) & 127] >> (pid & 63)) & 1 == 1
    }

    pub fn is_all(&self) -> bool {
        self.all
    }

    pub fn is_empty(&self) -> bool {
        !self.all && self.count == 0
    }
}

impl Default for PidSet {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
pub mod testutil {
    use super::*;

    /// Builds a TS packet with the given PID and continuity counter.
    pub fn packet(pid: u16, cc: u8) -> [u8; TS_PACKET] {
        let mut p = [0xffu8; TS_PACKET];
        p[0] = TS_SYNC;
        p[1] = ((pid >> 8) as u8) & 0x1f;
        p[2] = pid as u8;
        p[3] = 0x10 | (cc & 0x0f);
        p
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::packet;
    use super::*;

    #[test]
    fn pidset() {
        let mut s = PidSet::new();
        assert!(s.is_empty());
        s.insert(0);
        s.insert(8191);
        s.insert(8191);
        assert!(s.contains(0) && s.contains(8191) && !s.contains(17));
        assert_eq!(s.count, 2);
        s.insert(PID_ALL);
        assert!(s.contains(17) && s.is_all());
    }

    #[test]
    fn sync_and_pid() {
        let mut buf = vec![0u8; 5];
        buf.extend_from_slice(&packet(0x123, 0));
        buf.extend_from_slice(&packet(0x456, 1));
        assert_eq!(find_sync(&buf), Some(5));
        assert_eq!(pid_of(&buf[5..]), 0x123);
        assert_eq!(pid_of(&buf[5 + TS_PACKET..]), 0x456);
    }
}
