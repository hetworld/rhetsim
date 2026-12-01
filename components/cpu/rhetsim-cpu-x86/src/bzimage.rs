//! Linux bzImage loader (32-bit boot protocol).
//!
//! The loader builds a zero page (`boot_params`) with an E820 map, command
//! line and optional initrd, loads the protected-mode kernel at 0x100000 and
//! enters it in 32-bit protected mode using the protocol-mandated
//! `__BOOT_CS`/`__BOOT_DS` selectors.
//!
//! The 16-bit setup code is not executed; the protected-mode decompressor
//! handles the transition to long mode and the kernel proper.

use crate::KvmCpu;
use rhetsim_bus_pci::{ECAM_BASE, ECAM_SIZE};
use rhetsim_core::error::{OmniError, OmniResult};

/// Conventional boot-params (zero page) address.
pub const BOOT_PARAMS_ADDR: u64 = 0x10000;
/// Kernel command line address.
pub const CMDLINE_ADDR: u64 = 0x20000;
/// Protected-mode kernel load address.
pub const KERNEL_LOAD_ADDR: u64 = 0x100000;

const SETUP_SECTS_OFFSET: usize = 0x1f1;
const SETUP_HEADER_OFFSET: usize = 0x1f1;
const SETUP_HEADER_SIZE: usize = 0x7b;
const HEADER_MAGIC_OFFSET: usize = 0x202;
const BOOT_FLAG_OFFSET: usize = 0x1fe;
const BOOT_PARAMS_SIZE: usize = 0x1000;
const E820_ENTRIES_OFFSET: usize = 0x1e8;
const E820_TABLE_OFFSET: usize = 0x2d0;
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;
const DEFAULT_CMDLINE_SIZE: u32 = 2048;
const DEFAULT_INITRD_ADDR_MAX: u32 = 0x37ff_ffff;

const CODE32_START_OFFSET: usize = 0x214;
const RAMDISK_IMAGE_OFFSET: usize = 0x218;
const RAMDISK_SIZE_OFFSET: usize = 0x21c;
const CMD_LINE_PTR_OFFSET: usize = 0x228;
const INITRD_ADDR_MAX_OFFSET: usize = 0x22c;
const CMDLINE_SIZE_OFFSET: usize = 0x238;
const INIT_SIZE_OFFSET: usize = 0x260;
const TYPE_OF_LOADER_OFFSET: usize = 0x210;
const LOADFLAGS_OFFSET: usize = 0x211;
const ACPI_RSDP_ADDR_OFFSET: usize = 0x070;
const LOADED_HIGH: u8 = 1 << 0;
const KASLR_FLAG: u8 = 1 << 1;

fn read_u16(data: &[u8], offset: usize) -> OmniResult<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| OmniError::InvalidConfig(format!("bzImage truncated at {offset:#x}")))?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(data: &[u8], offset: usize) -> OmniResult<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| OmniError::InvalidConfig(format!("bzImage truncated at {offset:#x}")))?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

/// Parsed bzImage metadata.
pub struct BzImage<'a> {
    data: &'a [u8],
    setup_size: usize,
    init_size: u32,
    code32_start: u32,
    initrd_addr_max: u32,
    cmdline_size: u32,
    header: [u8; SETUP_HEADER_SIZE],
}

/// Options for loading a bzImage.
pub struct BzImageOptions<'a> {
    /// Kernel command line (`-append`).
    pub cmdline: &'a str,
    /// Optional initrd/initramfs image.
    pub initrd: Option<&'a [u8]>,
    /// Number of local APICs to describe (SMP boot).
    pub cpu_count: usize,
    /// Install ACPI tables and set `boot_params.acpi_rsdp_addr`.
    pub acpi: bool,
    /// Optional virtio-iommu BDF for an ACPI VIOT table.
    pub viot_iommu_bdf: Option<u16>,
}

/// Result of a successful load.
#[derive(Debug, Clone, Copy)]
pub struct BzImageBoot {
    /// 32-bit kernel entry point.
    pub entry: u64,
    /// Address of `struct boot_params`.
    pub boot_params: u64,
    /// Address of the command line buffer.
    pub cmdline: u64,
    /// Address and size of the loaded initrd, if any.
    pub initrd: Option<(u64, u64)>,
}

