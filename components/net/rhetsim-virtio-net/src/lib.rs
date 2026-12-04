//! virtio-net device backend.
//!
//! The device exposes a MAC address, a TX queue and an RX queue. Packets are
//! exchanged with a pluggable [`NetBackend`]:
//!
//! - `null` drops transmitted frames and never produces received ones;
//! - `loopback` feeds transmitted frames back into the RX queue;
//! - `socket-connect:HOST:PORT` / `socket-listen:HOST:PORT` exchange raw
//!   Ethernet frames over TCP, each framed by a 32-bit big-endian length;
//! - `tap[:NAME]` exchanges frames through a Linux TAP device (requires
//!   CAP_NET_ADMIN);
//! - `user` (or `slirp`) is a SLIRP-style user-mode network: DHCP, ARP,
//!   DNS proxy and TCP NAT behind 10.0.2.2/10.0.2.3, with 10.0.2.2 forwarded
//!   to the host loopback.
//!
//! The RX queue is only consumed when a frame is available, so guest buffers
//! stay queued otherwise. Socket/TAP readers call an [`RxKicker`] so a vCPU
//! thread can process the queue and inject the MSI-X interrupt.

use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{
    BackendStats, VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1, VIRTIO_NET_F_MAC,
};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Error as IoError, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::io::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const VIRTQ_DESC_F_WRITE: u16 = 2;
// VIRTIO_F_VERSION_1 always uses the 12-byte mergeable header, even when
// VIRTIO_NET_F_MRG_RXBUF is not negotiated (Linux does the same).
const VIRTIO_NET_HDR_LEN: usize = 12;
const MAX_FRAME_LEN: usize = 65535;
const LOOPBACK_QUEUE_LEN: usize = 256;
const SOCKET_SLEEP: Duration = Duration::from_millis(20);

pub use rhetsim_virtio::{NullKicker, RxKicker};

mod user;
pub use user::UserBackend;

mod timing;
pub use timing::NetTiming;

/// Packet backend for the virtio-net device.
pub trait NetBackend: Send {
    /// Send one Ethernet frame to the backend.
    fn transmit(&mut self, frame: &[u8]);
    /// Fetch one Ethernet frame to deliver to the guest, if any.
    fn receive(&mut self) -> Option<Vec<u8>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetBackendKind {
    Null,
    Loopback,
    SocketConnect(String),
    SocketListen(String),
    Tap(Option<String>),
    User,
}

impl NetBackendKind {
    /// Parse a backend description such as `null`, `loopback`,
    /// `socket-connect:127.0.0.1:4444`, `socket-listen:127.0.0.1:4444` or
    /// `tap:rhet0` (`tap` uses `rhet0`).
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "null" => Some(Self::Null),
            "loopback" => Some(Self::Loopback),
            "user" | "slirp" => Some(Self::User),
            "tap" => Some(Self::Tap(None)),
            _ => {
                if let Some(address) = value.strip_prefix("socket-connect:") {
                    (!address.is_empty()).then(|| Self::SocketConnect(address.to_string()))
                } else if let Some(address) = value.strip_prefix("socket-listen:") {
                    (!address.is_empty()).then(|| Self::SocketListen(address.to_string()))
                } else if let Some(name) = value.strip_prefix("tap:") {
                    (!name.is_empty()).then(|| Self::Tap(Some(name.to_string())))
                } else {
                    None
                }
            }
        }
    }

    pub fn needs_kick(&self) -> bool {
        matches!(
            self,
            Self::SocketConnect(_) | Self::SocketListen(_) | Self::Tap(_) | Self::User
        )
    }

    pub fn build(self, kicker: Arc<dyn RxKicker>) -> OmniResult<Box<dyn NetBackend>> {
        match self {
            Self::Null => Ok(Box::new(NullBackend)),
            Self::Loopback => Ok(Box::new(LoopbackBackend::default())),
            Self::SocketConnect(address) => Ok(Box::new(SocketBackend::connect(&address, kicker)?)),
            Self::SocketListen(address) => Ok(Box::new(SocketBackend::listen(&address, kicker)?)),
            Self::Tap(name) => Ok(Box::new(TapBackend::new(name.as_deref(), kicker)?)),
            Self::User => Ok(Box::new(UserBackend::new(kicker)?)),
        }
    }
}

