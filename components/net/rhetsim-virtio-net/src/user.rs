//! User-mode networking backed by libslirp.
//!
//! The guest sees an isolated 10.0.2.0/24 network, following QEMU's
//! user-mode conventions: DHCP leases 10.0.2.15, the gateway and host alias
//! is 10.0.2.2, and DNS queries to 10.0.2.3 are proxied to the host resolver.
//! TCP connections to 10.0.2.2 reach the host's 127.0.0.1; other destinations
//! are NATed by libslirp.
//!
//! libslirp is not thread safe, so a dedicated worker thread owns the
//! `Slirp` instance. Guest frames arrive over a channel, which the worker
//! feeds to `slirp_input`; the worker also runs libslirp's poll loop and
//! delivers frames from `send_packet` to the virtio-net RX queue. A pipe
//! wakes the poll loop when the guest transmits or the backend is dropped.

use super::{NetBackend, RxKicker};
use libslirp_sys as slirp;
use rhetsim_core::error::{OmniError, OmniResult};
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::os::unix::io::RawFd;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const MAX_FRAME_LEN: usize = 65535;
const MAX_RX_QUEUE: usize = 1024;
const WAKE_BYTE: u8 = 1;

const VNETWORK: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 0);
const VNETMASK: Ipv4Addr = Ipv4Addr::new(255, 255, 255, 0);
const VHOST: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
const VDHCP_START: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
const VNAMESERVER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 3);

/// User-mode (SLIRP) packet backend.
pub struct UserBackend {
    frames: Sender<Vec<u8>>,
    rx: Arc<Mutex<VecDeque<Vec<u8>>>>,
    running: Arc<AtomicBool>,
    wake: RawFd,
    worker: Option<JoinHandle<()>>,
}

impl UserBackend {
    /// Create a backend and start its libslirp worker thread.
    pub fn new(kicker: Arc<dyn RxKicker>) -> OmniResult<Self> {
        let mut pipe = [0 as RawFd; 2];
        // SAFETY: `pipe` points at two writable descriptors.
        if unsafe { libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
            return Err(OmniError::Internal(format!(
                "user-net wake pipe: {}",
                std::io::Error::last_os_error()
            )));
        }
        let (wake_read, wake_write) = (pipe[0], pipe[1]);
        let rx = Arc::new(Mutex::new(VecDeque::new()));
        let callbacks = Box::new(Callbacks {
            rx: Arc::clone(&rx),
            kicker,
            timers: Mutex::new(Vec::new()),
            clock: Instant::now(),
        });
        let callback_table = Box::new(callback_table());
        let config = config();
        // SAFETY: the config, callback table and callback context stay alive
        // for the whole libslirp lifetime; the boxes are moved into the worker.
        let slirp = SlirpHandle(unsafe {
            slirp::slirp_new(
                &config,
                callback_table.as_ref(),
                callbacks.as_ref() as *const Callbacks as *mut c_void,
            )
        });
        if slirp.0.is_null() {
            // SAFETY: both descriptors were created above and are not used.
            unsafe {
                libc::close(wake_read);
                libc::close(wake_write);
            }
            return Err(OmniError::Internal("libslirp: slirp_new failed".into()));
        }
        let (frames, incoming) = mpsc::channel();
        let running = Arc::new(AtomicBool::new(true));
        let worker = {
            let running = Arc::clone(&running);
            thread::spawn(move || {
                worker_loop(
                    slirp,
                    callback_table,
                    callbacks,
                    incoming,
                    wake_read,
                    running,
                )
            })
        };
        Ok(Self {
            frames,
            rx,
            running,
            wake: wake_write,
            worker: Some(worker),
        })
    }
}

impl NetBackend for UserBackend {
    fn transmit(&mut self, frame: &[u8]) {
        if frame.is_empty() || frame.len() > MAX_FRAME_LEN {
            return;
        }
        if self.frames.send(frame.to_vec()).is_err() {
            return;
        }
        wake(self.wake);
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.rx.lock().ok()?.pop_front()
    }
}