impl<'a> BzImage<'a> {
    /// Whether `data` looks like a bzImage.
    pub fn is_bzimage(data: &[u8]) -> bool {
        data.len() > HEADER_MAGIC_OFFSET + 4
            && data[BOOT_FLAG_OFFSET..BOOT_FLAG_OFFSET + 2] == [0x55, 0xaa]
            && data[HEADER_MAGIC_OFFSET..HEADER_MAGIC_OFFSET + 4] == *b"HdrS"
    }

    /// Parse the setup header.
    pub fn parse(data: &'a [u8]) -> OmniResult<Self> {
        if !Self::is_bzimage(data) {
            return Err(OmniError::InvalidConfig(
                "not a bzImage (missing 0xAA55/HdrS signature)".into(),
            ));
        }
        let version = read_u16(data, 0x206)?;
        if version < 0x0200 {
            return Err(OmniError::InvalidConfig(format!(
                "boot protocol {:#x} is older than 2.00",
                version
            )));
        }
        let setup_sects = data[SETUP_SECTS_OFFSET];
        let setup_sects = if setup_sects == 0 { 4 } else { setup_sects };
        let setup_size = (setup_sects as usize + 1) * 512;
        if setup_size > data.len() {
            return Err(OmniError::InvalidConfig(
                "bzImage setup area extends past the image".into(),
            ));
        }
        if data.len() < SETUP_HEADER_OFFSET + SETUP_HEADER_SIZE {
            return Err(OmniError::InvalidConfig(
                "bzImage setup header is truncated".into(),
            ));
        }

        let mut header = [0u8; SETUP_HEADER_SIZE];
        header.copy_from_slice(&data[SETUP_HEADER_OFFSET..SETUP_HEADER_OFFSET + SETUP_HEADER_SIZE]);

        let mut init_size = read_u32(data, INIT_SIZE_OFFSET)?;
        if init_size == 0 {
            init_size = u32::try_from(data.len() - setup_size).map_err(|_| {
                OmniError::InvalidConfig("bzImage protected kernel is too large".into())
            })?;
        }
        let code32_start = match read_u32(data, CODE32_START_OFFSET)? {
            0 => KERNEL_LOAD_ADDR as u32,
            value => value,
        };
        let initrd_addr_max = match read_u32(data, INITRD_ADDR_MAX_OFFSET)? {
            0 => DEFAULT_INITRD_ADDR_MAX,
            value => value,
        };
        let cmdline_size = match read_u32(data, CMDLINE_SIZE_OFFSET)? {
            0 => DEFAULT_CMDLINE_SIZE,
            value => value,
        };

        Ok(Self {
            data,
            setup_size,
            init_size,
            code32_start,
            initrd_addr_max,
            cmdline_size,
            header,
        })
    }

