//! virtio-console device backend.
//!
//! A single-port console: queue 0 is the receive queue (host to guest) and
//! queue 1 is the transmit queue (guest to host). Transmit buffers are
//! written to the configured host output; host input is queued by
//! [`ConsoleInput`] and delivered to receive buffers when the guest polls.

use rhetsim_core::error::OmniResult;
use rhetsim_core::mem::GuestMem;
use rhetsim_virtio::{RxKicker, VirtioBackend, VirtioDesc, VIRTIO_F_VERSION_1};
use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

pub mod mmio;

pub use mmio::MmioConsole;

const VIRTQ_DESC_F_WRITE: u16 = 2;
const VIRTIO_CONSOLE_F_SIZE: u64 = 1 << 0;
const VIRTIO_CONSOLE_COLS: u16 = 80;
const VIRTIO_CONSOLE_ROWS: u16 = 24;
const RX_QUEUE: u16 = 0;
const TX_QUEUE: u16 = 1;
/// Input is dropped beyond this many queued bytes if the guest never reads.
const INPUT_LIMIT: usize = 64 * 1024;

/// Host input queued for the guest receive queue.
///
/// The queue and its stdin reader can outlive one VM, so a reboot loop can
/// replace the kicker with the new vCPU threads.
pub struct ConsoleInput {
    bytes: Mutex<VecDeque<u8>>,
    kicker: Mutex<Option<Arc<dyn RxKicker>>>,
}

impl ConsoleInput {
    pub fn new() -> Self {
        Self {
            bytes: Mutex::new(VecDeque::new()),
            kicker: Mutex::new(None),
        }
    }

    pub fn with_kicker(kicker: Arc<dyn RxKicker>) -> Self {
        let input = Self::new();
        input.set_kicker(kicker);
        input
    }

    /// Replace the vCPU wake-up callback (for example after a guest reboot).
    pub fn set_kicker(&self, kicker: Arc<dyn RxKicker>) {
        let mut current = self
            .kicker
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *current = Some(kicker);
    }

    /// Queue bytes and wake a vCPU so receive buffers are processed.
    pub fn push(&self, data: &[u8]) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|error| error.into_inner());
        let room = INPUT_LIMIT.saturating_sub(bytes.len());
        bytes.extend(data.iter().take(room).copied());
        drop(bytes);
        let kicker = self
            .kicker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(kicker) = kicker {
            kicker.kick();
        }
    }

    fn take(&self, target: &mut [u8]) -> usize {
        let mut bytes = self.bytes.lock().unwrap_or_else(|error| error.into_inner());
        let count = target.len().min(bytes.len());
        for (destination, byte) in target.iter_mut().zip(bytes.drain(..count)) {
            *destination = byte;
        }
        count
    }
}

impl Default for ConsoleInput {
    fn default() -> Self {
        Self::new()
    }
}

