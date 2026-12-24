//! Native macOS `utun` virtual network interface management via `PF_SYSTEM` control sockets.

use std::ffi::CStr;
use std::io;
use std::net::Ipv4Addr;
use std::os::fd::RawFd;
use std::process::Command;

use crate::dsp::framing::{FLAG_IPV4, FLAG_IPV6};

const UTUN_CONTROL_NAME: &[u8] = b"com.apple.net.utun_control\0";
const UTUN_OPT_IFNAME: libc::c_int = 2;

/// Handle to an active macOS `utunX` interface.
pub struct UtunDevice {
    fd: RawFd,
    name: String,
    local_ip: Ipv4Addr,
    peer_ip: Ipv4Addr,
}

impl UtunDevice {
    /// Create a new macOS `utun` device, assign point-to-point IPv4 addresses, set MTU, and add route.
    pub fn open(local_ip: Ipv4Addr, peer_ip: Ipv4Addr, mtu: u16) -> io::Result<Self> {
        let fd = unsafe { libc::socket(libc::PF_SYSTEM, libc::SOCK_DGRAM, libc::SYSPROTO_CONTROL) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut info: libc::ctl_info = unsafe { std::mem::zeroed() };
        for (dst, &src) in info.ctl_name.iter_mut().zip(UTUN_CONTROL_NAME.iter()) {
            *dst = src as libc::c_char;
        }

        let res = unsafe { libc::ioctl(fd, libc::CTLIOCGINFO, &mut info) };
        if res < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        let addr = libc::sockaddr_ctl {
            sc_len: std::mem::size_of::<libc::sockaddr_ctl>() as u8,
            sc_family: libc::AF_SYSTEM as u8,
            ss_sysaddr: libc::AF_SYS_CONTROL as u16,
            sc_id: info.ctl_id,
            sc_unit: 0, // Let macOS pick the next free utun unit.
            sc_reserved: [0; 5],
        };

        let res = unsafe {
            libc::connect(
                fd,
                (&addr as *const libc::sockaddr_ctl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_ctl>() as libc::socklen_t,
            )
        };
        if res < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        // Retrieve the assigned kernel interface name (e.g., "utun4").
        let mut name_buf = [0u8; 64];
        let mut name_len = name_buf.len() as libc::socklen_t;
        let res = unsafe {
            libc::getsockopt(
                fd,
                libc::SYSPROTO_CONTROL,
                UTUN_OPT_IFNAME,
                name_buf.as_mut_ptr().cast::<libc::c_void>(),
                &mut name_len,
            )
        };
        if res < 0 {
            let err = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(err);
        }

        let c_name = CStr::from_bytes_until_nul(&name_buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid utun interface name"))?;
        let name = c_name.to_string_lossy().into_owned();

        // Set non-blocking mode so `poll()` can exit cleanly when shutting down.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        }

        let dev = Self {
            fd,
            name,
            local_ip,
            peer_ip,
        };

        dev.configure_network(mtu)?;
        Ok(dev)
    }

    fn configure_network(&self, mtu: u16) -> io::Result<()> {
        let local = self.local_ip.to_string();
        let peer = self.peer_ip.to_string();
        let mtu_str = mtu.to_string();

        let status = Command::new("/sbin/ifconfig")
            .args([&self.name, "inet", &local, &peer, "mtu", &mtu_str, "up"])
            .status()?;
        if !status.success() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("ifconfig failed for {} (are you running with sudo?)", self.name),
            ));
        }

        // Ensure explicit host route to peer IP points out this utun interface.
        let _ = Command::new("/sbin/route")
            .args(["-n", "delete", "-host", &peer])
            .output();
        let route_status = Command::new("/sbin/route")
            .args(["-n", "add", "-host", &peer, "-interface", &self.name])
            .status()?;
        if !route_status.success() {
            return Err(io::Error::other(format!(
                "Failed to add host route {} -> {}",
                peer, self.name
            )));
        }

        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn peer_ip(&self) -> Ipv4Addr {
        self.peer_ip
    }

    /// Poll for an incoming raw IP packet up to `timeout_ms`.
    ///
    /// Returns `Ok(Some((frame_flags, raw_ip_bytes)))`, `Ok(None)` on timeout, or `Err`.
    pub fn read_packet(&self, timeout_ms: i32) -> io::Result<Option<(u8, Vec<u8>)>> {
        let mut pfd = libc::pollfd {
            fd: self.fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(err);
        }
        if ready == 0 {
            return Ok(None);
        }

        let mut buf = [0u8; 2048];
        let n = unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock || err.kind() == io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(err);
        }
        let n = n as usize;
        if n <= 4 {
            return Ok(None);
        }

        let proto = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let flags = match proto as i32 {
            libc::AF_INET => FLAG_IPV4,
            libc::AF_INET6 => FLAG_IPV6,
            _ => return Ok(None),
        };
        Ok(Some((flags, buf[4..n].to_vec())))
    }

    /// Write a raw IP packet back into the macOS kernel through `utun`.
    pub fn write_packet(&self, flags: u8, payload: &[u8]) -> io::Result<usize> {
        let proto: u32 = match flags {
            FLAG_IPV4 => libc::AF_INET as u32,
            FLAG_IPV6 => libc::AF_INET6 as u32,
            _ => return Ok(0),
        };
        let mut buf = Vec::with_capacity(4 + payload.len());
        buf.extend_from_slice(&proto.to_be_bytes());
        buf.extend_from_slice(payload);

        let n = unsafe { libc::write(self.fd, buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(n as usize)
    }

    /// Return `true` if a packet should be filtered out as macOS background noise
    /// (multicast, broadcast, or non-IPv4 neighbor discovery spam).
    pub fn should_filter_noise(flags: u8, payload: &[u8], expected_peer: Ipv4Addr) -> bool {
        if flags != FLAG_IPV4 {
            return true;
        }
        if payload.len() < 20 || (payload[0] >> 4) != 4 {
            return true;
        }
        let dst = Ipv4Addr::new(payload[16], payload[17], payload[18], payload[19]);
        if dst.is_multicast() || dst.is_broadcast() {
            return true;
        }
        // Only forward unicast IPv4 traffic addressed to the configured peer endpoint.
        dst != expected_peer
    }
}

impl Drop for UtunDevice {
    fn drop(&mut self) {
        let peer = self.peer_ip.to_string();
        let _ = Command::new("/sbin/route")
            .args(["-n", "delete", "-host", &peer])
            .output();
        let _ = Command::new("/sbin/ifconfig")
            .args([&self.name, "down"])
            .output();
        unsafe {
            libc::close(self.fd);
        }
    }
}
