//! Modern virtio-pci transport and split-virtqueue engine.
//!
//! A single 16 KiB MMIO BAR holds the common/notify/ISR/device configuration
//! regions and the MSI-X table. Queues use the split-ring layout; the device
//! reads and writes descriptor rings through [`GuestMem`] and signals
//! completions through [`MsiSender`].

use rhetsim_bus_pci::{PciConfig, PciFunction};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::irq::{MsiDesc, MsiSender};
use rhetsim_core::mem::GuestMem;
use std::sync::atomic::{fence, Ordering};
use std::sync::Arc;

const VIRTIO_VENDOR_ID: u16 = 0x1af4;
const VIRTIO_PCI_DEVICE_BASE: u16 = 0x1040;

const BAR_SIZE: u32 = 0x4000;
const COMMON_OFFSET: u64 = 0x0000;
const NOTIFY_OFFSET: u64 = 0x1000;
const ISR_OFFSET: u64 = 0x2000;
const DEVICE_OFFSET: u64 = 0x2100;
const MSIX_TABLE_OFFSET: u64 = 0x3000;
const MSIX_PBA_OFFSET: u64 = 0x3800;
const MSIX_TABLE_ENTRIES: usize = 4;

pub const VIRTIO_F_VERSION_1: u64 = 1 << 32;
pub const VIRTIO_NET_F_MAC: u64 = 1 << 5;

const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;
const QUEUE_SIZE: u16 = 128;

#[derive(Clone, Copy)]
pub struct VirtioDesc {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
}

pub trait VirtioBackend: Send {
    fn device_type(&self) -> u16;
    fn class_code(&self) -> u32;
    fn features(&self) -> u64;
    fn num_queues(&self) -> u16;
    fn config_read(&self, offset: u64) -> u8;
    fn handles_queue(&self, _queue: u16) -> bool {
        true
    }

    /// Queue that receives host-side packets, if this device has one.
    fn rx_queue(&self) -> Option<u16> {
        None
    }
    /// Process one available descriptor chain.
    ///
    /// `Some(len)` consumes the chain and reports the number of bytes written
    /// to the used ring; `None` leaves it available (for example an RX queue
    /// with no packet ready).
    fn handle(
        &mut self,
        queue: u16,
        chain: &[VirtioDesc],
        mem: &dyn GuestMem,
    ) -> OmniResult<Option<u32>>;
    fn reset(&mut self);
}

struct Queue {
    size: u16,
    desc: u64,
    driver: u64,
    device: u64,
    ready: bool,
    last_avail: u16,
    msix_vector: u16,
}

impl Queue {
    fn new() -> Self {
        Self {
            size: QUEUE_SIZE,
            desc: 0,
            driver: 0,
            device: 0,
            ready: false,
            last_avail: 0,
            msix_vector: VIRTIO_MSI_NO_VECTOR,
        }
    }
}

struct CommonCfg {
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    msix_config: u16,
    status: u8,
    queue_select: u16,
}

#[derive(Clone, Copy, Default)]
struct MsixEntry {
    address: u64,
    data: u32,
    control: u32,
}

pub struct VirtioPci {
    bdf: (u8, u8, u8),
    config: PciConfig,
    backend: Box<dyn VirtioBackend>,
    mem: Arc<dyn GuestMem>,
    msi: Arc<dyn MsiSender>,
    common: CommonCfg,
    queues: Vec<Queue>,
    isr: u8,
    msix_table: [MsixEntry; MSIX_TABLE_ENTRIES],
    /// GSI currently asserted through the legacy INTx line.
    intx_line: Option<u32>,
}