impl Drop for UserBackend {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        wake(self.wake);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // SAFETY: the worker no longer uses the write end.
        unsafe { libc::close(self.wake) };
        if let Ok(mut rx) = self.rx.lock() {
            rx.clear();
        }
    }
}

/// The libslirp handle, moved to the worker thread before first use.
struct SlirpHandle(*mut slirp::Slirp);

// SAFETY: the handle is created on the caller thread, moved into the worker
// before any libslirp call, and only dereferenced by that worker.
unsafe impl Send for SlirpHandle {}

/// State shared with libslirp callbacks.
struct Callbacks {
    rx: Arc<Mutex<VecDeque<Vec<u8>>>>,
    kicker: Arc<dyn RxKicker>,
    timers: Mutex<Vec<usize>>,
    clock: Instant,
}

struct Timer {
    callback: slirp::SlirpTimerCb,
    opaque: *mut c_void,
    expire_ms: AtomicI64,
}

fn config() -> slirp::SlirpConfig {
    let zero6 = slirp::in6_addr { s6_addr: [0; 16] };
    slirp::SlirpConfig {
        version: 1,
        restricted: 0,
        in_enabled: true,
        vnetwork: VNETWORK.into(),
        vnetmask: VNETMASK.into(),
        vhost: VHOST.into(),
        in6_enabled: false,
        vprefix_addr6: zero6,
        vprefix_len: 64,
        vhost6: zero6,
        vhostname: c"rhetsim".as_ptr(),
        tftp_server_name: std::ptr::null(),
        tftp_path: std::ptr::null(),
        bootfile: std::ptr::null(),
        vdhcp_start: VDHCP_START.into(),
        vnameserver: VNAMESERVER.into(),
        vnameserver6: zero6,
        vdnssearch: std::ptr::null_mut(),
        vdomainname: std::ptr::null(),
        if_mtu: 0,
        if_mru: 0,
        disable_host_loopback: false,
        enable_emu: false,
        outbound_addr: std::ptr::null(),
        outbound_addr6: std::ptr::null(),
        disable_dns: false,
        disable_dhcp: false,
    }
}

fn callback_table() -> slirp::SlirpCb {
    slirp::SlirpCb {
        send_packet: Some(send_packet),
        guest_error: Some(guest_error),
        clock_get_ns: Some(clock_get_ns),
        timer_new: Some(timer_new),
        timer_free: Some(timer_free),
        timer_mod: Some(timer_mod),
        register_poll_fd: Some(register_poll_fd),
        unregister_poll_fd: Some(unregister_poll_fd),
        notify: Some(notify),
    }
}

// The box is intentional: libslirp keeps a pointer to the table.
#[allow(clippy::boxed_local)]
fn worker_loop(
    slirp: SlirpHandle,
    _callback_table: Box<slirp::SlirpCb>,
    callbacks: Box<Callbacks>,
    incoming: Receiver<Vec<u8>>,
    wake_read: RawFd,
    running: Arc<AtomicBool>,
) {
    let slirp = slirp.0;
    let mut polls = PollState { fds: Vec::new() };
    while running.load(Ordering::Relaxed) {
        while let Ok(frame) = incoming.try_recv() {
            // SAFETY: the handle is valid and used only on this thread.
            unsafe { slirp::slirp_input(slirp, frame.as_ptr(), frame.len() as c_int) };
        }
        if !running.load(Ordering::Relaxed) {
            break;
        }
        let mut timeout = u32::MAX;
        polls.fds.clear();
        // SAFETY: the callbacks are synchronous and `polls` outlives them.
        unsafe {
            slirp::slirp_pollfds_fill(
                slirp,
                &mut timeout,
                Some(add_poll),
                &mut polls as *mut PollState as *mut c_void,
            )
        };
        let wake_index = polls.fds.len();
        polls.fds.push(libc::pollfd {
            fd: wake_read,
            events: libc::POLLIN,
            revents: 0,
        });
        let timeout = poll_timeout(timeout, &callbacks);
        // SAFETY: `polls.fds` is a valid array for the duration of the call.
        let count = unsafe {
            libc::poll(
                polls.fds.as_mut_ptr(),
                polls.fds.len() as libc::nfds_t,
                timeout,
            )
        };
        let select_error = if count < 0 {
            std::io::Error::last_os_error().kind() != ErrorKind::Interrupted
        } else {
            false
        };
        // SAFETY: the handle is valid; the callback context is `polls`.
        unsafe {
            slirp::slirp_pollfds_poll(
                slirp,
                c_int::from(select_error),
                Some(get_revents),
                &mut polls as *mut PollState as *mut c_void,
            )
        };
        if polls.fds[wake_index].revents != 0 {
            drain_wake(wake_read);
        }
        fire_timers(&callbacks);
    }
    // SAFETY: this thread owns the handle and no other thread uses it.
    unsafe { slirp::slirp_cleanup(slirp) };
    let timers = callbacks
        .timers
        .lock()
        .map(|mut timers| std::mem::take(&mut *timers))
        .unwrap_or_default();
    for address in timers {
        // SAFETY: every address came from `Box::into_raw` in `timer_new`.
        unsafe { drop(Box::from_raw(address as *mut Timer)) };
    }
    // SAFETY: the worker owns the read end.
    unsafe { libc::close(wake_read) };
}

