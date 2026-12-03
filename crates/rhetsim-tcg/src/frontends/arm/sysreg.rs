//! AArch64 system-register encodings shared by the ARM frontend and CPU.

pub const SYSREG_NZCV: u16 = 0xDA10;
pub const SYSREG_DAIF: u16 = 0xDA11;
pub const SYSREG_VBAR_EL1: u16 = 0xC600;
pub const SYSREG_ELR_EL1: u16 = 0xC201;
pub const SYSREG_SPSR_EL1: u16 = 0xC200;
pub const SYSREG_ICC_IAR1: u16 = 0xC660;
pub const SYSREG_ICC_PMR: u16 = 0xC230;
pub const SYSREG_ICC_EOIR1: u16 = 0xC661;
pub const SYSREG_ICC_BPR1: u16 = 0xC663;
pub const SYSREG_ICC_IGRPEN1: u16 = 0xC667;
