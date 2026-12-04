//! Minimal QEMU fw_cfg device (I/O port interface).
//!
//! OVMF probes selector 0 for the `"QEMU"` signature, reads the revision from
//! selector 1 and looks files up in the directory at selector 0x19. The ACPI
//! platform driver then downloads `etc/table-loader` and `etc/acpi/tables`
//! through the data port, patches the tables and installs them.

/// fw_cfg selector port (16-bit).
const SELECTOR_PORT: u16 = 0x510;
/// fw_cfg data port (8-bit, accessible with wider I/O too).
const DATA_PORT: u16 = 0x511;

const SIGNATURE: &[u8] = b"QEMU";
static REVISION: [u8; 4] = 1u32.to_be_bytes();
const FILE_DIR_SELECT: u16 = 0x0019;
const FIRST_FILE_SELECT: u16 = 0x0020;
const NAME_LEN: usize = 56;

pub(crate) struct FwCfgFile {
    name: String,
    select: u16,
    data: Vec<u8>,
}

/// A small fw_cfg item collection with the I/O register semantics.
pub(crate) struct FwCfg {
    files: Vec<FwCfgFile>,
    directory: Vec<u8>,
    selector: u16,
    offset: usize,
}

impl FwCfg {
    pub(crate) fn new() -> Self {
        Self {
            files: Vec::new(),
            directory: Vec::new(),
            selector: 0,
            offset: 0,
        }
    }

    /// Add a file; selectors are assigned in insertion order.
    pub(crate) fn add_file(&mut self, name: &str, data: Vec<u8>) {
        let select = FIRST_FILE_SELECT + self.files.len() as u16;
        self.files.push(FwCfgFile {
            name: name.to_string(),
            select,
            data,
        });
        self.rebuild_directory();
    }

    fn rebuild_directory(&mut self) {
        let mut directory = Vec::with_capacity(4 + self.files.len() * 64);
        // fw_cfg integers are big-endian on the wire.
        directory.extend_from_slice(&(self.files.len() as u32).to_be_bytes());
        for file in &self.files {
            directory.extend_from_slice(&(file.data.len() as u32).to_be_bytes());
            directory.extend_from_slice(&file.select.to_be_bytes());
            directory.extend_from_slice(&0u16.to_le_bytes());
            let mut name = [0u8; NAME_LEN];
            let bytes = file.name.as_bytes();
            let length = bytes.len().min(NAME_LEN - 1);
            name[..length].copy_from_slice(&bytes[..length]);
            directory.extend_from_slice(&name);
        }
        self.directory = directory;
    }

    fn select(&mut self, item: u16) {
        self.selector = item;
        self.offset = 0;
    }

    fn item(&self) -> &[u8] {
        match self.selector {
            0 => SIGNATURE,
            1 => &REVISION,
            FILE_DIR_SELECT => &self.directory,
            _ => self
                .files
                .iter()
                .find(|file| file.select == self.selector)
                .map(|file| file.data.as_slice())
                .unwrap_or(&[]),
        }
    }

    /// Handle an I/O read; returns false for unrelated ports.
    pub(crate) fn read(&mut self, port: u16, data: &mut [u8]) -> bool {
        match port {
            SELECTOR_PORT => {
                data.fill(0);
                true
            }
            DATA_PORT => {
                let start = self.offset;
                let bytes = self.item();
                for (index, byte) in data.iter_mut().enumerate() {
                    *byte = bytes.get(start + index).copied().unwrap_or(0);
                }
                self.offset = start + data.len();
                true
            }
            _ => false,
        }
    }

    /// Handle an I/O write; returns false for unrelated ports.
    pub(crate) fn write(&mut self, port: u16, data: &[u8]) -> bool {
        match port {
            SELECTOR_PORT => {
                let mut value = [0u8; 2];
                for (index, byte) in data.iter().take(2).enumerate() {
                    value[index] = *byte;
                }
                self.select(u16::from_le_bytes(value));
                true
            }
            DATA_PORT => {
                if let Some(file) = self
                    .files
                    .iter_mut()
                    .find(|file| file.select == self.selector)
                {
                    let end = self.offset + data.len();
                    if file.data.len() < end {
                        file.data.resize(end, 0);
                    }
                    file.data[self.offset..end].copy_from_slice(data);
                }
                self.offset += data.len();
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_revision_and_file_directory() {
        let mut fw = FwCfg::new();
        fw.add_file("etc/acpi/tables", vec![1, 2, 3, 4]);
        fw.add_file("etc/table-loader", vec![9, 8, 7]);

        let mut signature = [0u8; 4];
        assert!(fw.write(SELECTOR_PORT, &0u16.to_le_bytes()));
        assert!(fw.read(DATA_PORT, &mut signature));
        assert_eq!(&signature, b"QEMU");

        let mut revision = [0u8; 4];
        assert!(fw.write(SELECTOR_PORT, &1u16.to_le_bytes()));
        assert!(fw.read(DATA_PORT, &mut revision));
        assert_eq!(u32::from_be_bytes(revision), 1);

        assert!(fw.write(SELECTOR_PORT, &FILE_DIR_SELECT.to_le_bytes()));
        let mut directory = [0u8; 4 + 2 * 64];
        assert!(fw.read(DATA_PORT, &mut directory));
        assert_eq!(u32::from_be_bytes(directory[..4].try_into().unwrap()), 2);
        assert_eq!(&directory[4 + 8..4 + 8 + 15], b"etc/acpi/tables");
        assert_eq!(&directory[4 + 64 + 8..4 + 64 + 8 + 16], b"etc/table-loader");
    }
}
