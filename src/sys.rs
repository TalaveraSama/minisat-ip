//! Raw Linux FFI: the tiny subset of libc this server needs.
//!
//! Declared by hand so the project has zero external dependencies. Constants
//! that differ between architectures (MIPS boxes are common for Enigma2) are
//! selected with `cfg`.

use std::io;
use std::mem::size_of;
use std::net::{Ipv4Addr, UdpSocket};
use std::os::raw::{c_int, c_short, c_uint, c_ulong, c_void};
use std::os::unix::io::{FromRawFd, RawFd};

#[cfg(target_env = "musl")]
pub type IoctlReq = c_int;
#[cfg(not(target_env = "musl"))]
pub type IoctlReq = c_ulong;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    pub fd: c_int,
    pub events: c_short,
    pub revents: c_short,
}

pub const POLLIN: c_short = 0x1;
pub const POLLPRI: c_short = 0x2;
pub const POLLERR: c_short = 0x8;
pub const POLLHUP: c_short = 0x10;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct IoVec {
    pub base: *mut c_void,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MsgHdr {
    pub name: *mut c_void,
    pub namelen: u32,
    pub iov: *mut IoVec,
    pub iovlen: usize,
    pub control: *mut c_void,
    pub controllen: usize,
    pub flags: c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MMsgHdr {
    pub hdr: MsgHdr,
    pub len: c_uint,
}

#[repr(C)]
pub struct SockAddrIn {
    pub family: u16,
    pub port: u16,
    pub addr: [u8; 4],
    pub zero: [u8; 8],
}

extern "C" {
    pub fn ioctl(fd: c_int, req: IoctlReq, ...) -> c_int;
    pub fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    pub fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    pub fn bind(fd: c_int, addr: *const SockAddrIn, len: u32) -> c_int;
    pub fn setsockopt(fd: c_int, level: c_int, name: c_int, val: *const c_void, len: u32) -> c_int;
    pub fn sendmmsg(fd: c_int, msgs: *mut MMsgHdr, vlen: c_uint, flags: c_int) -> c_int;
    pub fn daemon(nochdir: c_int, noclose: c_int) -> c_int;
    pub fn signal(signum: c_int, handler: usize) -> usize;
}

#[cfg(any(target_arch = "mips", target_arch = "mips64"))]
mod arch {
    pub const SOCK_DGRAM: i32 = 1;
    pub const SOL_SOCKET: i32 = 0xffff;
    pub const SO_REUSEADDR: i32 = 0x0004;
    pub const SO_REUSEPORT: i32 = 0x0200;
    pub const SO_SNDBUF: i32 = 0x1001;
    pub const SO_RCVBUF: i32 = 0x1002;
    pub const O_NONBLOCK: i32 = 0x80;
}

#[cfg(not(any(target_arch = "mips", target_arch = "mips64")))]
mod arch {
    pub const SOCK_DGRAM: i32 = 2;
    pub const SOL_SOCKET: i32 = 1;
    pub const SO_REUSEADDR: i32 = 2;
    pub const SO_REUSEPORT: i32 = 15;
    pub const SO_SNDBUF: i32 = 7;
    pub const SO_RCVBUF: i32 = 8;
    pub const O_NONBLOCK: i32 = 0o4000;
}

pub use arch::*;

pub const AF_INET: c_int = 2;
pub const IPPROTO_IP: c_int = 0;
pub const IP_TOS: c_int = 1;
pub const SIGHUP: c_int = 1;
pub const SIGINT: c_int = 2;
pub const SIGTERM: c_int = 15;

/// `sendmmsg` is skipped where our `msghdr` layout may not match (BE musl64).
pub const HAVE_SENDMMSG: bool = !(cfg!(target_env = "musl")
    && cfg!(target_endian = "big")
    && cfg!(target_pointer_width = "64"));

// ---- ioctl request encoding (asm-generic vs. mips/powerpc/sparc) ----

#[cfg(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "sparc",
    target_arch = "sparc64"
))]
mod ioc {
    pub const NONE: u32 = 1;
    pub const READ: u32 = 2;
    pub const WRITE: u32 = 4;
    pub const SIZEBITS: u32 = 13;
}

#[cfg(not(any(
    target_arch = "mips",
    target_arch = "mips64",
    target_arch = "powerpc",
    target_arch = "powerpc64",
    target_arch = "sparc",
    target_arch = "sparc64"
)))]
mod ioc {
    pub const NONE: u32 = 0;
    pub const READ: u32 = 2;
    pub const WRITE: u32 = 1;
    pub const SIZEBITS: u32 = 14;
}