    /// Load the kernel, boot params, command line and initrd into `cpu` and
    /// configure the vCPU for the 32-bit boot protocol.
    pub fn load(&self, cpu: &mut KvmCpu, options: &BzImageOptions<'_>) -> OmniResult<BzImageBoot> {
        let memory = cpu.memory_size() as u64;
        let protected = &self.data[self.setup_size..];
        let kernel_extent = (self.init_size as u64).max(protected.len() as u64);
        let kernel_end = KERNEL_LOAD_ADDR
            .checked_add(kernel_extent)
            .ok_or_else(|| OmniError::InvalidConfig("kernel extent overflows".into()))?;
        if kernel_end > memory {
            return Err(OmniError::InvalidConfig(format!(
                "bzImage needs {kernel_end:#x} bytes of guest memory, only {memory:#x} available"
            )));
        }

        let entry = self.code32_start as u64;
        if entry != KERNEL_LOAD_ADDR {
            return Err(OmniError::InvalidConfig(format!(
                "unsupported code32_start {entry:#x} (expected {KERNEL_LOAD_ADDR:#x})"
            )));
        }

        let cmdline = options.cmdline.as_bytes();
        if cmdline.len() + 1 > self.cmdline_size as usize {
            return Err(OmniError::InvalidConfig(format!(
                "command line is {} bytes but the kernel allows {}",
                cmdline.len() + 1,
                self.cmdline_size
            )));
        }
        if CMDLINE_ADDR + cmdline.len() as u64 + 1 > KERNEL_LOAD_ADDR {
            return Err(OmniError::InvalidConfig(
                "command line does not fit below the kernel".into(),
            ));
        }

        let initrd = match options.initrd {
            Some(initrd) if !initrd.is_empty() => {
                let size = initrd.len() as u64;
                if size > u32::MAX as u64 {
                    return Err(OmniError::InvalidConfig("initrd is too large".into()));
                }
                let max_addr = (self.initrd_addr_max as u64).min(memory);
                if max_addr < size {
                    return Err(OmniError::InvalidConfig(
                        "initrd does not fit in guest memory".into(),
                    ));
                }
                let addr = (max_addr - size) & !0xfff;
                if addr < kernel_end {
                    return Err(OmniError::InvalidConfig(format!(
                        "initrd {addr:#x}..{:#x} overlaps the kernel/decompression area ending at {kernel_end:#x}",
                        addr + size
                    )));
                }
                Some((addr, size))
            }
            _ => None,
        };

        let mut boot_params = vec![0u8; BOOT_PARAMS_SIZE];
        boot_params[SETUP_HEADER_OFFSET..SETUP_HEADER_OFFSET + SETUP_HEADER_SIZE]
            .copy_from_slice(&self.header);
        boot_params[TYPE_OF_LOADER_OFFSET] = 0xff;
        boot_params[LOADFLAGS_OFFSET] = (boot_params[LOADFLAGS_OFFSET] & !KASLR_FLAG) | LOADED_HIGH;
        put_u32(&mut boot_params, CODE32_START_OFFSET, entry as u32);
        put_u32(&mut boot_params, CMD_LINE_PTR_OFFSET, CMDLINE_ADDR as u32);
        if let Some((addr, size)) = initrd {
            put_u32(&mut boot_params, RAMDISK_IMAGE_OFFSET, addr as u32);
            put_u32(&mut boot_params, RAMDISK_SIZE_OFFSET, size as u32);
        }
        if options.acpi {
            let rsdp = crate::acpi::install(cpu, options.cpu_count, options.viot_iommu_bdf)?;
            boot_params[ACPI_RSDP_ADDR_OFFSET..ACPI_RSDP_ADDR_OFFSET + 8]
                .copy_from_slice(&rsdp.to_le_bytes());
        }

        let e820 = [
            (0u64, 0x9fc00u64, E820_RAM),
            (0x9fc00, 0x100000 - 0x9fc00, E820_RESERVED),
            (0x100000, memory - 0x100000, E820_RAM),
            (ECAM_BASE, ECAM_SIZE, E820_RESERVED),
        ];
        boot_params[E820_ENTRIES_OFFSET] = e820.len() as u8;
        for (index, (addr, size, kind)) in e820.iter().enumerate() {
            let offset = E820_TABLE_OFFSET + index * 20;
            boot_params[offset..offset + 8].copy_from_slice(&addr.to_le_bytes());
            boot_params[offset + 8..offset + 16].copy_from_slice(&size.to_le_bytes());
            boot_params[offset + 16..offset + 20].copy_from_slice(&kind.to_le_bytes());
        }

        cpu.load(KERNEL_LOAD_ADDR, protected)?;
        let mut cmdline_buf = cmdline.to_vec();
        cmdline_buf.push(0);
        cpu.load(CMDLINE_ADDR, &cmdline_buf)?;
        if let (Some((addr, _)), Some(initrd)) = (initrd, options.initrd) {
            cpu.load(addr, initrd)?;
        }
        cpu.load(BOOT_PARAMS_ADDR, &boot_params)?;
        cpu.boot_bzimage(BOOT_PARAMS_ADDR, entry)?;

        Ok(BzImageBoot {
            entry,
            boot_params: BOOT_PARAMS_ADDR,
            cmdline: CMDLINE_ADDR,
            initrd,
        })
    }
}