impl VirtioPci {
    pub fn new(
        bdf: (u8, u8, u8),
        backend: Box<dyn VirtioBackend>,
        mem: Arc<dyn GuestMem>,
        msi: Arc<dyn MsiSender>,
    ) -> Self {
        let device_id = VIRTIO_PCI_DEVICE_BASE + backend.device_type();
        // Modern virtio-pci devices use a 64-bit memory BAR.
        let mut config = PciConfig::new_64(
            VIRTIO_VENDOR_ID,
            device_id,
            1,
            backend.class_code(),
            BAR_SIZE,
        );
        {
            let data = config.data_mut();
            data[0x3c] = 16u8.wrapping_add(bdf.1); // Interrupt Line (DSDT _PRT GSI)
            data[0x3d] = 0x01; // Interrupt Pin: INTA#
            data[0x06] |= 0x10; // status: capabilities list
            data[0x34] = 0x40; // capability pointer
                               // MSI-X capability (0x40): four vectors, table in BAR0.
            data[0x40] = 0x11;
            data[0x41] = 0x50;
            data[0x42] = (MSIX_TABLE_ENTRIES as u8).wrapping_sub(1); // table size - 1
            data[0x43] = 0x00;
            data[0x44..0x48].copy_from_slice(&((MSIX_TABLE_OFFSET as u32) & !0x7).to_le_bytes());
            data[0x48..0x4c].copy_from_slice(&((MSIX_PBA_OFFSET as u32) & !0x7).to_le_bytes());
            // Vendor capabilities: common, notify, ISR, device config.
            vendor_cap(data, 0x50, 0x60, 1, COMMON_OFFSET, 0x38);
            notify_cap(data, 0x60, 0x74);
            vendor_cap(data, 0x74, 0x84, 3, ISR_OFFSET, 1);
            vendor_cap(data, 0x84, 0xa0, 4, DEVICE_OFFSET, 0x100);
            // PCIe capability: version 2, endpoint, link up at 5 GT/s x1.
            data[0xa0] = 0x10;
            data[0xa1] = 0x00;
            data[0xa2] = 0x02;
            data[0xac..0xb0].copy_from_slice(&0x12u32.to_le_bytes());
            data[0xb2..0xb4].copy_from_slice(&0x2012u16.to_le_bytes());
        }
        let num_queues = backend.num_queues();
        Self {
            bdf,
            config,
            backend,
            mem,
            msi,
            common: CommonCfg {
                device_feature_select: 0,
                driver_feature_select: 0,
                driver_features: 0,
                msix_config: VIRTIO_MSI_NO_VECTOR,
                status: 0,
                queue_select: 0,
            },
            queues: (0..num_queues).map(|_| Queue::new()).collect(),
            isr: 0,
            msix_table: [MsixEntry::default(); MSIX_TABLE_ENTRIES],
            intx_line: None,
        }
    }

    /// Set the legacy INTx Interrupt Line register (the `_PRT` GSI).
    pub fn set_interrupt_line(&mut self, line: u8) {
        self.config.data_mut()[0x3c] = line;
    }

    /// Mark this function as part of a multifunction device.
    pub fn set_multifunction(&mut self) {
        self.config.set_multifunction();
    }

    fn reset_device(&mut self) {
        self.clear_intx();
        for queue in &mut self.queues {
            *queue = Queue::new();
        }
        self.common.driver_features = 0;
        self.isr = 0;
        self.backend.reset();
    }

    fn selected_queue(&self) -> Option<&Queue> {
        self.queues.get(self.common.queue_select as usize)
    }

    fn common_read_byte(&self, offset: u64) -> u8 {
        let features = self.backend.features();
        let queue = self.selected_queue();
        match offset {
            0x00..=0x03 => byte_u32(self.common.device_feature_select, offset, 0),
            0x04..=0x07 => {
                let value = match self.common.device_feature_select {
                    0 => features as u32,
                    1 => (features >> 32) as u32,
                    _ => 0,
                };
                byte_u32(value, offset, 4)
            }
            0x08..=0x0b => byte_u32(self.common.driver_feature_select, offset, 8),
            0x0c..=0x0f => {
                let value = match self.common.driver_feature_select {
                    0 => self.common.driver_features as u32,
                    1 => (self.common.driver_features >> 32) as u32,
                    _ => 0,
                };
                byte_u32(value, offset, 0x0c)
            }
            0x10..=0x11 => byte_u16(self.common.msix_config, offset, 0x10),
            0x12..=0x13 => byte_u16(self.backend.num_queues(), offset, 0x12),
            0x14 => self.common.status,
            0x15 => 0,
            0x16..=0x17 => byte_u16(self.common.queue_select, offset, 0x16),
            0x18..=0x19 => queue.map_or(0, |queue| byte_u16(queue.size, offset, 0x18)),
            0x1a..=0x1b => queue.map_or(0, |queue| byte_u16(queue.msix_vector, offset, 0x1a)),
            0x1c..=0x1d => queue.map_or(0, |queue| byte_u16(u16::from(queue.ready), offset, 0x1c)),
            0x1e..=0x1f => queue.map_or(0, |_| byte_u16(self.common.queue_select, offset, 0x1e)),
            0x20..=0x27 => queue.map_or(0, |queue| byte_u64(queue.desc, offset, 0x20)),
            0x28..=0x2f => queue.map_or(0, |queue| byte_u64(queue.driver, offset, 0x28)),
            0x30..=0x37 => queue.map_or(0, |queue| byte_u64(queue.device, offset, 0x30)),
            _ => 0,
        }
    }