/// Drops transmitted frames and never produces received ones.
pub struct NullBackend;

impl NetBackend for NullBackend {
    fn transmit(&mut self, _frame: &[u8]) {}
    fn receive(&mut self) -> Option<Vec<u8>> {
        None
    }
}

/// A single-port hub: every transmitted frame becomes an RX packet.
#[derive(Default)]
pub struct LoopbackBackend {
    frames: VecDeque<Vec<u8>>,
}

impl NetBackend for LoopbackBackend {
    fn transmit(&mut self, frame: &[u8]) {
        if frame.len() <= MAX_FRAME_LEN && self.frames.len() < LOOPBACK_QUEUE_LEN {
            self.frames.push_back(frame.to_vec());
        }
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.frames.pop_front()
    }
}

type FrameQueue = Arc<Mutex<VecDeque<Vec<u8>>>>;
type SharedWriter = Arc<Mutex<Option<TcpStream>>>;

struct SocketBackend {
    frames: FrameQueue,
    writer: SharedWriter,
    running: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl SocketBackend {
    fn connect(address: &str, kicker: Arc<dyn RxKicker>) -> OmniResult<Self> {
        let stream = TcpStream::connect(address).map_err(|error| {
            OmniError::Internal(format!("virtio-net socket-connect '{address}': {error}"))
        })?;
        let _ = stream.set_nodelay(true);
        let reader_stream = stream.try_clone().map_err(|error| {
            OmniError::Internal(format!("virtio-net socket-connect '{address}': {error}"))
        })?;
        let frames: FrameQueue = Arc::new(Mutex::new(VecDeque::new()));
        let writer: SharedWriter = Arc::new(Mutex::new(Some(stream)));
        let running = Arc::new(AtomicBool::new(true));
        let thread_frames = Arc::clone(&frames);
        let thread_running = Arc::clone(&running);
        let thread_writer = Arc::clone(&writer);
        let reader = thread::spawn(move || {
            let mut stream = reader_stream;
            while thread_running.load(Ordering::Relaxed) {
                match read_frame(&mut stream) {
                    Ok(Some(frame)) => {
                        push_frame(&thread_frames, frame);
                        kicker.kick();
                    }
                    Ok(None) | Err(_) => break,
                }
            }
            if let Ok(mut writer) = thread_writer.lock() {
                *writer = None;
            }
        });
        Ok(Self {
            frames,
            writer,
            running,
            reader: Some(reader),
        })
    }

    fn listen(address: &str, kicker: Arc<dyn RxKicker>) -> OmniResult<Self> {
        let listener = TcpListener::bind(address).map_err(|error| {
            OmniError::Internal(format!("virtio-net socket-listen '{address}': {error}"))
        })?;
        listener.set_nonblocking(true).map_err(|error| {
            OmniError::Internal(format!("virtio-net socket-listen '{address}': {error}"))
        })?;
        let frames: FrameQueue = Arc::new(Mutex::new(VecDeque::new()));
        let writer: SharedWriter = Arc::new(Mutex::new(None));
        let running = Arc::new(AtomicBool::new(true));
        let thread_frames = Arc::clone(&frames);
        let thread_running = Arc::clone(&running);
        let thread_writer = Arc::clone(&writer);
        let reader = thread::spawn(move || {
            while thread_running.load(Ordering::Relaxed) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(SOCKET_SLEEP);
                        continue;
                    }
                    Err(_) => {
                        thread::sleep(SOCKET_SLEEP);
                        continue;
                    }
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_nodelay(true);
                if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
                    eprintln!("virtio-net socket-listen: accepted connection");
                }
                let Ok(mut reader_stream) = stream.try_clone() else {
                    continue;
                };
                if let Ok(mut writer) = thread_writer.lock() {
                    *writer = Some(stream);
                }
                while thread_running.load(Ordering::Relaxed) {
                    match read_frame(&mut reader_stream) {
                        Ok(Some(frame)) => {
                            if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
                                eprintln!("virtio-net socket-rx: {} bytes", frame.len());
                            }
                            push_frame(&thread_frames, frame);
                            kicker.kick();
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
                if let Ok(mut writer) = thread_writer.lock() {
                    *writer = None;
                }
            }
        });
        Ok(Self {
            frames,
            writer,
            running,
            reader: Some(reader),
        })
    }

