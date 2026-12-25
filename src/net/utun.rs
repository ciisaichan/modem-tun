//! Cross-platform Layer-3 virtual TUN network interface management:
//! - **macOS**: Native `PF_SYSTEM` `utun` control sockets (`ifconfig` + `route`).
//! - **Linux**: Native `/dev/net/tun` with `IFF_TUN | IFF_NO_PI` (`ip addr` / `ip link` / `ip route`).
//! - **Windows**: Runtime-loaded `wintun.dll` via zero-dependency `kernel32.dll` FFI (`netsh`).

use std::io;
use std::net::Ipv4Addr;

use crate::dsp::framing::{FLAG_IPV4, FLAG_IPV6};

/// Shared noise filter helper dropping non-IPv4, multicast, broadcast, and unrelated traffic
/// so OS background chatter (mDNS, SSDP, IPv6 Router Solicitations) does not saturate dial-up links.
pub fn should_filter_ip_noise(flags: u8, payload: &[u8], expected_peer: Ipv4Addr) -> bool {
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
    dst != expected_peer
}

// ============================================================================
// macOS Implementation (`PF_SYSTEM` `utun`)
// ============================================================================
#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::CStr;
    use std::os::fd::RawFd;
    use std::process::Command;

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
            let fd =
                unsafe { libc::socket(libc::PF_SYSTEM, libc::SOCK_DGRAM, libc::SYSPROTO_CONTROL) };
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

            let c_name = CStr::from_bytes_until_nul(&name_buf).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "Invalid utun interface name")
            })?;
            let name = c_name.to_string_lossy().into_owned();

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
                    format!(
                        "ifconfig failed for {} (run with sudo for TUN routing)",
                        self.name
                    ),
                ));
            }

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
            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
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

        pub fn write_packet(&self, flags: u8, payload: &[u8]) -> io::Result<usize> {
            let proto: u32 = match flags {
                FLAG_IPV4 => libc::AF_INET as u32,
                FLAG_IPV6 => libc::AF_INET6 as u32,
                _ => return Ok(0),
            };
            let mut buf = Vec::with_capacity(4 + payload.len());
            buf.extend_from_slice(&proto.to_be_bytes());
            buf.extend_from_slice(payload);

            let n =
                unsafe { libc::write(self.fd, buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(n as usize)
        }

        pub fn should_filter_noise(flags: u8, payload: &[u8], expected_peer: Ipv4Addr) -> bool {
            should_filter_ip_noise(flags, payload, expected_peer)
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
}

// ============================================================================
// Linux Implementation (`/dev/net/tun` `IFF_TUN | IFF_NO_PI`)
// ============================================================================
#[cfg(target_os = "linux")]
mod platform {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::os::fd::RawFd;
    use std::process::Command;

    const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
    const IFF_TUN: libc::c_short = 0x0001;
    const IFF_NO_PI: libc::c_short = 0x1000;

    #[repr(C)]
    struct IfReq {
        ifr_name: [libc::c_char; 16],
        ifr_flags: libc::c_short,
        _pad: [u8; 22],
    }

    /// Handle to an active Linux `mtunX` interface backed by `/dev/net/tun`.
    pub struct UtunDevice {
        fd: RawFd,
        name: String,
        local_ip: Ipv4Addr,
        peer_ip: Ipv4Addr,
    }

    impl UtunDevice {
        pub fn open(local_ip: Ipv4Addr, peer_ip: Ipv4Addr, mtu: u16) -> io::Result<Self> {
            let path = CString::new("/dev/net/tun").unwrap();
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK) };
            if fd < 0 {
                return Err(io::Error::new(
                    io::Error::last_os_error().kind(),
                    format!(
                        "Failed to open /dev/net/tun: {} (ensure tun kernel module is loaded and run with sudo or CAP_NET_ADMIN)",
                        io::Error::last_os_error()
                    ),
                ));
            }

            let mut ifr = IfReq {
                ifr_name: [0; 16],
                ifr_flags: IFF_TUN | IFF_NO_PI,
                _pad: [0; 22],
            };
            for (dst, &src) in ifr.ifr_name.iter_mut().zip(b"mtun%d\0".iter()) {
                *dst = src as libc::c_char;
            }

            let res = unsafe { libc::ioctl(fd, TUNSETIFF as libc::Ioctl, &mut ifr as *mut IfReq) };
            if res < 0 {
                let err = io::Error::last_os_error();
                unsafe { libc::close(fd) };
                return Err(io::Error::new(
                    err.kind(),
                    format!("TUNSETIFF failed: {} (run with sudo or CAP_NET_ADMIN)", err),
                ));
            }

            let name = unsafe { CStr::from_ptr(ifr.ifr_name.as_ptr()) }
                .to_string_lossy()
                .into_owned();

            let dev = Self {
                fd,
                name,
                local_ip,
                peer_ip,
            };
            dev.configure_network(mtu)?;
            Ok(dev)
        }

        fn run_ip(args: &[&str]) -> io::Result<std::process::ExitStatus> {
            Command::new("ip")
                .args(args)
                .status()
                .or_else(|_| Command::new("/sbin/ip").args(args).status())
                .or_else(|_| Command::new("/usr/sbin/ip").args(args).status())
        }

        fn configure_network(&self, mtu: u16) -> io::Result<()> {
            let local = self.local_ip.to_string();
            let peer = self.peer_ip.to_string();
            let peer_cidr = format!("{}/32", peer);
            let mtu_str = mtu.to_string();

            let s1 = Self::run_ip(&["addr", "replace", &local, "peer", &peer, "dev", &self.name])?;
            if !s1.success() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("`ip addr replace` failed for {} (need sudo/CAP_NET_ADMIN)", self.name),
                ));
            }
            let s2 = Self::run_ip(&["link", "set", "dev", &self.name, "mtu", &mtu_str, "up"])?;
            if !s2.success() {
                return Err(io::Error::other(format!(
                    "`ip link set up` failed for {}",
                    self.name
                )));
            }
            let _ = Self::run_ip(&["route", "replace", &peer_cidr, "dev", &self.name]);
            Ok(())
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        pub fn peer_ip(&self) -> Ipv4Addr {
            self.peer_ip
        }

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
            let n =
                unsafe { libc::read(self.fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock
                    || err.kind() == io::ErrorKind::Interrupted
                {
                    return Ok(None);
                }
                return Err(err);
            }
            let n = n as usize;
            if n < 20 {
                return Ok(None);
            }
            let flags = match buf[0] >> 4 {
                4 => FLAG_IPV4,
                6 => FLAG_IPV6,
                _ => return Ok(None),
            };
            Ok(Some((flags, buf[..n].to_vec())))
        }

        pub fn write_packet(&self, flags: u8, payload: &[u8]) -> io::Result<usize> {
            if flags != FLAG_IPV4 && flags != FLAG_IPV6 {
                return Ok(0);
            }
            let n = unsafe {
                libc::write(
                    self.fd,
                    payload.as_ptr().cast::<libc::c_void>(),
                    payload.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(n as usize)
        }

        pub fn should_filter_noise(flags: u8, payload: &[u8], expected_peer: Ipv4Addr) -> bool {
            should_filter_ip_noise(flags, payload, expected_peer)
        }
    }

    impl Drop for UtunDevice {
        fn drop(&mut self) {
            let peer_cidr = format!("{}/32", self.peer_ip);
            let _ = Self::run_ip(&["route", "del", &peer_cidr, "dev", &self.name]);
            let _ = Self::run_ip(&["link", "set", "dev", &self.name, "down"]);
            unsafe {
                libc::close(self.fd);
            }
        }
    }
}