    fn common_write_byte(&mut self, offset: u64, byte: u8) {
        match offset {
            0x00..=0x03 => set_u32(&mut self.common.device_feature_select, offset, 0, byte),
            0x08..=0x0b => set_u32(&mut self.common.driver_feature_select, offset, 8, byte),
            0x0c..=0x0f => {
                let base = match self.common.driver_feature_select {
                    0 => 0,
                    1 => 32,
                    _ => return,
                };
                let shift = base + (offset - 0x0c) as u32 * 8;
                let mask = 0xffu64 << shift;
                self.common.driver_features =
                    (self.common.driver_features & !mask) | ((byte as u64) << shift);
            }
            0x10..=0x11 => set_u16(&mut self.common.msix_config, offset, 0x10, byte),
            0x14 => {
                self.common.status = byte;
                if byte == 0 {
                    self.reset_device();
                }
            }
            0x16..=0x17 => set_u16(&mut self.common.queue_select, offset, 0x16, byte),
            0x18..=0x19 => {
                let index = self.common.queue_select as usize;
                if let Some(queue) = self.queues.get_mut(index) {
                    // The driver picks the ring size before enabling the
                    // queue; vDPA transports may choose a larger size than
                    // the default.
                    if !queue.ready {
                        set_u16(&mut queue.size, offset, 0x18, byte);
                    }
                }
            }
            0x1a..=0x1b => {
                let index = self.common.queue_select as usize;
                if let Some(queue) = self.queues.get_mut(index) {
                    set_u16(&mut queue.msix_vector, offset, 0x1a, byte);
                }
            }
            0x1c => {
                let index = self.common.queue_select as usize;
                if let Some(queue) = self.queues.get_mut(index) {
                    queue.ready = byte != 0;
                }
            }
            0x20..=0x27 => {
                let index = self.common.queue_select as usize;
                if let Some(queue) = self.queues.get_mut(index) {
                    set_u64(&mut queue.desc, offset, 0x20, byte);
                }
            }
            0x28..=0x2f => {
                let index = self.common.queue_select as usize;
                if let Some(queue) = self.queues.get_mut(index) {
                    set_u64(&mut queue.driver, offset, 0x28, byte);
                }
            }
            0x30..=0x37 => {
                let index = self.common.queue_select as usize;
                if let Some(queue) = self.queues.get_mut(index) {
                    set_u64(&mut queue.device, offset, 0x30, byte);
                }
            }
            _ => {}
        }
    }

    fn process_queue(&mut self, index: u16) {
        if !self.backend.handles_queue(index) {
            return;
        }
        let (size, desc, avail, used, mut last) = match self.queues.get(index as usize) {
            Some(queue) if queue.ready && queue.size != 0 => (
                queue.size,
                queue.desc,
                queue.driver,
                queue.device,
                queue.last_avail,
            ),
            _ => return,
        };
        if desc == 0 || avail == 0 || used == 0 {
            return;
        }
        let avail_idx = match read_u16(self.mem.as_ref(), avail + 2) {
            Ok(value) => value,
            Err(_) => return,
        };
        let mut processed = false;
        for _ in 0..size {
            if last == avail_idx {
                break;
            }
            let slot = avail + 4 + u64::from(last % size) * 2;
            let head = match read_u16(self.mem.as_ref(), slot) {
                Ok(value) => value,
                Err(_) => break,
            };
            let chain = match Self::read_chain(self.mem.as_ref(), desc, head) {
                Ok(chain) => chain,
                Err(_) => break,
            };
            let used_len = match self.backend.handle(index, &chain, self.mem.as_ref()) {
                Ok(Some(len)) => len,
                Ok(None) => break,
                Err(_) => break,
            };
            let used_idx = match read_u16(self.mem.as_ref(), used + 2) {
                Ok(value) => value,
                Err(_) => break,
            };
            let entry_slot = used + 4 + u64::from(used_idx % size) * 8;
            let mut entry = [0u8; 8];
            entry[0..4].copy_from_slice(&u32::from(head).to_le_bytes());
            entry[4..8].copy_from_slice(&used_len.to_le_bytes());
            let _ = self.mem.write_guest(entry_slot, &entry);
            let _ = self
                .mem
                .write_guest(used + 2, &used_idx.wrapping_add(1).to_le_bytes());
            fence(Ordering::SeqCst);
            last = last.wrapping_add(1);
            if let Some(queue) = self.queues.get_mut(index as usize) {
                queue.last_avail = last;
            }
            processed = true;
        }
        if processed {
            self.isr |= 1;
            let vector = self
                .queues
                .get(index as usize)
                .map(|queue| queue.msix_vector)
                .unwrap_or(VIRTIO_MSI_NO_VECTOR);
            self.signal_vector(vector);
        }
    }