    fn transmit_frame(&mut self, frame: &[u8]) {
        let Ok(mut writer) = self.writer.lock() else {
            return;
        };
        let Some(stream) = writer.as_mut() else {
            if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
                eprintln!("virtio-net socket-tx: no writer");
            }
            return;
        };
        let mut packet = Vec::with_capacity(4 + frame.len());
        packet.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        packet.extend_from_slice(frame);
        if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
            eprintln!("virtio-net socket-tx: {} bytes", frame.len());
        }
        if stream.write_all(&packet).is_err() {
            *writer = None;
        }
    }
}

impl NetBackend for SocketBackend {
    fn transmit(&mut self, frame: &[u8]) {
        if frame.len() <= MAX_FRAME_LEN {
            self.transmit_frame(frame);
        }
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.frames.lock().ok()?.pop_front()
    }
}

impl Drop for SocketBackend {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Ok(mut writer) = self.writer.lock() {
            if let Some(stream) = writer.take() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

struct TapBackend {
    file: Arc<File>,
    frames: FrameQueue,
    running: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl TapBackend {
    fn new(name: Option<&str>, kicker: Arc<dyn RxKicker>) -> OmniResult<Self> {
        let name = name.unwrap_or("rhet0");
        if name.is_empty() || name.len() >= libc::IFNAMSIZ {
            return Err(OmniError::InvalidConfig(format!(
                "invalid TAP interface name '{name}'"
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/net/tun")
            .map_err(|error| {
                OmniError::Internal(format!("open /dev/net/tun for TAP '{name}': {error}"))
            })?;
        // SAFETY: `ifr` is zero-initialized and the name is copied into the
        // fixed-size field below.
        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        for (slot, byte) in ifr.ifr_name.iter_mut().zip(name.bytes()) {
            *slot = byte as libc::c_char;
        }
        ifr.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
        // SAFETY: the fd is valid and the ioctl initializes `ifr`.
        let result = unsafe { libc::ioctl(file.as_raw_fd(), libc::TUNSETIFF, &mut ifr) };
        if result < 0 {
            return Err(OmniError::PermissionDenied(format!(
                "TAP '{name}' requires CAP_NET_ADMIN: {}",
                std::io::Error::last_os_error()
            )));
        }
        let file = Arc::new(file);
        let fd = file.as_raw_fd();
        let frames: FrameQueue = Arc::new(Mutex::new(VecDeque::new()));
        let running = Arc::new(AtomicBool::new(true));
        let thread_frames = Arc::clone(&frames);
        let thread_running = Arc::clone(&running);
        let thread_file = Arc::clone(&file);
        let reader = thread::spawn(move || {
            let _keepalive = thread_file;
            let mut pollfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let mut buffer = [0u8; MAX_FRAME_LEN];
            while thread_running.load(Ordering::Relaxed) {
                // SAFETY: pollfd points at one valid descriptor; the 200 ms
                // timeout lets the thread observe shutdown.
                let ready = unsafe { libc::poll(&mut pollfd, 1, 200) };
                if ready <= 0 {
                    continue;
                }
                if pollfd.revents & libc::POLLIN == 0 {
                    continue;
                }
                // SAFETY: the buffer is writable for its full length and the
                // fd is a TAP descriptor owned by this thread.
                let count = unsafe {
                    libc::read(fd, buffer.as_mut_ptr().cast::<libc::c_void>(), buffer.len())
                };
                if count > 0 {
                    push_frame(&thread_frames, buffer[..count as usize].to_vec());
                    kicker.kick();
                }
            }
        });
        Ok(Self {
            file,
            frames,
            running,
            reader: Some(reader),
        })
    }

    fn transmit_frame(&self, frame: &[u8]) -> std::io::Result<()> {
        let mut file = &*self.file;
        file.write_all(frame)
    }
}

impl NetBackend for TapBackend {
    fn transmit(&mut self, frame: &[u8]) {
        if frame.len() <= MAX_FRAME_LEN {
            let _ = self.transmit_frame(frame);
        }
    }

    fn receive(&mut self) -> Option<Vec<u8>> {
        self.frames.lock().ok()?.pop_front()
    }
}

impl Drop for TapBackend {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

fn read_frame(stream: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut length = [0u8; 4];
    match stream.read_exact(&mut length) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_FRAME_LEN {
        return Err(IoError::new(ErrorKind::InvalidData, "invalid frame length"));
    }
    let mut frame = vec![0u8; length];
    stream.read_exact(&mut frame)?;
    Ok(Some(frame))
}

fn push_frame(frames: &FrameQueue, frame: Vec<u8>) {
    if let Ok(mut frames) = frames.lock() {
        frames.push_back(frame);
    }
}

pub struct VirtioNet {
    mac: [u8; 6],
    backend: Box<dyn NetBackend>,
    stats: BackendStats,
}

impl VirtioNet {
    /// Create a NIC whose backend drops all traffic.
    pub fn new(mac: [u8; 6]) -> Self {
        Self {
            mac,
            backend: Box::new(NullBackend),
            stats: BackendStats::default(),
        }
    }

    pub fn with_kind(
        mac: [u8; 6],
        kind: NetBackendKind,
        kicker: Arc<dyn RxKicker>,
    ) -> OmniResult<Self> {
        Ok(Self {
            mac,
            backend: kind.build(kicker)?,
            stats: BackendStats::default(),
        })
    }

    pub fn with_backend(mac: [u8; 6], backend: Box<dyn NetBackend>) -> Self {
        Self {
            mac,
            backend,
            stats: BackendStats::default(),
        }
    }

    /// Data-plane counters since the last device reset.
    pub fn stats(&self) -> BackendStats {
        self.stats
    }

    fn transmit_packet(
        &mut self,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<usize>> {
        let mut packet = Vec::new();
        for desc in chain {
            if desc.flags & VIRTQ_DESC_F_WRITE != 0 {
                continue;
            }
            let bytes = mem.read_guest(desc.addr, desc.len as usize)?;
            packet.extend_from_slice(&bytes);
            if packet.len() > MAX_FRAME_LEN + VIRTIO_NET_HDR_LEN {
                break;
            }
        }
        if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
            eprintln!(
                "virtio-net tx: {} bytes (hdr first={:?})",
                packet.len(),
                &packet[..packet.len().min(16)]
            );
        }
        if packet.len() > VIRTIO_NET_HDR_LEN && packet[1] == 0 {
            let frame = &packet[VIRTIO_NET_HDR_LEN..];
            self.backend.transmit(frame);
            return Ok(Some(frame.len()));
        }
        Ok(None)
    }

    fn receive_packet(
        &mut self,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        let Some(frame) = self.backend.receive() else {
            return Ok(None);
        };
        if std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some() {
            eprintln!("virtio-net rx: {} bytes", frame.len());
        }
        let capacity: usize = chain
            .iter()
            .filter(|desc| desc.flags & VIRTQ_DESC_F_WRITE != 0)
            .map(|desc| desc.len as usize)
            .sum();
        let total = VIRTIO_NET_HDR_LEN + frame.len();
        if capacity < total {
            // Drop the frame; leave the guest buffer available for a later one.
            return Ok(None);
        }
        let mut packet = vec![0u8; VIRTIO_NET_HDR_LEN];
        packet.extend_from_slice(&frame);
        let mut written = 0usize;
        for desc in chain {
            if desc.flags & VIRTQ_DESC_F_WRITE == 0 {
                continue;
            }
            let count = (desc.len as usize).min(packet.len() - written);
            mem.write_guest(desc.addr, &packet[written..written + count])?;
            written += count;
            if written == packet.len() {
                break;
            }
        }
        Ok(Some(written as u32))
    }
}

impl VirtioBackend for VirtioNet {
    fn device_type(&self) -> u16 {
        1
    }

    fn class_code(&self) -> u32 {
        0x0002_0000
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_NET_F_MAC
    }

    fn num_queues(&self) -> u16 {
        2
    }

    fn config_read(&self, offset: u64) -> u8 {
        match offset {
            0..=5 => self.mac[offset as usize],
            6..=7 => u16::to_le_bytes(1)[offset as usize - 6], // link up
            8..=9 => u16::to_le_bytes(1)[offset as usize - 8], // one queue pair
            _ => 0,
        }
    }

    fn rx_queue(&self) -> Option<u16> {
        Some(0)
    }

    fn handle(
        &mut self,
        queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        match queue {
            0 => {
                let written = self.receive_packet(chain, mem)?;
                if let Some(written) = written {
                    self.stats.frames_rx += 1;
                    self.stats.bytes_rx +=
                        u64::from(written.saturating_sub(VIRTIO_NET_HDR_LEN as u32));
                }
                Ok(written)
            }
            1 => {
                if let Some(bytes) = self.transmit_packet(chain, mem)? {
                    self.stats.frames_tx += 1;
                    self.stats.bytes_tx += bytes as u64;
                }
                Ok(Some(0))
            }
            _ => Ok(Some(0)),
        }
    }

    fn reset(&mut self) {
        self.stats = BackendStats::default();
    }

    fn stats(&self) -> Option<BackendStats> {
        Some(self.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct TestMem {
        data: Mutex<Vec<u8>>,
    }

    impl TestMem {
        fn new(size: usize) -> Self {
            Self {
                data: Mutex::new(vec![0; size]),
            }
        }
    }

    impl GuestMem for TestMem {
        fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
            let data = self.data.lock().unwrap();
            let start = addr as usize;
            let end = start
                .checked_add(len)
                .ok_or_else(|| OmniError::InvalidConfig("guest read overflow".into()))?;
            data.get(start..end)
                .map(|slice| slice.to_vec())
                .ok_or(OmniError::AddressNotMapped(addr))
        }

        fn write_guest(&self, addr: u64, bytes: &[u8]) -> OmniResult<()> {
            let mut data = self.data.lock().unwrap();
            let start = addr as usize;
            let end = start
                .checked_add(bytes.len())
                .ok_or_else(|| OmniError::InvalidConfig("guest write overflow".into()))?;
            let slice = data
                .get_mut(start..end)
                .ok_or(OmniError::AddressNotMapped(addr))?;
            slice.copy_from_slice(bytes);
            Ok(())
        }
    }

    fn descriptor(addr: u64, len: u32, writable: bool) -> VirtioDesc {
        VirtioDesc {
            addr,
            len,
            flags: if writable { VIRTQ_DESC_F_WRITE } else { 0 },
        }
    }

    fn null_kicker() -> Arc<dyn RxKicker> {
        Arc::new(NullKicker)
    }

    #[test]
    fn loopback_delivers_tx_frames_to_rx() {
        let mem = TestMem::new(0x4000);
        let frame = b"RHETSIM_VIRTIO_NET_RX_OK";
        let mut packet = vec![0u8; VIRTIO_NET_HDR_LEN];
        packet.extend_from_slice(frame);
        mem.write_guest(0x1000, &packet).unwrap();

        let mut net = VirtioNet::with_kind(
            [0x52, 0x54, 0, 0x12, 0x34, 0x56],
            NetBackendKind::Loopback,
            null_kicker(),
        )
        .unwrap();
        let tx = [descriptor(0x1000, packet.len() as u32, false)];
        assert_eq!(net.handle(1, &tx, &mem).unwrap(), Some(0));

        let rx = [descriptor(0x2000, 2048, true)];
        assert_eq!(
            net.handle(0, &rx, &mem).unwrap(),
            Some((VIRTIO_NET_HDR_LEN + frame.len()) as u32)
        );
        let received = mem
            .read_guest(0x2000, VIRTIO_NET_HDR_LEN + frame.len())
            .unwrap();
        assert_eq!(&received[..VIRTIO_NET_HDR_LEN], &[0u8; VIRTIO_NET_HDR_LEN]);
        assert_eq!(&received[VIRTIO_NET_HDR_LEN..], frame);
        let stats = net.stats();
        assert_eq!(stats.frames_tx, 1);
        assert_eq!(stats.bytes_tx, frame.len() as u64);
        assert_eq!(stats.frames_rx, 1);
        assert_eq!(stats.bytes_rx, frame.len() as u64);
    }

    #[test]
    fn rx_without_a_frame_leaves_the_buffer_available() {
        let mem = TestMem::new(0x4000);
        let mut net = VirtioNet::with_kind(
            [0x52, 0x54, 0, 0x12, 0x34, 0x56],
            NetBackendKind::Null,
            null_kicker(),
        )
        .unwrap();
        let rx = [descriptor(0x2000, 2048, true)];
        assert_eq!(net.handle(0, &rx, &mem).unwrap(), None);
    }

    #[test]
    fn tx_frame_can_span_descriptors() {
        let mem = TestMem::new(0x4000);
        let frame = b"split frame";
        let mut packet = vec![0u8; VIRTIO_NET_HDR_LEN];
        packet.extend_from_slice(frame);
        mem.write_guest(0x1000, &packet[..5]).unwrap();
        mem.write_guest(0x1100, &packet[5..]).unwrap();

        let mut net = VirtioNet::with_kind(
            [0x52, 0x54, 0, 0x12, 0x34, 0x56],
            NetBackendKind::Loopback,
            null_kicker(),
        )
        .unwrap();
        let tx = [
            descriptor(0x1000, 5, false),
            descriptor(0x1100, (packet.len() - 5) as u32, false),
        ];
        assert_eq!(net.handle(1, &tx, &mem).unwrap(), Some(0));

        let rx = [descriptor(0x2000, 8, true), descriptor(0x2100, 2048, true)];
        assert_eq!(
            net.handle(0, &rx, &mem).unwrap(),
            Some((VIRTIO_NET_HDR_LEN + frame.len()) as u32)
        );
        let first = mem.read_guest(0x2000, 8).unwrap();
        assert_eq!(first, [0u8; 8]);
        let second = mem
            .read_guest(0x2100, VIRTIO_NET_HDR_LEN + frame.len() - 8)
            .unwrap();
        assert_eq!(&second[VIRTIO_NET_HDR_LEN - 8..], frame);
    }

    #[test]
    fn parses_backend_descriptions() {
        assert_eq!(NetBackendKind::parse("null"), Some(NetBackendKind::Null));
        assert_eq!(
            NetBackendKind::parse("loopback"),
            Some(NetBackendKind::Loopback)
        );
        assert_eq!(
            NetBackendKind::parse("socket-connect:127.0.0.1:4444"),
            Some(NetBackendKind::SocketConnect("127.0.0.1:4444".into()))
        );
        assert_eq!(
            NetBackendKind::parse("socket-listen:127.0.0.1:4444"),
            Some(NetBackendKind::SocketListen("127.0.0.1:4444".into()))
        );
        assert_eq!(
            NetBackendKind::parse("tap:rhet0"),
            Some(NetBackendKind::Tap(Some("rhet0".into())))
        );
        assert_eq!(
            NetBackendKind::parse("tap"),
            Some(NetBackendKind::Tap(None))
        );
        assert_eq!(NetBackendKind::parse("user"), Some(NetBackendKind::User));
        assert_eq!(NetBackendKind::parse("slirp"), Some(NetBackendKind::User));
        assert_eq!(NetBackendKind::parse("bogus"), None);
    }

    #[test]
    fn socket_connect_exchanges_frames() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let echo = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let frame = read_frame(&mut stream).unwrap().unwrap();
            let mut packet = Vec::new();
            packet.extend_from_slice(&(frame.len() as u32).to_be_bytes());
            packet.extend_from_slice(&frame);
            stream.write_all(&packet).unwrap();
        });

        let mut backend = NetBackendKind::SocketConnect(address)
            .build(Arc::new(NullKicker))
            .unwrap();
        let frame = b"RHETSIM_SOCKET_FRAME";
        backend.transmit(frame);
        let mut received = None;
        for _ in 0..200 {
            if let Some(frame) = backend.receive() {
                received = Some(frame);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(received.as_deref(), Some(frame.as_slice()));
        drop(backend);
        echo.join().unwrap();
    }

    #[test]
    fn exposes_mac_and_one_queue_pair() {
        let net = VirtioNet::new([0x52, 0x54, 0x00, 0x12, 0x34, 0x56]);
        assert_eq!(net.device_type(), 1);
        assert_eq!(net.num_queues(), 2);
        assert_ne!(net.features() & VIRTIO_NET_F_MAC, 0);
        assert_eq!(net.config_read(0), 0x52);
        assert_eq!(net.config_read(9), 0);
    }
}