fn wake(fd: RawFd) {
    // SAFETY: the descriptor is valid until Drop closes it; EAGAIN means a
    // wake byte is already pending.
    unsafe {
        libc::write(fd, (&WAKE_BYTE as *const u8).cast(), 1);
    }
}

fn drain_wake(fd: RawFd) {
    let mut buffer = [0u8; 64];
    loop {
        // SAFETY: the buffer is writable and the fd is the pipe read end.
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if count <= 0 {
            break;
        }
    }
}

struct PollState {
    fds: Vec<libc::pollfd>,
}

unsafe extern "C" fn add_poll(fd: c_int, events: c_int, opaque: *mut c_void) -> c_int {
    if opaque.is_null() {
        return -1;
    }
    // SAFETY: the opaque pointer is the `PollState` passed by worker_loop.
    let state = unsafe { &mut *(opaque as *mut PollState) };
    state.fds.push(libc::pollfd {
        fd,
        events: to_poll_events(events),
        revents: 0,
    });
    (state.fds.len() - 1) as c_int
}

unsafe extern "C" fn get_revents(index: c_int, opaque: *mut c_void) -> c_int {
    if opaque.is_null() || index < 0 {
        return 0;
    }
    // SAFETY: the opaque pointer is the `PollState` passed by worker_loop.
    let state = unsafe { &*(opaque as *const PollState) };
    state
        .fds
        .get(index as usize)
        .map_or(0, |poll| to_slirp_events(poll.revents))
}

fn to_poll_events(events: c_int) -> libc::c_short {
    let mut poll: libc::c_short = 0;
    if events & slirp::SLIRP_POLL_IN != 0 {
        poll |= libc::POLLIN;
    }
    if events & slirp::SLIRP_POLL_OUT != 0 {
        poll |= libc::POLLOUT;
    }
    if events & slirp::SLIRP_POLL_PRI != 0 {
        poll |= libc::POLLPRI;
    }
    poll
}

fn to_slirp_events(revents: libc::c_short) -> c_int {
    let mut events = 0;
    if revents & libc::POLLIN != 0 {
        events |= slirp::SLIRP_POLL_IN;
    }
    if revents & libc::POLLOUT != 0 {
        events |= slirp::SLIRP_POLL_OUT;
    }
    if revents & libc::POLLPRI != 0 {
        events |= slirp::SLIRP_POLL_PRI;
    }
    if revents & (libc::POLLERR | libc::POLLNVAL) != 0 {
        events |= slirp::SLIRP_POLL_ERR;
    }
    if revents & libc::POLLHUP != 0 {
        events |= slirp::SLIRP_POLL_HUP;
    }
    events
}