    fn read_chain(mem: &dyn GuestMem, desc: u64, head: u16) -> OmniResult<Vec<VirtioDesc>> {
        let mut chain = Vec::new();
        let mut index = head;
        for _ in 0..64 {
            let table_entry = desc + u64::from(index) * 16;
            let bytes = mem.read_guest(table_entry, 16)?;
            let descriptor = VirtioDesc {
                addr: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
                len: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
                flags: u16::from_le_bytes(bytes[12..14].try_into().unwrap()),
            };
            let next = u16::from_le_bytes(bytes[14..16].try_into().unwrap());
            chain.push(descriptor);
            if descriptor.flags & VIRTQ_DESC_F_NEXT == 0 {
                return Ok(chain);
            }
            index = next;
        }
        Err(OmniError::InvalidConfig(
            "virtio descriptor chain too long".into(),
        ))
    }

    fn signal_vector(&mut self, vector: u16) {
        if !self.config.msix_enabled() {
            self.assert_intx();
            return;
        }
        let index = if vector == VIRTIO_MSI_NO_VECTOR {
            0
        } else {
            vector as usize
        };
        let entry = match self.msix_table.get(index) {
            Some(entry) => *entry,
            None => return,
        };
        if entry.control & 1 != 0 || entry.address == 0 {
            return;
        }
        let _ = self.msi.send_msi(&MsiDesc {
            addr: entry.address,
            data: entry.data,
            vector: 0,
        });
    }

    /// Assert the legacy INTx line using the GSI the guest programmed into the
    /// Interrupt Line register.
    fn assert_intx(&mut self) {
        if self.intx_line.is_some() {
            return;
        }
        let pin = self.config.read(0x3d, 1) as u8;
        let line = self.config.read(0x3c, 1) as u8;
        if std::env::var_os("RHETSIM_INTX_DEBUG").is_some() {
            eprintln!(
                "virtio-intx assert bdf={:?} pin={pin} line={line}",
                self.bdf
            );
        }
        if pin == 0 || line == 0 || line == 0xff {
            return;
        }
        let gsi = u32::from(line);
        if self.msi.set_irq_line(gsi, true).is_ok() {
            self.intx_line = Some(gsi);
        }
    }

    /// Deassert INTx; the guest acknowledges it by reading the ISR.
    fn clear_intx(&mut self) {
        if let Some(gsi) = self.intx_line.take() {
            if std::env::var_os("RHETSIM_INTX_DEBUG").is_some() {
                eprintln!("virtio-intx clear bdf={:?} gsi={gsi}", self.bdf);
            }
            let _ = self.msi.set_irq_line(gsi, false);
        }
    }

    fn msix_read_byte(&self, offset: u64) -> u8 {
        let index = (offset / 16) as usize;
        if index >= self.msix_table.len() {
            return 0;
        }
        let field = (offset % 16) as usize;
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&self.msix_table[index].address.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.msix_table[index].data.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.msix_table[index].control.to_le_bytes());
        bytes[field]
    }

    fn msix_write_byte(&mut self, offset: u64, byte: u8) {
        let index = (offset / 16) as usize;
        if index >= self.msix_table.len() {
            return;
        }
        let field = (offset % 16) as usize;
        let entry = &mut self.msix_table[index];
        let mut bytes = [0u8; 16];
        bytes[0..8].copy_from_slice(&entry.address.to_le_bytes());
        bytes[8..12].copy_from_slice(&entry.data.to_le_bytes());
        bytes[12..16].copy_from_slice(&entry.control.to_le_bytes());
        bytes[field] = byte;
        entry.address = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
        entry.data = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        entry.control = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    }
}

impl PciFunction for VirtioPci {
    fn bdf(&self) -> (u8, u8, u8) {
        self.bdf
    }

    fn config_read(&mut self, offset: usize, size: usize) -> u32 {
        self.config.read(offset, size)
    }

    fn config_write(&mut self, offset: usize, size: usize, value: u32) {
        self.config.write(offset, size, value);
    }