const DIRSHIFT: u32 = 16 + ioc::SIZEBITS;

pub const fn ioc_encode(dir: u32, ty: u8, nr: u8, size: usize) -> u32 {
    (dir << DIRSHIFT) | ((size as u32) << 16) | ((ty as u32) << 8) | nr as u32
}

pub const fn io(ty: u8, nr: u8) -> u32 {
    ioc_encode(ioc::NONE, ty, nr, 0)
}

pub const fn ior(ty: u8, nr: u8, size: usize) -> u32 {
    ioc_encode(ioc::READ, ty, nr, size)
}

pub const fn iow(ty: u8, nr: u8, size: usize) -> u32 {
    ioc_encode(ioc::WRITE, ty, nr, size)
}

/// ioctl whose argument points to `arg`. `T` must be the `#[repr(C)]`
/// layout the request expects (checked by size asserts in `dvb::api`).
pub fn ioctl_ptr<T>(fd: RawFd, req: u32, arg: &mut T) -> io::Result<c_int> {
    // SAFETY: `arg` is a valid, exclusive reference for the whole call.
    let r = unsafe { ioctl(fd, req as IoctlReq, arg as *mut T) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// ioctl with an integer argument (or none: pass 0).
pub fn ioctl_val(fd: RawFd, req: u32, val: c_ulong) -> io::Result<c_int> {
    // SAFETY: integer-argument ioctls do not dereference memory.
    let r = unsafe { ioctl(fd, req as IoctlReq, val) };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// Polls one descriptor. Returns `revents` (0 on timeout or EINTR).
pub fn poll_one(fd: RawFd, events: c_short, timeout_ms: c_int) -> io::Result<c_short> {
    let mut p = PollFd {
        fd,
        events,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    let r = unsafe { poll(&mut p, 1, timeout_ms) };
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.kind() == io::ErrorKind::Interrupted {
            return Ok(0);
        }
        return Err(e);
    }
    Ok(if r == 0 { 0 } else { p.revents })
}

pub fn set_int_opt(fd: RawFd, level: c_int, name: c_int, val: c_int) -> io::Result<()> {
    // SAFETY: pointer to a live c_int with its exact size.
    let r = unsafe {
        setsockopt(
            fd,
            level,
            name,
            &val as *const c_int as *const c_void,
            size_of::<c_int>() as u32,
        )
    };
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Sets the socket send buffer (best effort).
pub fn set_send_buffer(fd: RawFd, bytes: usize) {
    let _ = set_int_opt(
        fd,
        SOL_SOCKET,
        SO_SNDBUF,
        bytes.min(i32::MAX as usize) as c_int,
    );
}

/// Marks outgoing packets with a DSCP class (EF = 46 for RTP).
pub fn set_dscp(fd: RawFd, dscp: u8) {
    let _ = set_int_opt(fd, IPPROTO_IP, IP_TOS, (dscp as c_int) << 2);
}

/// IPv4 UDP socket bound with SO_REUSEADDR/SO_REUSEPORT (needed for SSDP).
pub fn udp_bind_reuse(addr: Ipv4Addr, port: u16) -> io::Result<UdpSocket> {
    // SAFETY: plain socket(2) call.
    let fd = unsafe { socket(AF_INET, SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh socket we own; UdpSocket closes it on drop.
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    set_int_opt(fd, SOL_SOCKET, SO_REUSEADDR, 1)?;
    let _ = set_int_opt(fd, SOL_SOCKET, SO_REUSEPORT, 1);
    let sa = SockAddrIn {
        family: AF_INET as u16,
        port: port.to_be(),
        addr: addr.octets(),
        zero: [0; 8],
    };
    // SAFETY: valid sockaddr_in of the declared size.
    let r = unsafe { bind(fd, &sa, size_of::<SockAddrIn>() as u32) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sock)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockaddr_layout() {
        assert_eq!(size_of::<SockAddrIn>(), 16);
        assert_eq!(size_of::<PollFd>(), 8);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn ioctl_encoding_matches_kernel_headers() {
        // Values printed by a C program against <linux/dvb/*.h> on x86_64.
        assert_eq!(iow(b'o', 82, 16), 0x4010_6f52);
        assert_eq!(ior(b'o', 83, 16), 0x8010_6f53);
        assert_eq!(io(b'o', 66), 0x0000_6f42);
    }
}