fn poll_timeout(timeout: u32, callbacks: &Callbacks) -> c_int {
    let mut millis = if timeout == u32::MAX {
        -1
    } else {
        timeout.min(i32::MAX as u32) as c_int
    };
    if let Some(expire) = earliest_timer(callbacks) {
        let now = callbacks.clock.elapsed().as_millis() as i64;
        let delta = expire.saturating_sub(now).max(0).min(i32::MAX as i64) as c_int;
        millis = if millis < 0 { delta } else { millis.min(delta) };
    }
    millis
}

fn earliest_timer(callbacks: &Callbacks) -> Option<i64> {
    let timers = callbacks.timers.lock().ok()?;
    timers
        .iter()
        .filter_map(|&address| {
            // SAFETY: every address in the list is a live `Timer`.
            let timer = unsafe { &*(address as *const Timer) };
            let expire = timer.expire_ms.load(Ordering::Relaxed);
            (expire != i64::MAX).then_some(expire)
        })
        .min()
}

fn fire_timers(callbacks: &Callbacks) {
    let now = callbacks.clock.elapsed().as_millis() as i64;
    let expired: Vec<(slirp::SlirpTimerCb, *mut c_void)> = {
        let Ok(timers) = callbacks.timers.lock() else {
            return;
        };
        timers
            .iter()
            .filter_map(|&address| {
                // SAFETY: every address in the list is a live `Timer`.
                let timer = unsafe { &*(address as *const Timer) };
                if timer.expire_ms.load(Ordering::Relaxed) <= now {
                    timer.expire_ms.store(i64::MAX, Ordering::Relaxed);
                    Some((timer.callback, timer.opaque))
                } else {
                    None
                }
            })
            .collect()
    };
    for (callback, opaque) in expired {
        if let Some(callback) = callback {
            // SAFETY: the callback and its opaque are the values libslirp
            // registered in `timer_new`.
            unsafe { callback(opaque) };
        }
    }
}

unsafe extern "C" fn send_packet(buf: *const c_void, len: usize, opaque: *mut c_void) -> isize {
    if opaque.is_null() || buf.is_null() || len == 0 || len > MAX_FRAME_LEN {
        return -1;
    }
    // SAFETY: libslirp passes a readable buffer of `len` bytes.
    let frame = unsafe { std::slice::from_raw_parts(buf as *const u8, len) };
    // SAFETY: the opaque pointer is the `Callbacks` passed to `slirp_new`.
    let callbacks = unsafe { &*(opaque as *const Callbacks) };
    if let Ok(mut queue) = callbacks.rx.lock() {
        if queue.len() < MAX_RX_QUEUE {
            queue.push_back(frame.to_vec());
            callbacks.kicker.kick();
        }
    }
    len as isize
}

unsafe extern "C" fn guest_error(msg: *const c_char, _opaque: *mut c_void) {
    if msg.is_null() || std::env::var_os("RHETSIM_SLIRP_DEBUG").is_none() {
        return;
    }
    // SAFETY: libslirp passes a NUL-terminated message.
    let message = unsafe { CStr::from_ptr(msg) };
    eprintln!("slirp: {}", message.to_string_lossy());
}

unsafe extern "C" fn clock_get_ns(opaque: *mut c_void) -> i64 {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: the opaque pointer is the `Callbacks` passed to `slirp_new`.
    let callbacks = unsafe { &*(opaque as *const Callbacks) };
    callbacks.clock.elapsed().as_nanos() as i64
}

unsafe extern "C" fn timer_new(
    callback: slirp::SlirpTimerCb,
    callback_opaque: *mut c_void,
    opaque: *mut c_void,
) -> *mut c_void {
    let timer = Box::new(Timer {
        callback,
        opaque: callback_opaque,
        expire_ms: AtomicI64::new(i64::MAX),
    });
    let address = Box::into_raw(timer) as usize;
    if !opaque.is_null() {
        // SAFETY: the opaque pointer is the `Callbacks` passed to `slirp_new`.
        let callbacks = unsafe { &*(opaque as *const Callbacks) };
        if let Ok(mut timers) = callbacks.timers.lock() {
            timers.push(address);
        }
    }
    address as *mut c_void
}