    fn bar0(&self) -> Option<(u64, u64)> {
        let base = self.config.bar0_base();
        (base != 0).then_some((base, u64::from(BAR_SIZE)))
    }

    fn mmio_read(&mut self, offset: u64, data: &mut [u8]) -> bool {
        for (index, byte) in data.iter_mut().enumerate() {
            let address = offset + index as u64;
            *byte = if address < NOTIFY_OFFSET {
                self.common_read_byte(address)
            } else if (NOTIFY_OFFSET..ISR_OFFSET).contains(&address) {
                0
            } else if (ISR_OFFSET..ISR_OFFSET + 8).contains(&address) {
                if address == ISR_OFFSET {
                    let value = self.isr;
                    self.isr = 0;
                    self.clear_intx();
                    value
                } else {
                    0
                }
            } else if (DEVICE_OFFSET..DEVICE_OFFSET + 0x100).contains(&address) {
                self.backend.config_read(address - DEVICE_OFFSET)
            } else if (MSIX_TABLE_OFFSET..MSIX_PBA_OFFSET).contains(&address) {
                self.msix_read_byte(address - MSIX_TABLE_OFFSET)
            } else {
                0
            };
        }
        true
    }

    fn poll_rx(&mut self) {
        if let Some(queue) = self.backend.rx_queue() {
            self.process_queue(queue);
        }
    }

    fn mmio_write(&mut self, offset: u64, data: &[u8]) -> bool {
        if (NOTIFY_OFFSET..ISR_OFFSET).contains(&offset) {
            let queue = ((offset - NOTIFY_OFFSET) / 4) as u16;
            self.process_queue(queue);
            // A device may have produced a packet for another queue as a side
            // effect (virtio-net loopback does this on TX); poll the others.
            for other in 0..self.queues.len() as u16 {
                if other != queue {
                    self.process_queue(other);
                }
            }
            return true;
        }
        if (MSIX_TABLE_OFFSET..MSIX_PBA_OFFSET).contains(&offset) {
            for (index, byte) in data.iter().enumerate() {
                self.msix_write_byte(offset + index as u64 - MSIX_TABLE_OFFSET, *byte);
            }
            return true;
        }
        if offset < NOTIFY_OFFSET {
            for (index, byte) in data.iter().enumerate() {
                self.common_write_byte(offset + index as u64, *byte);
            }
        }
        true
    }
}

fn vendor_cap(
    data: &mut [u8; 256],
    offset: usize,
    next: u8,
    cfg_type: u8,
    bar_offset: u64,
    length: u32,
) {
    data[offset] = 0x09;
    data[offset + 1] = next;
    data[offset + 2] = 16;
    data[offset + 3] = cfg_type;
    data[offset + 4] = 0; // BAR0
    data[offset + 8..offset + 12].copy_from_slice(&(bar_offset as u32).to_le_bytes());
    data[offset + 12..offset + 16].copy_from_slice(&length.to_le_bytes());
}

fn notify_cap(data: &mut [u8; 256], offset: usize, next: u8) {
    vendor_cap(data, offset, next, 2, NOTIFY_OFFSET, 0x100);
    data[offset + 2] = 20; // includes notify_off_multiplier
    data[offset + 16..offset + 20].copy_from_slice(&4u32.to_le_bytes());
}

fn byte_u16(value: u16, offset: u64, base: u64) -> u8 {
    (value >> ((offset - base) * 8)) as u8
}

fn byte_u32(value: u32, offset: u64, base: u64) -> u8 {
    (value >> ((offset - base) * 8)) as u8
}

fn byte_u64(value: u64, offset: u64, base: u64) -> u8 {
    (value >> ((offset - base) * 8)) as u8
}

fn set_u16(field: &mut u16, offset: u64, base: u64, byte: u8) {
    let shift = ((offset - base) * 8) as u32;
    let mask = !(0xffu16 << shift);
    *field = (*field & mask) | ((byte as u16) << shift);
}

fn set_u32(field: &mut u32, offset: u64, base: u64, byte: u8) {
    let shift = ((offset - base) * 8) as u32;
    let mask = !(0xffu32 << shift);
    *field = (*field & mask) | ((byte as u32) << shift);
}

fn set_u64(field: &mut u64, offset: u64, base: u64, byte: u8) {
    let shift = ((offset - base) * 8) as u32;
    let mask = !(0xffu64 << shift);
    *field = (*field & mask) | ((byte as u64) << shift);
}

