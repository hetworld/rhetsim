//! Modern virtio-mmio transport (version 2).
//!
//! A small MMIO window exposes the standard register layout; queues use the
//! split-ring layout and the device reads and writes descriptor rings through
//! [`GuestMem`]. Completions assert a level-triggered interrupt line until the
//! guest acknowledges them through `InterruptACK`.

use crate::pci::VirtioBackend;
use crate::virtqueue;
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::irq::IrqLine;
use rhetsim_core::mem::{GuestMem, MemAccessSize, MemTarget};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

const MAGIC: u32 = 0x7472_6976; // "virt"
const VERSION: u32 = 2;
const VENDOR_ID: u32 = 0;
const CONFIG_SPACE: u64 = 0x100;
const DEFAULT_QUEUE_SIZE: u16 = 128;

/// Standard virtio-mmio window size.
pub const VIRTIO_MMIO_SIZE: u64 = 0x1000;

struct Queue {
    num_max: u16,
    size: u16,
    desc: u64,
    driver: u64,
    device: u64,
    ready: bool,
    last_avail: u16,
}

impl Queue {
    fn new(num_max: u16) -> Self {
        Self {
            num_max,
            size: num_max,
            desc: 0,
            driver: 0,
            device: 0,
            ready: false,
            last_avail: 0,
        }
    }

    fn reset(&mut self) {
        self.size = self.num_max;
        self.desc = 0;
        self.driver = 0;
        self.device = 0;
        self.ready = false;
        self.last_avail = 0;
    }
}

struct State {
    backend: Box<dyn VirtioBackend>,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    status: u8,
    queue_select: u16,
    queues: Vec<Queue>,
    interrupt_status: u32,
    config_generation: u32,
}

pub struct VirtioMmio {
    base: u64,
    size: u64,
    mem: Arc<dyn GuestMem>,
    irq: IrqLine,
    target_id: AtomicU32,
    state: Mutex<State>,
}

impl VirtioMmio {
    pub fn new(
        base: u64,
        size: u64,
        backend: Box<dyn VirtioBackend>,
        mem: Arc<dyn GuestMem>,
        irq: IrqLine,
    ) -> Self {
        let queues = (0..backend.num_queues())
            .map(|_| Queue::new(DEFAULT_QUEUE_SIZE))
            .collect();
        Self {
            base,
            size,
            mem,
            irq,
            target_id: AtomicU32::new(0),
            state: Mutex::new(State {
                backend,
                device_feature_select: 0,
                driver_feature_select: 0,
                driver_features: 0,
                status: 0,
                queue_select: 0,
                queues,
                interrupt_status: 0,
                config_generation: 0,
            }),
        }
    }

    fn debug_enabled() -> bool {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ENABLED.get_or_init(|| std::env::var_os("RHETSIM_VIRTIO_DEBUG").is_some())
    }

    fn queue(state: &State) -> Option<&Queue> {
        state.queues.get(state.queue_select as usize)
    }