/// Read standard input and feed it to a console receive queue.
pub fn spawn_stdin(input: Arc<ConsoleInput>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buffer = [0u8; 256];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => input.push(&buffer[..count]),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

/// virtio-console (device ID 3, single port, no multiport/control queue).
pub struct VirtioConsole {
    input: Option<Arc<ConsoleInput>>,
    output: Box<dyn Write + Send>,
    _stdin: Option<JoinHandle<()>>,
}

impl VirtioConsole {
    /// Output-only console mirroring guest output to stdout.
    pub fn new() -> Self {
        Self::with_output(Box::new(std::io::stdout()))
    }

    /// Console with host stdin as input; guest output goes to stdout.
    pub fn with_stdin(kicker: Arc<dyn RxKicker>) -> Self {
        let input = Arc::new(ConsoleInput::with_kicker(kicker));
        let stdin = spawn_stdin(Arc::clone(&input));
        let mut console = Self::with_input(input, Box::new(std::io::stdout()));
        console._stdin = Some(stdin);
        console
    }

    /// Console over a caller-owned stdin queue; guest output goes to stdout.
    pub fn with_shared_stdin(input: Arc<ConsoleInput>) -> Self {
        Self::with_input(input, Box::new(std::io::stdout()))
    }

    pub fn with_output(output: Box<dyn Write + Send>) -> Self {
        Self {
            input: None,
            output,
            _stdin: None,
        }
    }

    pub fn with_input(input: Arc<ConsoleInput>, output: Box<dyn Write + Send>) -> Self {
        Self {
            input: Some(input),
            output,
            _stdin: None,
        }
    }

    fn receive(&self, chain: &[VirtioDesc], mem: &dyn GuestMem) -> OmniResult<Option<u32>> {
        let Some(input) = self.input.as_ref() else {
            return Ok(None);
        };
        let mut written = 0u32;
        for desc in chain {
            if desc.flags & VIRTQ_DESC_F_WRITE == 0 {
                continue;
            }
            let mut data = vec![0u8; desc.len as usize];
            let count = input.take(&mut data);
            if count == 0 {
                break;
            }
            mem.write_guest(desc.addr, &data[..count])?;
            written = written.saturating_add(count as u32);
        }
        if written == 0 {
            Ok(None)
        } else {
            Ok(Some(written))
        }
    }
}

impl Default for VirtioConsole {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtioBackend for VirtioConsole {
    fn device_type(&self) -> u16 {
        3
    }

    fn class_code(&self) -> u32 {
        0x07_80_00
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1 | VIRTIO_CONSOLE_F_SIZE
    }

    fn num_queues(&self) -> u16 {
        2
    }

    fn rx_queue(&self) -> Option<u16> {
        Some(RX_QUEUE)
    }

    fn config_read(&self, offset: u64) -> u8 {
        match offset {
            0..=3 => (1u32 >> (offset * 8)) as u8, // max_nr_ports
            4..=5 => (VIRTIO_CONSOLE_COLS >> ((offset - 4) * 8)) as u8,
            6..=7 => (VIRTIO_CONSOLE_ROWS >> ((offset - 6) * 8)) as u8,
            _ => 0,
        }
    }

    fn handle(
        &mut self,
        queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>> {
        match queue {
            RX_QUEUE => self.receive(chain, mem),
            TX_QUEUE => {
                for desc in chain {
                    if desc.flags & VIRTQ_DESC_F_WRITE != 0 {
                        continue;
                    }
                    let data = mem.read_guest(desc.addr, desc.len as usize)?;
                    let _ = self.output.write_all(&data);
                }
                let _ = self.output.flush();
                Ok(Some(0))
            }
            _ => Ok(Some(0)),
        }
    }

    fn reset(&mut self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::error::OmniError;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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

    #[derive(Clone, Default)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct CountingKicker(Arc<AtomicUsize>);

    impl RxKicker for CountingKicker {
        fn kick(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn descriptor(addr: u64, len: u32, writable: bool) -> VirtioDesc {
        VirtioDesc {
            addr,
            len,
            flags: if writable { VIRTQ_DESC_F_WRITE } else { 0 },
        }
    }

    #[test]
    fn config_and_features() {
        let console = VirtioConsole::new();
        assert_eq!(console.device_type(), 3);
        assert_eq!(
            console.features(),
            VIRTIO_F_VERSION_1 | VIRTIO_CONSOLE_F_SIZE
        );
        assert_eq!(console.num_queues(), 2);
        assert_eq!(console.rx_queue(), Some(0));
        assert_eq!(console.config_read(0), 1);
        assert_eq!(console.config_read(1), 0);
        assert_eq!(console.config_read(4), 80);
        assert_eq!(console.config_read(6), 24);
    }

    #[test]
    fn transmit_is_written_to_the_sink() {
        let sink = SharedSink::default();
        let mut console = VirtioConsole::with_output(Box::new(sink.clone()));
        let mem = TestMem::new(0x2000);
        mem.write_guest(0x1000, b"hello").unwrap();
        mem.write_guest(0x1010, b" world").unwrap();
        let chain = [descriptor(0x1000, 5, false), descriptor(0x1010, 6, false)];
        assert_eq!(console.handle(1, &chain, &mem).unwrap(), Some(0));
        assert_eq!(&*sink.0.lock().unwrap(), b"hello world");
    }

    #[test]
    fn receive_queue_without_input_keeps_buffers_queued() {
        let mut console = VirtioConsole::with_output(Box::new(SharedSink::default()));
        let mem = TestMem::new(0x2000);
        let chain = [descriptor(0x1000, 64, true)];
        assert_eq!(console.handle(0, &chain, &mem).unwrap(), None);
        assert_eq!(mem.read_guest(0x1000, 4).unwrap(), vec![0; 4]);
    }

    #[test]
    fn receive_delivers_host_input() {
        let kicks = Arc::new(AtomicUsize::new(0));
        let input = Arc::new(ConsoleInput::with_kicker(Arc::new(CountingKicker(
            Arc::clone(&kicks),
        ))));
        let mut console =
            VirtioConsole::with_input(Arc::clone(&input), Box::new(SharedSink::default()));
        let mem = TestMem::new(0x2000);
        let chain = [descriptor(0x1000, 8, true)];
        input.push(b"hello");
        assert_eq!(kicks.load(Ordering::Relaxed), 1);
        assert_eq!(console.handle(0, &chain, &mem).unwrap(), Some(5));
        assert_eq!(mem.read_guest(0x1000, 5).unwrap(), b"hello".to_vec());
        assert_eq!(console.handle(0, &chain, &mem).unwrap(), None);
    }

    #[test]
    fn receive_spans_descriptors() {
        let input = Arc::new(ConsoleInput::with_kicker(Arc::new(CountingKicker(
            Arc::new(AtomicUsize::new(0)),
        ))));
        let mut console =
            VirtioConsole::with_input(Arc::clone(&input), Box::new(SharedSink::default()));
        let mem = TestMem::new(0x3000);
        input.push(b"abcdefghij");
        let chain = [descriptor(0x1000, 4, true), descriptor(0x1100, 8, true)];
        assert_eq!(console.handle(0, &chain, &mem).unwrap(), Some(10));
        assert_eq!(mem.read_guest(0x1000, 4).unwrap(), b"abcd".to_vec());
        assert_eq!(mem.read_guest(0x1100, 6).unwrap(), b"efghij".to_vec());
    }
}