fn read_u16(mem: &dyn GuestMem, addr: u64) -> OmniResult<u16> {
    let bytes = mem.read_guest(addr, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_bus_pci::PciHost;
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

    struct NoMsi;

    impl MsiSender for NoMsi {
        fn send_msi(&self, _desc: &MsiDesc) -> OmniResult<()> {
            Ok(())
        }
    }

    struct TestBackend;

    impl VirtioBackend for TestBackend {
        fn device_type(&self) -> u16 {
            2
        }

        fn class_code(&self) -> u32 {
            0x0001_0000
        }

        fn features(&self) -> u64 {
            VIRTIO_F_VERSION_1
        }

        fn num_queues(&self) -> u16 {
            1
        }

        fn config_read(&self, _offset: u64) -> u8 {
            0
        }

        fn handle(
            &mut self,
            _queue: u16,
            _chain: &[VirtioDesc],
            _mem: &dyn GuestMem,
        ) -> OmniResult<Option<u32>> {
            Ok(Some(0))
        }

        fn reset(&mut self) {}
    }

    fn make_device() -> VirtioPci {
        let mem: Arc<dyn GuestMem> = Arc::new(TestMem::new(0x1000));
        let msi: Arc<dyn MsiSender> = Arc::new(NoMsi);
        VirtioPci::new((0, 1, 0), Box::new(TestBackend), mem, msi)
    }

    #[test]
    fn version_one_feature_select() {
        let mut dev = make_device();
        dev.common_write_byte(0x00, 1);
        assert_eq!(dev.common_read_byte(0x04), 1);
        assert_eq!(dev.common_read_byte(0x05), 0);
    }

    #[test]
    fn queue_size_is_writable_before_enable() {
        let mut dev = make_device();
        dev.common_write_byte(0x16, 0); // queue_select = 0
        dev.common_write_byte(0x18, 0x00);
        dev.common_write_byte(0x19, 0x01); // 256 entries
        assert_eq!(dev.common_read_byte(0x18), 0x00);
        assert_eq!(dev.common_read_byte(0x19), 0x01);

        dev.common_write_byte(0x1c, 1); // queue_enable
        dev.common_write_byte(0x19, 0); // ignored once the queue is active
        assert_eq!(dev.common_read_byte(0x19), 0x01);
    }

    #[test]
    fn pci_config_scan_finds_virtio_function() {
        let mut bus = PciHost::new();
        let bdf = bus.next_bdf().unwrap();
        let mem: Arc<dyn GuestMem> = Arc::new(TestMem::new(0x1000));
        let msi: Arc<dyn MsiSender> = Arc::new(NoMsi);
        bus.add_device(Box::new(VirtioPci::new(
            bdf,
            Box::new(TestBackend),
            mem,
            msi,
        )))
        .unwrap();
        assert!(bus.io_write(0xcf8, &0x8001_0000u32.to_le_bytes()));
        let mut data = [0u8; 4];
        assert!(bus.io_read(0xcfc, &mut data));
        assert_eq!(u32::from_le_bytes(data), 0x1042_1af4);
    }

    #[derive(Default)]
    struct RecordingMsi {
        lines: Mutex<Vec<(u32, bool)>>,
    }

    impl MsiSender for RecordingMsi {
        fn send_msi(&self, _desc: &MsiDesc) -> OmniResult<()> {
            Ok(())
        }

        fn set_irq_line(&self, gsi: u32, level: bool) -> OmniResult<()> {
            self.lines.lock().unwrap().push((gsi, level));
            Ok(())
        }
    }

    #[test]
    fn intx_asserts_until_the_isr_is_read() {
        let recorder = Arc::new(RecordingMsi::default());
        let mem: Arc<dyn GuestMem> = Arc::new(TestMem::new(0x1000));
        let mut dev = VirtioPci::new((0, 1, 0), Box::new(TestBackend), mem, recorder.clone());
        assert_eq!(dev.config_read(0x3d, 1), 1); // INTA#
        dev.config_write(0x3c, 1, 17); // Interrupt Line = GSI 17
        dev.signal_vector(VIRTIO_MSI_NO_VECTOR);
        dev.signal_vector(VIRTIO_MSI_NO_VECTOR);
        assert_eq!(&*recorder.lines.lock().unwrap(), &[(17, true)]);

        let mut isr = [0u8; 1];
        assert!(dev.mmio_read(ISR_OFFSET, &mut isr));
        assert_eq!(&*recorder.lines.lock().unwrap(), &[(17, true), (17, false)]);
    }
}
