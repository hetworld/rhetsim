//! K230 media pipeline models: CSI/VI, ISP and the DeWarp/VSE frame writer.
//!
//! The units are functional register files.  The VSE additionally observes
//! the output-channel buffer programming and writes deterministic synthetic
//! frames into the programmed VB buffers, raising the frame-done interrupt
//! the kernel uses to enqueue them.

pub mod csi;
pub mod dsi;
pub mod frame;
pub mod isp;
pub mod regfile;
pub mod vse;

pub use csi::K230Csi;
pub use dsi::K230Dsi;
pub use isp::K230Isp;
pub use vse::K230Vse;

pub fn register() {}