unsafe extern "C" fn timer_free(timer: *mut c_void, opaque: *mut c_void) {
    if timer.is_null() {
        return;
    }
    let address = timer as usize;
    if !opaque.is_null() {
        // SAFETY: the opaque pointer is the `Callbacks` passed to `slirp_new`.
        let callbacks = unsafe { &*(opaque as *const Callbacks) };
        if let Ok(mut timers) = callbacks.timers.lock() {
            if let Some(position) = timers.iter().position(|&entry| entry == address) {
                timers.swap_remove(position);
            }
        }
    }
    // SAFETY: the pointer came from `Box::into_raw` in `timer_new`.
    unsafe { drop(Box::from_raw(timer as *mut Timer)) };
}

unsafe extern "C" fn timer_mod(timer: *mut c_void, expire_time: i64, _opaque: *mut c_void) {
    if timer.is_null() {
        return;
    }
    // SAFETY: libslirp passes a pointer created by `timer_new`.
    let timer = unsafe { &*(timer as *const Timer) };
    timer.expire_ms.store(expire_time, Ordering::Relaxed);
}

unsafe extern "C" fn register_poll_fd(_fd: c_int, _opaque: *mut c_void) {}

unsafe extern "C" fn unregister_poll_fd(_fd: c_int, _opaque: *mut c_void) {}