    fn read_word(&self, state: &State, offset: u64) -> u32 {
        if Self::debug_enabled() && offset < CONFIG_SPACE {
            eprintln!("virtio-mmio: rd {offset:#05x}");
        }
        let queue = Self::queue(state);
        match offset {
            0x000 => MAGIC,
            0x004 => VERSION,
            0x008 => u32::from(state.backend.device_type()),
            0x00c => VENDOR_ID,
            0x010 => match state.device_feature_select {
                0 => state.backend.features() as u32,
                1 => (state.backend.features() >> 32) as u32,
                _ => 0,
            },
            0x014 => state.device_feature_select,
            0x020 => match state.driver_feature_select {
                0 => state.driver_features as u32,
                1 => (state.driver_features >> 32) as u32,
                _ => 0,
            },
            0x024 => state.driver_feature_select,
            0x028 => 0x1000, // legacy GuestPageSize; unused by version 2
            0x030 => u32::from(state.queue_select),
            0x034 => queue.map_or(0, |queue| u32::from(queue.num_max)),
            0x038 => queue.map_or(0, |queue| u32::from(queue.size)),
            0x03c => 0, // legacy QueueAlign
            0x040 => 0, // legacy QueuePFN
            0x044 => queue.map_or(0, |queue| u32::from(queue.ready)),
            0x050 => 0, // QueueNotify is write-only
            0x060 => state.interrupt_status,
            0x064 => 0, // InterruptACK is write-only
            0x070 => u32::from(state.status),
            0x080 => queue.map_or(0, |queue| queue.desc as u32),
            0x084 => queue.map_or(0, |queue| (queue.desc >> 32) as u32),
            0x090 => queue.map_or(0, |queue| queue.driver as u32),
            0x094 => queue.map_or(0, |queue| (queue.driver >> 32) as u32),
            0x0a0 => queue.map_or(0, |queue| queue.device as u32),
            0x0a4 => queue.map_or(0, |queue| (queue.device >> 32) as u32),
            0x0fc => state.config_generation,
            offset if offset >= CONFIG_SPACE => {
                let base = offset - CONFIG_SPACE;
                let mut word = 0u32;
                for index in 0..4 {
                    word |= u32::from(state.backend.config_read(base + index)) << (index * 8);
                }
                if Self::debug_enabled() {
                    eprintln!("virtio-mmio: config read +{base:#x} -> {word:#010x}");
                }
                word
            }
            _ => 0,
        }
    }

    fn write_word(&self, state: &mut State, offset: u64, value: u32) {
        if Self::debug_enabled() {
            eprintln!("virtio-mmio: wr {offset:#05x} <- {value:#x}");
        }
        match offset {
            0x014 => state.device_feature_select = value,
            0x020 => {
                let shift = match state.driver_feature_select {
                    0 => 0,
                    1 => 32,
                    _ => return,
                };
                let mask = 0xffff_ffffu64 << shift;
                state.driver_features =
                    (state.driver_features & !mask) | (u64::from(value) << shift);
            }
            0x024 => state.driver_feature_select = value,
            0x030 => state.queue_select = value as u16,
            0x038 => {
                let index = state.queue_select as usize;
                if let Some(queue) = state.queues.get_mut(index) {
                    if !queue.ready {
                        let requested = value as u16;
                        if requested <= queue.num_max {
                            queue.size = requested;
                        }
                    }
                }
            }
            0x044 => {
                let index = state.queue_select as usize;
                if let Some(queue) = state.queues.get_mut(index) {
                    queue.ready = value != 0;
                }
            }
            0x050 => {
                let queue = value as u16;
                self.notify(state, queue);
                // A device may have produced a packet for another queue as a
                // side effect (virtio-net loopback does this on TX); poll the
                // others too.
                for other in 0..state.queues.len() as u16 {
                    if other != queue {
                        self.notify(state, other);
                    }
                }
            }
            0x064 => {
                state.interrupt_status &= !value;
                if state.interrupt_status == 0 {
                    let _ = self.irq.lower();
                }
            }
            0x070 => {
                if Self::debug_enabled() {
                    eprintln!("virtio-mmio: status write {value:#x}");
                }
                state.status = value as u8;
                if state.status == 0 {
                    self.reset_device(state);
                }
            }
            0x080 => Self::queue_address(state, |queue| &mut queue.desc, false, value),
            0x084 => Self::queue_address(state, |queue| &mut queue.desc, true, value),
            0x090 => Self::queue_address(state, |queue| &mut queue.driver, false, value),
            0x094 => Self::queue_address(state, |queue| &mut queue.driver, true, value),
            0x0a0 => Self::queue_address(state, |queue| &mut queue.device, false, value),
            0x0a4 => Self::queue_address(state, |queue| &mut queue.device, true, value),
            _ => {}
        }
    }

    fn queue_address(
        state: &mut State,
        field: impl Fn(&mut Queue) -> &mut u64,
        high: bool,
        value: u32,
    ) {
        if let Some(queue) = state.queues.get_mut(state.queue_select as usize) {
            let slot = field(queue);
            if high {
                *slot = (*slot & u64::from(u32::MAX)) | (u64::from(value) << 32);
            } else {
                *slot = (*slot & !u64::from(u32::MAX)) | u64::from(value);
            }
        }
    }