// ============================================================================
// Windows Implementation (Runtime-loaded `wintun.dll` via zero-dep FFI)
// ============================================================================
#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::ffi::{c_void, CString};
    use std::process::Command;
    use std::ptr;
    use std::sync::atomic::{AtomicU32, Ordering};

    type Handle = *mut c_void;
    type HModule = *mut c_void;

    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const WINTUN_RING_CAPACITY: u32 = 0x0040_0000; // 4 MiB ring

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryW(lp_lib_file_name: *const u16) -> HModule;
        fn GetProcAddress(h_module: HModule, lp_proc_name: *const i8) -> *const c_void;
        fn FreeLibrary(h_lib_module: HModule) -> i32;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: u32) -> u32;
    }

    type FnCreateAdapter = unsafe extern "system" fn(*const u16, *const u16, *const u8) -> Handle;
    type FnCloseAdapter = unsafe extern "system" fn(Handle);
    type FnStartSession = unsafe extern "system" fn(Handle, u32) -> Handle;
    type FnEndSession = unsafe extern "system" fn(Handle);
    type FnGetReadWaitEvent = unsafe extern "system" fn(Handle) -> Handle;
    type FnReceivePacket = unsafe extern "system" fn(Handle, *mut u32) -> *const u8;
    type FnReleaseReceivePacket = unsafe extern "system" fn(Handle, *const u8);
    type FnAllocateSendPacket = unsafe extern "system" fn(Handle, u32) -> *mut u8;
    type FnSendPacket = unsafe extern "system" fn(Handle, *const u8);

    struct WintunApi {
        module: HModule,
        create_adapter: FnCreateAdapter,
        close_adapter: FnCloseAdapter,
        start_session: FnStartSession,
        end_session: FnEndSession,
        get_read_wait_event: FnGetReadWaitEvent,
        receive_packet: FnReceivePacket,
        release_receive_packet: FnReleaseReceivePacket,
        allocate_send_packet: FnAllocateSendPacket,
        send_packet: FnSendPacket,
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe fn load_sym<T>(module: HModule, name: &str) -> io::Result<T> {
        let cname = CString::new(name).unwrap();
        let ptr = GetProcAddress(module, cname.as_ptr());
        if ptr.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Missing symbol '{}' in wintun.dll", name),
            ));
        }
        Ok(std::mem::transmute_copy(&ptr))
    }

    impl WintunApi {
        fn load() -> io::Result<Self> {
            let dll_w = to_wide_nul("wintun.dll");
            let module = unsafe { LoadLibraryW(dll_w.as_ptr()) };
            if module.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "wintun.dll not found (download from https://www.wintun.net/ and place next to modem-tun.exe, then run as Administrator)",
                ));
            }
            unsafe {
                let res = (|| -> io::Result<Self> {
                    Ok(Self {
                        module,
                        create_adapter: load_sym(module, "WintunCreateAdapter")?,
                        close_adapter: load_sym(module, "WintunCloseAdapter")?,
                        start_session: load_sym(module, "WintunStartSession")?,
                        end_session: load_sym(module, "WintunEndSession")?,
                        get_read_wait_event: load_sym(module, "WintunGetReadWaitEvent")?,
                        receive_packet: load_sym(module, "WintunReceivePacket")?,
                        release_receive_packet: load_sym(module, "WintunReleaseReceivePacket")?,
                        allocate_send_packet: load_sym(module, "WintunAllocateSendPacket")?,
                        send_packet: load_sym(module, "WintunSendPacket")?,
                    })
                })();
                if res.is_err() {
                    FreeLibrary(module);
                }
                res
            }
        }
    }

    static NEXT_UNIT: AtomicU32 = AtomicU32::new(0);

    /// Handle to an active Windows Wintun virtual adapter.
    pub struct UtunDevice {
        api: WintunApi,
        adapter: Handle,
        session: Handle,
        read_event: Handle,
        name: String,
        local_ip: Ipv4Addr,
        peer_ip: Ipv4Addr,
    }

    // Wintun sessions support concurrent receive on one thread and send on another.
    unsafe impl Send for UtunDevice {}
    unsafe impl Sync for UtunDevice {}

    impl UtunDevice {
        pub fn open(local_ip: Ipv4Addr, peer_ip: Ipv4Addr, mtu: u16) -> io::Result<Self> {
            let api = WintunApi::load()?;
            let unit = NEXT_UNIT.fetch_add(1, Ordering::Relaxed);
            let name = format!("modem-tun-{}", unit);
            let name_w = to_wide_nul(&name);
            let type_w = to_wide_nul("modem-tun");

            let adapter = unsafe { (api.create_adapter)(name_w.as_ptr(), type_w.as_ptr(), ptr::null()) };
            if adapter.is_null() {
                unsafe { FreeLibrary(api.module) };
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "WintunCreateAdapter failed (run in an Administrator PowerShell/Terminal)",
                ));
            }

            let session = unsafe { (api.start_session)(adapter, WINTUN_RING_CAPACITY) };
            if session.is_null() {
                unsafe {
                    (api.close_adapter)(adapter);
                    FreeLibrary(api.module);
                }
                return Err(io::Error::other("WintunStartSession failed"));
            }
            let read_event = unsafe { (api.get_read_wait_event)(session) };

            let dev = Self {
                api,
                adapter,
                session,
                read_event,
                name,
                local_ip,
                peer_ip,
            };
            dev.configure_network(mtu)?;
            Ok(dev)
        }

        fn configure_network(&self, mtu: u16) -> io::Result<()> {
            let local = self.local_ip.to_string();
            let peer_cidr = format!("{}/32", self.peer_ip);
            let mtu_arg = format!("mtu={}", mtu);

            let s1 = Command::new("netsh")
                .args([
                    "interface",
                    "ip",
                    "set",
                    "address",
                    &format!("name={}", self.name),
                    "static",
                    &local,
                    "255.255.255.0",
                ])
                .status()?;
            if !s1.success() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "netsh failed to assign IP {} to {} (run as Administrator)",
                        local, self.name
                    ),
                ));
            }

            let _ = Command::new("netsh")
                .args([
                    "interface",
                    "ipv4",
                    "set",
                    "subinterface",
                    &self.name,
                    &mtu_arg,
                    "store=active",
                ])
                .status();

            let _ = Command::new("netsh")
                .args([
                    "interface",
                    "ipv4",
                    "add",
                    "route",
                    &peer_cidr,
                    &self.name,
                    "0.0.0.0",
                    "store=active",
                ])
                .status();

            Ok(())
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        pub fn peer_ip(&self) -> Ipv4Addr {
            self.peer_ip
        }

        pub fn read_packet(&self, timeout_ms: i32) -> io::Result<Option<(u8, Vec<u8>)>> {
            let try_recv = || -> Option<Vec<u8>> {
                let mut pkt_size: u32 = 0;
                let ptr = unsafe { (self.api.receive_packet)(self.session, &mut pkt_size) };
                if ptr.is_null() {
                    return None;
                }
                let bytes =
                    unsafe { std::slice::from_raw_parts(ptr, pkt_size as usize).to_vec() };
                unsafe { (self.api.release_receive_packet)(self.session, ptr) };
                Some(bytes)
            };

            let bytes = match try_recv() {
                Some(b) => b,
                None => {
                    let wait = timeout_ms.max(0) as u32;
                    if wait == 0 {
                        return Ok(None);
                    }
                    let rc = unsafe { WaitForSingleObject(self.read_event, wait) };
                    if rc != WAIT_OBJECT_0 {
                        return Ok(None);
                    }
                    match try_recv() {
                        Some(b) => b,
                        None => return Ok(None),
                    }
                }
            };

            if bytes.len() < 20 {
                return Ok(None);
            }
            let flags = match bytes[0] >> 4 {
                4 => FLAG_IPV4,
                6 => FLAG_IPV6,
                _ => return Ok(None),
            };
            Ok(Some((flags, bytes)))
        }

        pub fn write_packet(&self, flags: u8, payload: &[u8]) -> io::Result<usize> {
            if (flags != FLAG_IPV4 && flags != FLAG_IPV6) || payload.is_empty() {
                return Ok(0);
            }
            let ptr = unsafe { (self.api.allocate_send_packet)(self.session, payload.len() as u32) };
            if ptr.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Wintun send ring full",
                ));
            }
            unsafe {
                ptr::copy_nonoverlapping(payload.as_ptr(), ptr, payload.len());
                (self.api.send_packet)(self.session, ptr);
            }
            Ok(payload.len())
        }

        pub fn should_filter_noise(flags: u8, payload: &[u8], expected_peer: Ipv4Addr) -> bool {
            should_filter_ip_noise(flags, payload, expected_peer)
        }
    }

    impl Drop for UtunDevice {
        fn drop(&mut self) {
            unsafe {
                (self.api.end_session)(self.session);
                (self.api.close_adapter)(self.adapter);
                FreeLibrary(self.api.module);
            }
        }
    }
}

pub use platform::UtunDevice;