unsafe extern "C" fn notify(_opaque: *mut c_void) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NullKicker;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    const GUEST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 15);
    const GATEWAY_IP: Ipv4Addr = VHOST;
    const GATEWAY_MAC: [u8; 6] = [0x52, 0x55, 0x0a, 0x00, 0x02, 0x02];
    const BROADCAST_MAC: [u8; 6] = [0xff; 6];

    const PROTO_ICMP: u8 = 1;
    const PROTO_TCP: u8 = 6;
    const PROTO_UDP: u8 = 17;
    const TCP_FIN: u8 = 0x01;
    const TCP_SYN: u8 = 0x02;
    const TCP_ACK: u8 = 0x10;

    fn backend() -> UserBackend {
        UserBackend::new(Arc::new(NullKicker)).unwrap()
    }

    fn wait_for<F: Fn(&[u8]) -> bool>(backend: &mut UserBackend, predicate: F) -> Vec<u8> {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            while let Some(frame) = backend.receive() {
                if predicate(&frame) {
                    return frame;
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!("timed out waiting for a frame");
    }

    fn ethernet(destination: [u8; 6], source: [u8; 6], ethertype: u16, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.extend_from_slice(&destination);
        frame.extend_from_slice(&source);
        frame.extend_from_slice(&ethertype.to_be_bytes());
        frame.extend_from_slice(payload);
        frame
    }

    fn checksum(bytes: &[u8]) -> u16 {
        let mut sum = 0u32;
        let (chunks, remainder) = bytes.as_chunks::<2>();
        for chunk in chunks {
            sum += u32::from(u16::from_be_bytes(*chunk));
        }
        if let [last] = remainder {
            sum += u32::from(*last) << 8;
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }

    fn transport_checksum(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8, segment: &[u8]) -> u16 {
        let mut pseudo = Vec::with_capacity(12 + segment.len());
        pseudo.extend_from_slice(&src.octets());
        pseudo.extend_from_slice(&dst.octets());
        pseudo.push(0);
        pseudo.push(protocol);
        pseudo.extend_from_slice(&(segment.len() as u16).to_be_bytes());
        pseudo.extend_from_slice(segment);
        let sum = checksum(&pseudo);
        if sum == 0 {
            0xffff
        } else {
            sum
        }
    }

    fn build_ipv4(src: Ipv4Addr, dst: Ipv4Addr, protocol: u8, payload: &[u8]) -> Vec<u8> {
        let total = 20 + payload.len();
        let mut packet = vec![0u8; total];
        packet[0] = 0x45;
        packet[2..4].copy_from_slice(&(total as u16).to_be_bytes());
        packet[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        packet[8] = 64;
        packet[9] = protocol;
        packet[12..16].copy_from_slice(&src.octets());
        packet[16..20].copy_from_slice(&dst.octets());
        let header_checksum = checksum(&packet[..20]);
        packet[10..12].copy_from_slice(&header_checksum.to_be_bytes());
        packet[20..].copy_from_slice(payload);
        packet
    }

    fn build_udp(
        src: Ipv4Addr,
        dst: Ipv4Addr,
        source_port: u16,
        destination_port: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let length = 8 + payload.len();
        let mut segment = vec![0u8; length];
        segment[0..2].copy_from_slice(&source_port.to_be_bytes());
        segment[2..4].copy_from_slice(&destination_port.to_be_bytes());
        segment[4..6].copy_from_slice(&(length as u16).to_be_bytes());
        segment[8..].copy_from_slice(payload);
        let value = transport_checksum(src, dst, PROTO_UDP, &segment);
        segment[6..8].copy_from_slice(&value.to_be_bytes());
        segment
    }

    #[allow(clippy::too_many_arguments)]
    fn build_tcp(
        src: Ipv4Addr,
        dst: Ipv4Addr,
        source_port: u16,
        destination_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut segment = vec![0u8; 20 + payload.len()];
        segment[0..2].copy_from_slice(&source_port.to_be_bytes());
        segment[2..4].copy_from_slice(&destination_port.to_be_bytes());
        segment[4..8].copy_from_slice(&seq.to_be_bytes());
        segment[8..12].copy_from_slice(&ack.to_be_bytes());
        segment[12] = 5 << 4;
        segment[13] = flags;
        segment[14..16].copy_from_slice(&window.to_be_bytes());
        segment[20..].copy_from_slice(payload);
        let value = transport_checksum(src, dst, PROTO_TCP, &segment);
        segment[16..18].copy_from_slice(&value.to_be_bytes());
        segment
    }

    fn parse_ipv4(packet: &[u8]) -> (Ipv4Addr, Ipv4Addr, u8, &[u8]) {
        assert_eq!(packet[0] >> 4, 4);
        let header_len = usize::from(packet[0] & 0x0f) * 4;
        // The IP total length excludes Ethernet padding, which some slirp
        // builds append to short frames.
        let total_len = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
        let src = Ipv4Addr::new(packet[12], packet[13], packet[14], packet[15]);
        let dst = Ipv4Addr::new(packet[16], packet[17], packet[18], packet[19]);
        let end = total_len.clamp(header_len, packet.len());
        (src, dst, packet[9], &packet[header_len..end])
    }

    struct TcpView<'a> {
        seq: u32,
        ack: u32,
        flags: u8,
        payload: &'a [u8],
    }

    fn parse_tcp(bytes: &[u8]) -> TcpView<'_> {
        let header_len = usize::from(bytes[12] >> 4) * 4;
        TcpView {
            seq: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            ack: u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            flags: bytes[13],
            payload: &bytes[header_len..],
        }
    }

    fn arp_request(sender_mac: [u8; 6], sender_ip: Ipv4Addr, target_ip: Ipv4Addr) -> Vec<u8> {
        let mut arp = vec![0u8; 28];
        arp[0..2].copy_from_slice(&[0, 1]);
        arp[2..4].copy_from_slice(&[0x08, 0x00]);
        arp[4] = 6;
        arp[5] = 4;
        arp[6..8].copy_from_slice(&[0, 1]);
        arp[8..14].copy_from_slice(&sender_mac);
        arp[14..18].copy_from_slice(&sender_ip.octets());
        arp[24..28].copy_from_slice(&target_ip.octets());
        ethernet(BROADCAST_MAC, sender_mac, 0x0806, &arp)
    }

    fn dhcp_discover(xid: u32, client_mac: [u8; 6]) -> Vec<u8> {
        let mut bootp = vec![0u8; 240];
        bootp[0] = 1;
        bootp[1] = 1;
        bootp[2] = 6;
        bootp[4..8].copy_from_slice(&xid.to_be_bytes());
        bootp[10..12].copy_from_slice(&0x8000u16.to_be_bytes());
        bootp[28..34].copy_from_slice(&client_mac);
        bootp[236..240].copy_from_slice(&[0x63, 0x82, 0x53, 0x63]);
        bootp.extend_from_slice(&[53, 1, 1, 255]);
        while bootp.len() < 300 {
            bootp.push(0);
        }
        let datagram = build_udp(Ipv4Addr::UNSPECIFIED, Ipv4Addr::BROADCAST, 68, 67, &bootp);
        let packet = build_ipv4(
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
            PROTO_UDP,
            &datagram,
        );
        ethernet(BROADCAST_MAC, client_mac, 0x0800, &packet)
    }

    fn prime_arp(backend: &mut UserBackend) {
        backend.transmit(&arp_request(GUEST_MAC, GUEST_IP, GATEWAY_IP));
        wait_for(backend, |frame| {
            frame.len() >= 42 && frame[12] == 0x08 && frame[13] == 0x06
        });
    }

    fn guest_tcp(
        source_port: u16,
        destination_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        let segment = build_tcp(
            GUEST_IP,
            GATEWAY_IP,
            source_port,
            destination_port,
            seq,
            ack,
            flags,
            65535,
            payload,
        );
        let packet = build_ipv4(GUEST_IP, GATEWAY_IP, PROTO_TCP, &segment);
        ethernet(GATEWAY_MAC, GUEST_MAC, 0x0800, &packet)
    }

    #[test]
    fn arp_for_the_gateway_is_answered() {
        let mut backend = backend();
        backend.transmit(&arp_request(GUEST_MAC, GUEST_IP, GATEWAY_IP));
        let reply = wait_for(&mut backend, |frame| {
            frame.len() >= 42 && frame[12] == 0x08 && frame[13] == 0x06
        });
        assert_eq!(&reply[0..6], &GUEST_MAC);
        let arp = &reply[14..];
        assert_eq!(&arp[6..8], &[0, 2]);
        assert_eq!(&arp[8..14], &GATEWAY_MAC);
        assert_eq!(&arp[14..18], &GATEWAY_IP.octets());
        assert_eq!(&arp[18..24], &GUEST_MAC);
        assert_eq!(&arp[24..28], &GUEST_IP.octets());
    }

    #[test]
    fn dhcp_discover_gets_an_offer() {
        let mut backend = backend();
        let xid = 0x1234_5678;
        backend.transmit(&dhcp_discover(xid, GUEST_MAC));
        let reply = wait_for(&mut backend, |frame| {
            frame.len() >= 42 && frame[12] == 0x08 && frame[13] == 0x00
        });
        let (_, _, protocol, udp) = parse_ipv4(&reply[14..]);
        assert_eq!(protocol, PROTO_UDP);
        assert_eq!(u16::from_be_bytes([udp[0], udp[1]]), 67);
        assert_eq!(u16::from_be_bytes([udp[2], udp[3]]), 68);
        let bootp = &udp[8..];
        assert_eq!(bootp[0], 2);
        assert_eq!(&bootp[4..8], &xid.to_be_bytes());
        assert_eq!(&bootp[16..20], &GUEST_IP.octets());
        assert_eq!(&bootp[28..34], &GUEST_MAC);
        let mut options = &bootp[240..];
        let mut found = false;
        while options.len() >= 2 && options[0] != 255 {
            let length = usize::from(options[1]);
            if options[0] == 53 && length == 1 && options[2] == 2 {
                found = true;
            }
            options = &options[2 + length..];
        }
        assert!(found, "DHCP offer message type");
    }

    #[test]
    fn icmp_echo_to_the_gateway_is_answered() {
        let mut backend = backend();
        prime_arp(&mut backend);
        let mut echo = vec![8, 0, 0, 0, 0x12, 0x34, 0, 1];
        echo.extend_from_slice(b"ping");
        let sum = checksum(&echo);
        echo[2..4].copy_from_slice(&sum.to_be_bytes());
        let packet = build_ipv4(GUEST_IP, GATEWAY_IP, PROTO_ICMP, &echo);
        backend.transmit(&ethernet(GATEWAY_MAC, GUEST_MAC, 0x0800, &packet));
        let reply = wait_for(&mut backend, |frame| {
            frame.len() > 42 && frame[12] == 0x08 && frame[13] == 0x00 && frame[23] == PROTO_ICMP
        });
        let (src, dst, _, payload) = parse_ipv4(&reply[14..]);
        assert_eq!(src, GATEWAY_IP);
        assert_eq!(dst, GUEST_IP);
        assert_eq!(payload[0], 0);
        // Some slirp builds include the trailing Ethernet padding in the
        // echoed ICMP payload; the identifier, sequence and data must match.
        assert!(payload.len() >= echo.len());
        assert_eq!(&payload[4..echo.len()], &echo[4..]);
    }

    #[test]
    fn ipv4_parser_ignores_ethernet_padding() {
        let mut packet = build_ipv4(GUEST_IP, GATEWAY_IP, PROTO_ICMP, b"ping");
        packet.extend_from_slice(&[0u8; 14]);
        let (_, _, _, payload) = parse_ipv4(&packet);
        assert_eq!(payload, b"ping");
    }

    #[test]
    fn tcp_proxy_connects_and_transfers_data() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::Write;
            stream.write_all(b"hello from host").unwrap();
            stream.shutdown(std::net::Shutdown::Write).unwrap();
            thread::sleep(Duration::from_millis(200));
        });

        let mut backend = backend();
        prime_arp(&mut backend);
        let guest_port = 40000;
        let guest_seq = 1000;
        backend.transmit(&guest_tcp(guest_port, port, guest_seq, 0, TCP_SYN, &[]));
        let synack = wait_for(&mut backend, |frame| {
            if frame.len() < 54 || frame[12] != 0x08 || frame[13] != 0x00 {
                return false;
            }
            let (_, _, protocol, tcp) = parse_ipv4(&frame[14..]);
            protocol == PROTO_TCP
                && parse_tcp(tcp).flags & (TCP_SYN | TCP_ACK) == (TCP_SYN | TCP_ACK)
        });
        let (_, _, _, tcp) = parse_ipv4(&synack[14..]);
        let segment = parse_tcp(tcp);
        assert_eq!(segment.ack, guest_seq + 1);
        let server_seq = segment.seq;
        backend.transmit(&guest_tcp(
            guest_port,
            port,
            guest_seq + 1,
            server_seq + 1,
            TCP_ACK,
            &[],
        ));
        let data = wait_for(&mut backend, |frame| {
            if frame.len() < 54 || frame[12] != 0x08 || frame[13] != 0x00 {
                return false;
            }
            let (_, _, protocol, tcp) = parse_ipv4(&frame[14..]);
            protocol == PROTO_TCP && !parse_tcp(tcp).payload.is_empty()
        });
        let (_, _, _, tcp) = parse_ipv4(&data[14..]);
        let segment = parse_tcp(tcp);
        assert_eq!(segment.payload, b"hello from host");
        assert_eq!(segment.seq, server_seq + 1);
        let data_end = segment.seq.wrapping_add(segment.payload.len() as u32);
        backend.transmit(&guest_tcp(
            guest_port,
            port,
            guest_seq + 1,
            data_end,
            TCP_ACK,
            &[],
        ));
        let fin = wait_for(&mut backend, |frame| {
            if frame.len() < 54 || frame[12] != 0x08 || frame[13] != 0x00 {
                return false;
            }
            let (_, _, protocol, tcp) = parse_ipv4(&frame[14..]);
            protocol == PROTO_TCP && parse_tcp(tcp).flags & TCP_FIN != 0
        });
        let (_, _, _, tcp) = parse_ipv4(&fin[14..]);
        assert_eq!(parse_tcp(tcp).seq, data_end);
        backend.transmit(&guest_tcp(
            guest_port,
            port,
            guest_seq + 1,
            data_end.wrapping_add(1),
            TCP_ACK | TCP_FIN,
            &[],
        ));
        server.join().unwrap();
    }
}
