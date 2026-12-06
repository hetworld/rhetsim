//! K230 low-speed glue: GPIO banks and the CMU/RMU/SYSCTL register file.
//!
//! Both blocks are functional register files.  The camera path only needs
//! reads to return the last write (or a plausible constant) and resets to be
//! accepted; GPIO output pins also read back through `DATA_INPUT`.

pub mod gpio;
pub mod regs;
pub mod sysctl;

pub use gpio::K230Gpio;
pub use regs::K230Regs;
pub use sysctl::K230Sysctl;

pub fn register() {}
