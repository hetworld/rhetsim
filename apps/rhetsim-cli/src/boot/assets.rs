//! Boot asset resolution: firmware, kernel, initrd, DTB and timebase.

use crate::cli::args::ParsedArgs;
use crate::*;
use rhetsim_manifest::BootDesc;
use std::path::Path;

/// Raw boot assets read once before the reboot loop.
pub(crate) struct BootAssets {
    pub(crate) firmware: Vec<u8>,
    pub(crate) kernel: Vec<u8>,
    pub(crate) dtb: Vec<u8>,
    pub(crate) initrd: Option<Vec<u8>>,
    pub(crate) timebase_hz: u64,
}

pub(crate) fn load_boot_assets(
    boot: &BootDesc,
    parsed: &ParsedArgs,
    manifest_dir: &Path,
) -> BootAssets {
    let fw_path = resolve_path(parsed, "--firmware", boot.firmware.as_deref(), manifest_dir);
    let kernel_path = resolve_path(parsed, "--kernel", boot.kernel.as_deref(), manifest_dir);
    let initrd_path = resolve_opt_path(parsed, "--initrd", boot.initrd.as_deref(), manifest_dir);
    let dtb_path = resolve_path(parsed, "--dtb", boot.dtb.as_deref(), manifest_dir);

    let fw_data = read_required(&fw_path, "firmware");
    let kernel_data = read_required(&kernel_path, "kernel");
    let dtb_data = read_required(&dtb_path, "DTB");
    // Scripted console timing and timed memory dumps are specified in guest
    // milliseconds; the guest converts mtime to time with the DTB timebase.
    let timebase_hz = Fdt::parse(&dtb_data)
        .ok()
        .and_then(|fdt| {
            fdt.find("/cpus")
                .and_then(|cpus| cpus.cells("timebase-frequency"))
                .and_then(|cells| cells.first().copied())
        })
        .filter(|hz| *hz != 0)
        .map(u64::from)
        .unwrap_or(TIMEBASE_HZ);
    let initrd_data = initrd_path.as_deref().map(|p| read_required(p, "initrd"));
    BootAssets {
        firmware: fw_data,
        kernel: kernel_data,
        dtb: dtb_data,
        initrd: initrd_data,
        timebase_hz,
    }
}