    fn notify(&self, state: &mut State, index: u16) {
        let (size, desc, avail, used, last) = match state.queues.get(index as usize) {
            Some(queue) if queue.ready && queue.size != 0 => (
                queue.size,
                queue.desc,
                queue.driver,
                queue.device,
                queue.last_avail,
            ),
            _ => return,
        };
        let (last, processed) = virtqueue::process_available(
            state.backend.as_mut(),
            self.mem.as_ref(),
            index,
            size,
            desc,
            avail,
            used,
            last,
        );
        if let Some(queue) = state.queues.get_mut(index as usize) {
            queue.last_avail = last;
        }
        if processed {
            state.interrupt_status |= 1;
            let _ = self.irq.raise();
        }
        if Self::debug_enabled() {
            eprintln!("virtio-mmio: notify queue {index} processed={processed}");
        }
    }

    /// Poll the device's host-side RX queue (virtio-net).
    ///
    /// Host frames are delivered when the run loop polls; the MMIO transport
    /// has no vCPU kicker, so a no-op [`crate::RxKicker`] is sufficient.
    pub fn poll_rx(&self) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(_) => return,
        };
        let Some(index) = state.backend.rx_queue() else {
            return;
        };
        if state.backend.handles_queue(index) {
            self.notify(&mut state, index);
        }
    }

    fn reset_device(&self, state: &mut State) {
        for queue in &mut state.queues {
            queue.reset();
        }
        state.interrupt_status = 0;
        state.driver_features = 0;
        state.driver_feature_select = 0;
        state.device_feature_select = 0;
        state.queue_select = 0;
        state.backend.reset();
        let _ = self.irq.lower();
    }
}

impl MemTarget for VirtioMmio {
    fn target_id(&self) -> u32 {
        self.target_id.load(Ordering::Relaxed)
    }

    fn base(&self) -> u64 {
        self.base
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        let state = self
            .state
            .lock()
            .map_err(|err| OmniError::Internal(err.to_string()))?;
        let value = match size {
            MemAccessSize::U8 => {
                let aligned = offset & !3;
                let shift = (offset & 3) * 8;
                u64::from((self.read_word(&state, aligned) >> shift) & 0xff)
            }
            MemAccessSize::U16 => {
                let aligned = offset & !3;
                let shift = (offset & 3) * 8;
                u64::from((self.read_word(&state, aligned) >> shift) & 0xffff)
            }
            MemAccessSize::U32 => u64::from(self.read_word(&state, offset & !3)),
            MemAccessSize::U64 => {
                let low = u64::from(self.read_word(&state, offset));
                let high = u64::from(self.read_word(&state, offset + 4));
                low | (high << 32)
            }
            MemAccessSize::U128 => {
                return Err(OmniError::InvalidConfig(
                    "virtio-mmio does not support 128-bit MMIO accesses".into(),
                ))
            }
        };
        Ok(value)
    }

    fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|err| OmniError::Internal(err.to_string()))?;
        if offset >= CONFIG_SPACE {
            // Device configuration is read-only for the block device.
            return Ok(());
        }
        match size {
            MemAccessSize::U8 | MemAccessSize::U16 => {
                let width = size as u32;
                let aligned = offset & !3;
                let shift = (offset & 3) * 8;
                let mask = if width == 1 { 0xffu64 } else { 0xffffu64 };
                let current = u64::from(self.read_word(&state, aligned));
                let merged = (current & !(mask << shift)) | ((val & mask) << shift);
                self.write_word(&mut state, aligned, merged as u32);
            }
            MemAccessSize::U32 => self.write_word(&mut state, offset & !3, val as u32),
            MemAccessSize::U64 => {
                self.write_word(&mut state, offset, val as u32);
                self.write_word(&mut state, offset + 4, (val >> 32) as u32);
            }
            MemAccessSize::U128 => {
                return Err(OmniError::InvalidConfig(
                    "virtio-mmio does not support 128-bit MMIO accesses".into(),
                ))
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pci::VirtioDesc;
    use rhetsim_core::irq::IrqSink;
    use rhetsim_core::mem::MemTarget;
    use std::sync::atomic::AtomicUsize;

    struct TestMem {
        data: Mutex<Vec<u8>>,
    }

    impl TestMem {
        fn new(size: usize) -> Self {
            Self {
                data: Mutex::new(vec![0u8; size]),
            }
        }
    }

    impl GuestMem for TestMem {
        fn read_guest(&self, addr: u64, len: usize) -> OmniResult<Vec<u8>> {
            let data = self.data.lock().unwrap();
            let start = usize::try_from(addr)
                .ok()
                .filter(|start| start.checked_add(len).is_some_and(|end| end <= data.len()))
                .ok_or(OmniError::AddressNotMapped(addr))?;
            Ok(data[start..start + len].to_vec())
        }

        fn write_guest(&self, addr: u64, bytes: &[u8]) -> OmniResult<()> {
            let mut data = self.data.lock().unwrap();
            let start = usize::try_from(addr)
                .ok()
                .filter(|start| {
                    start
                        .checked_add(bytes.len())
                        .is_some_and(|end| end <= data.len())
                })
                .ok_or(OmniError::AddressNotMapped(addr))?;
            data[start..start + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }
    }

    struct RecordingBackend {
        calls: Arc<AtomicUsize>,
        sectors: u64,
    }

    impl VirtioBackend for RecordingBackend {
        fn device_type(&self) -> u16 {
            2
        }
        fn class_code(&self) -> u32 {
            0
        }
        fn features(&self) -> u64 {
            crate::pci::VIRTIO_F_VERSION_1
        }
        fn num_queues(&self) -> u16 {
            1
        }
        fn config_read(&self, offset: u64) -> u8 {
            if offset < 8 {
                (self.sectors >> (offset * 8)) as u8
            } else {
                0
            }
        }
        fn handle(
            &mut self,
            _queue: u16,
            chain: &[VirtioDesc],
            mem: &dyn GuestMem,
        ) -> OmniResult<Option<u32>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(status) = chain.iter().find(|desc| desc.flags & 2 != 0) {
                mem.write_guest(status.addr, &[0u8])?;
            }
            Ok(Some(1))
        }
        fn reset(&mut self) {}
    }

    #[derive(Default)]
    struct RecordingSink {
        lines: Mutex<Vec<(u32, bool)>>,
    }

    impl IrqSink for RecordingSink {
        fn raise(&self, irq_num: u32) -> OmniResult<()> {
            self.lines.lock().unwrap().push((irq_num, true));
            Ok(())
        }
        fn lower(&self, irq_num: u32) -> OmniResult<()> {
            self.lines.lock().unwrap().push((irq_num, false));
            Ok(())
        }
        fn irq_count(&self) -> u32 {
            32
        }
    }

    fn make_device(mem: Arc<TestMem>, sink: Arc<RecordingSink>) -> (VirtioMmio, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let backend = RecordingBackend {
            calls: calls.clone(),
            sectors: 0x1234_5678_9abc_def0,
        };
        let guest_mem: Arc<dyn GuestMem> = mem;
        let irq = IrqLine::new(sink, 1);
        (
            VirtioMmio::new(
                0x1000_1000,
                VIRTIO_MMIO_SIZE,
                Box::new(backend),
                guest_mem,
                irq,
            ),
            calls,
        )
    }

    fn read32(dev: &VirtioMmio, offset: u64) -> u32 {
        dev.read(offset, MemAccessSize::U32).unwrap() as u32
    }

    fn write32(dev: &VirtioMmio, offset: u64, value: u32) {
        dev.write(offset, MemAccessSize::U32, u64::from(value))
            .unwrap();
    }

    #[test]
    fn identifies_device_and_config() {
        let mem = Arc::new(TestMem::new(0x1000));
        let sink = Arc::new(RecordingSink::default());
        let (dev, _calls) = make_device(mem, sink);

        assert_eq!(read32(&dev, 0x000), 0x7472_6976);
        assert_eq!(read32(&dev, 0x004), 2);
        assert_eq!(read32(&dev, 0x008), 2);
        assert_eq!(read32(&dev, 0x00c), 0);
        write32(&dev, 0x014, 0);
        assert_eq!(read32(&dev, 0x010), 0);
        write32(&dev, 0x014, 1);
        assert_eq!(read32(&dev, 0x010), 1); // VIRTIO_F_VERSION_1

        let capacity = dev.read(0x100, MemAccessSize::U64).unwrap();
        assert_eq!(capacity, 0x1234_5678_9abc_def0);
    }

    #[test]
    fn queue_notify_completes_request_and_asserts_irq() {
        let mem = Arc::new(TestMem::new(0x1000));
        let sink = Arc::new(RecordingSink::default());
        let (dev, calls) = make_device(mem.clone(), sink.clone());

        // Descriptor 0: device-readable request; descriptor 1: writable status.
        let mut desc = Vec::new();
        desc.extend_from_slice(&0x400u64.to_le_bytes());
        desc.extend_from_slice(&16u32.to_le_bytes());
        desc.extend_from_slice(&1u16.to_le_bytes()); // VIRTQ_DESC_F_NEXT
        desc.extend_from_slice(&1u16.to_le_bytes()); // next = 1
        mem.write_guest(0x100, &desc).unwrap();
        let mut desc = Vec::new();
        desc.extend_from_slice(&0x500u64.to_le_bytes());
        desc.extend_from_slice(&1u32.to_le_bytes());
        desc.extend_from_slice(&2u16.to_le_bytes()); // VIRTQ_DESC_F_WRITE
        desc.extend_from_slice(&0u16.to_le_bytes());
        mem.write_guest(0x110, &desc).unwrap();

        mem.write_guest(0x200, &[0u8; 2]).unwrap(); // avail flags
        mem.write_guest(0x202, &1u16.to_le_bytes()).unwrap(); // avail idx
        mem.write_guest(0x204, &0u16.to_le_bytes()).unwrap(); // ring[0] = head 0

        write32(&dev, 0x070, 1 | 2); // ACKNOWLEDGE | DRIVER
        write32(&dev, 0x030, 0); // queue select
        write32(&dev, 0x038, 8); // queue size
        write32(&dev, 0x080, 0x100); // desc
        write32(&dev, 0x090, 0x200); // driver (avail)
        write32(&dev, 0x0a0, 0x300); // device (used)
        write32(&dev, 0x044, 1); // ready
        write32(&dev, 0x070, 1 | 2 | 4 | 8); // FEATURES_OK | DRIVER_OK

        write32(&dev, 0x050, 0); // notify queue 0

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let used = mem.read_guest(0x300, 6).unwrap();
        assert_eq!(u16::from_le_bytes([used[2], used[3]]), 1); // used idx
        assert_eq!(u16::from_le_bytes([used[4], used[5]]), 0); // head id
        assert_eq!(mem.read_guest(0x500, 1).unwrap(), vec![0u8]);
        assert_eq!(read32(&dev, 0x060), 1); // interrupt status
        assert_eq!(&*sink.lines.lock().unwrap(), &[(1, true)]);

        write32(&dev, 0x064, 1); // ACK
        assert_eq!(read32(&dev, 0x060), 0);
        assert_eq!(&*sink.lines.lock().unwrap(), &[(1, true), (1, false)]);
    }

    #[test]
    fn status_reset_clears_queue_and_irq() {
        let mem = Arc::new(TestMem::new(0x1000));
        let sink = Arc::new(RecordingSink::default());
        let (dev, _calls) = make_device(mem, sink.clone());

        write32(&dev, 0x030, 0);
        write32(&dev, 0x044, 1);
        assert_eq!(read32(&dev, 0x044), 1);
        write32(&dev, 0x070, 0); // reset
        assert_eq!(read32(&dev, 0x044), 0);
        assert_eq!(read32(&dev, 0x060), 0);
        assert_eq!(&*sink.lines.lock().unwrap(), &[(1, false)]);
    }
}
