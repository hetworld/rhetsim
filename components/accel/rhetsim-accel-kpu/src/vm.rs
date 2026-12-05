//! Functional interpreter core for the K230 KPU (GNNE) program.
//!
//! Semantics follow the vendor C-model (`nncase.simulator.k230.sc`) for the
//! instructions implemented here:
//!
//! - `g_gp_reg` is a 32-entry `u32` file; writes to `x0` are discarded.
//! - 32-bit instructions advance `pc` by 4, 16-bit instructions by 2.
//! - Branch and `JAL` targets are `pc + sign_extend(offset)`; `JALR` targets
//!   `gpr[rs] + sign_extend(offset12)`. `JAL`/`JALR` link `pc + 4`.
//! - `ADDI` sign-extends its 12-bit immediate; `LUI`/`AUIPC` shift the
//!   20-bit immediate left by 12.
//! - Shape registers pack `(n << 48) | (c << 32) | (h << 16) | w` from GPRs.
//! - `MMU_CONF` records the `(start, depth)` pair per MMU id; `MMU_SETID`
//!   replaces the bank nibble of a GPR address.
//! - CCR instructions are ordering annotations in the hardware; the C-model
//!   treats them as no-ops, and so does this interpreter (they are recorded
//!   for observability only).
//!
//! Compute instructions (L2/DM/PU/MFU/AI2D/ACT) are not implemented yet and
//! return [`Fault::Unsupported`], so a program that reaches one stops with a
//! diagnosable fault instead of hanging.

use crate::isa::{self, Decoded};
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::error::OmniError;
use std::fmt;

/// GP register index of the zero register.
const ZERO: usize = 0;

/// MMU item recorded by `MMU_CONF`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MmuItem {
    /// Start address (one 8-byte unit per count in the C-model dump path).
    pub start: u32,
    /// Depth in 8-byte units.
    pub depth: u32,
}

/// Why the program stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// `END` executed.
    End { pc: u32, steps: u64 },
    /// `INTR` executed; `num` is the value of the register operand.
    Interrupt { pc: u32, num: u32, steps: u64 },
    /// The program counter left `[start, end]`.
    PcOutOfRange { pc: u32, steps: u64 },
    /// The instruction budget was exhausted.
    StepLimit { pc: u32, steps: u64 },
}

impl Stop {
    /// Program counter at the stop point.
    pub fn pc(&self) -> u32 {
        match self {
            Stop::End { pc, .. }
            | Stop::Interrupt { pc, .. }
            | Stop::PcOutOfRange { pc, .. }
            | Stop::StepLimit { pc, .. } => *pc,
        }
    }

    /// Number of executed instructions.
    pub fn steps(&self) -> u64 {
        match self {
            Stop::End { steps, .. }
            | Stop::Interrupt { steps, .. }
            | Stop::PcOutOfRange { steps, .. }
            | Stop::StepLimit { steps, .. } => *steps,
        }
    }
}

/// A program fault. Faults never panic and never hang the caller.
#[derive(Debug)]
pub enum Fault {
    /// Instruction fetch or data access failed on the memory bus.
    Memory { pc: u32, error: OmniError },
    /// The opcode is not in the ISA table.
    UnknownInstruction { pc: u32, opcode: u8 },
    /// The instruction is decoded but its execution is not modeled yet.
    Unsupported { pc: u32, mnemonic: &'static str },
    /// Signed or unsigned division/remainder by zero.
    DivideByZero { pc: u32, mnemonic: &'static str },
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fault::Memory { pc, error } => {
                write!(f, "memory fault at pc={pc:#010x}: {error}")
            }
            Fault::UnknownInstruction { pc, opcode } => {
                write!(f, "unknown opcode {opcode:#04x} at pc={pc:#010x}")
            }
            Fault::Unsupported { pc, mnemonic } => {
                write!(f, "unsupported instruction {mnemonic} at pc={pc:#010x}")
            }
            Fault::DivideByZero { pc, mnemonic } => {
                write!(f, "division by zero ({mnemonic}) at pc={pc:#010x}")
            }
        }
    }
}

impl std::error::Error for Fault {}

/// Interpreted GNNE machine state.
pub struct Vm<'a> {
    bus: &'a MemBus,
    initiator: u32,
    gpr: [u32; 32],
    shape: [u64; 8],
    ccr: [u32; 32],
    ccr_count: u32,
    mmu: [MmuItem; 16],
    pc: u32,
}

impl<'a> Vm<'a> {
    /// Create a VM that accesses memory through `bus` as `initiator`.
    pub fn new(bus: &'a MemBus, initiator: u32) -> Self {
        Self {
            bus,
            initiator,
            gpr: [0; 32],
            shape: [0; 8],
            ccr: [0; 32],
            ccr_count: 0,
            mmu: [MmuItem::default(); 16],
            pc: 0,
        }
    }

    /// Current program counter.
    pub fn pc(&self) -> u32 {
        self.pc
    }

    /// Read a GPR (`x0` is always zero).
    pub fn gpr(&self, index: usize) -> u32 {
        self.gpr[index.min(31)]
    }

    /// Write a GPR (`x0` writes are discarded).
    pub fn set_gpr(&mut self, index: usize, value: u32) {
        let index = index.min(31);
        if index != ZERO {
            self.gpr[index] = value;
        }
    }

    /// Shape register value (packed `n/c/h/w`).
    pub fn shape(&self, index: usize) -> u64 {
        self.shape[index.min(7)]
    }

    /// MMU item recorded by `MMU_CONF`.
    pub fn mmu(&self, index: usize) -> MmuItem {
        self.mmu[index.min(15)]
    }

    /// CCR value (`CCR_SET`/`CCR_CLR` bookkeeping).
    pub fn ccr(&self, index: usize) -> u32 {
        self.ccr[index.min(31)]
    }

    /// Number of CCRs declared by the last `CCR_DECL`.
    pub fn ccr_count(&self) -> u32 {
        self.ccr_count
    }

    /// Run the program at `[start_pc, end_pc]` (both inclusive, byte
    /// addresses) until it stops, faults, or `max_steps` instructions have
    /// executed.
    pub fn run(&mut self, start_pc: u32, end_pc: u32, max_steps: u64) -> Result<Stop, Fault> {
        self.pc = start_pc;
        let mut steps = 0u64;
        loop {
            if steps >= max_steps {
                return Ok(Stop::StepLimit { pc: self.pc, steps });
            }
            if self.pc < start_pc || self.pc > end_pc {
                return Ok(Stop::PcOutOfRange { pc: self.pc, steps });
            }
            let (insn, used) = self.fetch(self.pc)?;
            steps += 1;
            if let Some(stop) = self.execute(&insn, used, steps)? {
                return Ok(stop);
            }
        }
    }

    fn fetch(&self, pc: u32) -> Result<(Decoded, usize), Fault> {
        let half = self.read_u16(pc)?;
        let opcode = (half & 0x7f) as u8;
        let len = if isa::is_16bit(opcode) { 2 } else { 4 };
        let bytes = self.read_mem(pc, len)?;
        isa::decode(&bytes, 0).ok_or(Fault::UnknownInstruction { pc, opcode })
    }

    fn read_mem(&self, addr: u32, len: usize) -> Result<Vec<u8>, Fault> {
        self.bus
            .read_bytes(u64::from(addr), len, self.initiator)
            .map_err(|error| Fault::Memory { pc: self.pc, error })
    }

    fn read_u16(&self, addr: u32) -> Result<u16, Fault> {
        let bytes = self.read_mem(addr, 2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn read_u32(&self, addr: u32) -> Result<u32, Fault> {
        let bytes = self.read_mem(addr, 4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn write_mem(&self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        self.bus
            .write_bytes(u64::from(addr), data, self.initiator)
            .map_err(|error| Fault::Memory { pc: self.pc, error })
    }

    /// Field value by name; 0 when the instruction has no such field, so
    /// callers can extract fields shared by several formats without
    /// branching.
    fn value(&self, insn: &Decoded, name: &str) -> u32 {
        insn.value(name).unwrap_or(0)
    }

    /// Execute one decoded instruction. Returns a stop reason when the
    /// instruction ends the program, otherwise advances `pc`.
    fn execute(&mut self, insn: &Decoded, used: usize, steps: u64) -> Result<Option<Stop>, Fault> {
        let pc = self.pc;
        let next = pc.wrapping_add(used as u32);
        let rd = self.value(insn, "rd") as usize;
        let rs = self.value(insn, "rs") as usize;
        let rs1 = self.value(insn, "rs1") as usize;
        let rs2 = self.value(insn, "rs2") as usize;
        let off12 = sign_extend(self.value(insn, "offset"), 12);
        let imm12 = sign_extend(self.value(insn, "imm"), 12);

        let mut pc_next = next;
        match insn.mnemonic() {
            "LUI" => self.set_gpr(rd, self.value(insn, "imm") << 12),
            "AUIPC" => self.set_gpr(rd, pc.wrapping_add(self.value(insn, "imm") << 12)),
            "ADDI" => self.set_gpr(rd, self.gpr(rs).wrapping_add(imm12)),
            "ADD" => self.set_gpr(rd, self.gpr(rs1).wrapping_add(self.gpr(rs2))),
            "SUB" => self.set_gpr(rd, self.gpr(rs1).wrapping_sub(self.gpr(rs2))),
            "MUL" => self.set_gpr(rd, self.gpr(rs1).wrapping_mul(self.gpr(rs2))),
            "DIV" => {
                let a = self.gpr(rs1) as i32;
                let b = self.gpr(rs2) as i32;
                if b == 0 {
                    return Err(Fault::DivideByZero {
                        pc,
                        mnemonic: "DIV",
                    });
                }
                self.set_gpr(rd, a.wrapping_div(b) as u32);
            }
            "DIVU" => {
                let a = self.gpr(rs1);
                let b = self.gpr(rs2);
                if b == 0 {
                    return Err(Fault::DivideByZero {
                        pc,
                        mnemonic: "DIVU",
                    });
                }
                self.set_gpr(rd, a / b);
            }
            "REM" => {
                let a = self.gpr(rs1) as i32;
                let b = self.gpr(rs2) as i32;
                if b == 0 {
                    return Err(Fault::DivideByZero {
                        pc,
                        mnemonic: "REM",
                    });
                }
                self.set_gpr(rd, a.wrapping_rem(b) as u32);
            }
            "REMU" => {
                let a = self.gpr(rs1);
                let b = self.gpr(rs2);
                if b == 0 {
                    return Err(Fault::DivideByZero {
                        pc,
                        mnemonic: "REMU",
                    });
                }
                self.set_gpr(rd, a % b);
            }
            "LB" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = self.read_mem(addr, 1)?[0] as i8 as i32 as u32;
                self.set_gpr(rd, value);
            }
            "LBU" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.set_gpr(rd, u32::from(self.read_mem(addr, 1)?[0]));
            }
            "LH" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.read_mem(addr, 2)?;
                let value = i16::from_le_bytes([bytes[0], bytes[1]]) as i32 as u32;
                self.set_gpr(rd, value);
            }
            "LHU" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.read_mem(addr, 2)?;
                self.set_gpr(rd, u32::from(u16::from_le_bytes([bytes[0], bytes[1]])));
            }
            "LW" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.set_gpr(rd, self.read_u32(addr)?);
            }
            "SB" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.write_mem(addr, &[(self.gpr(rd) & 0xff) as u8])?;
            }
            "SH" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = (self.gpr(rd) & 0xffff) as u16;
                self.write_mem(addr, &value.to_le_bytes())?;
            }
            "SW" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.write_mem(addr, &self.gpr(rd).to_le_bytes())?;
            }
            "BEQ" => {
                if self.gpr(rs1) == self.gpr(rs2) {
                    pc_next = pc.wrapping_add(off12);
                }
            }
            "BNE" => {
                if self.gpr(rs1) != self.gpr(rs2) {
                    pc_next = pc.wrapping_add(off12);
                }
            }
            "BLT" => {
                if (self.gpr(rs1) as i32) < (self.gpr(rs2) as i32) {
                    pc_next = pc.wrapping_add(off12);
                }
            }
            "BLTU" => {
                if self.gpr(rs1) < self.gpr(rs2) {
                    pc_next = pc.wrapping_add(off12);
                }
            }
            "BGE" => {
                if (self.gpr(rs1) as i32) >= (self.gpr(rs2) as i32) {
                    pc_next = pc.wrapping_add(off12);
                }
            }
            "BGEU" => {
                if self.gpr(rs1) >= self.gpr(rs2) {
                    pc_next = pc.wrapping_add(off12);
                }
            }
            "JAL" => {
                let target = pc.wrapping_add(sign_extend(self.value(insn, "offset"), 20));
                self.set_gpr(rd, next);
                pc_next = target;
            }
            "JALR" => {
                let target = self.gpr(rs).wrapping_add(off12);
                self.set_gpr(rd, next);
                pc_next = target;
            }
            "END" => return Ok(Some(Stop::End { pc, steps })),
            "INTR" => {
                let num = self.gpr(rs);
                return Ok(Some(Stop::Interrupt { pc, num, steps }));
            }
            "FENCE" | "FENCE_I" => {}
            "CCR_DECL" => self.ccr_count = self.gpr(self.value(insn, "rnum") as usize),
            "CCR_SET" => {
                let ccr = self.value(insn, "ccr") as usize;
                let value = self.value(insn, "value");
                if let Some(slot) = self.ccr.get_mut(ccr) {
                    *slot = value;
                }
            }
            "CCR_CLR" => {
                let ccr = self.value(insn, "ccr") as usize;
                if let Some(slot) = self.ccr.get_mut(ccr) {
                    *slot = slot.saturating_sub(1);
                }
            }
            "SS_PACK_SHAPE" => {
                let rss = self.value(insn, "rss") as usize;
                let packed = (u64::from(self.gpr(self.value(insn, "rn") as usize)) << 48)
                    | (u64::from(self.gpr(self.value(insn, "rc") as usize)) << 32)
                    | (u64::from(self.gpr(self.value(insn, "rh") as usize)) << 16)
                    | u64::from(self.gpr(self.value(insn, "rw") as usize));
                if let Some(slot) = self.shape.get_mut(rss) {
                    *slot = packed;
                }
            }
            "SS_PACK_STRIDE" => {
                let rss = self.value(insn, "rss") as usize;
                let packed = (u64::from(self.gpr(self.value(insn, "rn") as usize)) << 48)
                    | (u64::from(self.gpr(self.value(insn, "rc") as usize)) << 32)
                    | (u64::from(self.gpr(self.value(insn, "rh") as usize)) << 16);
                if let Some(slot) = self.shape.get_mut(rss) {
                    *slot = packed;
                }
            }
            "MMU_CONF" => {
                let mmu_id = self.value(insn, "mmu_id") as usize;
                let item = MmuItem {
                    start: self.gpr(self.value(insn, "rstart") as usize),
                    depth: self.gpr(self.value(insn, "rdepth") as usize),
                };
                if let Some(slot) = self.mmu.get_mut(mmu_id) {
                    *slot = item;
                }
            }
            "MMU_SETID" => {
                let mmu_id = self.value(insn, "mmu_id") as usize;
                let bank = (mmu_id as u32 & 0xf) << 28;
                self.set_gpr(rd, bank | (self.gpr(rd) & 0x0fff_ffff));
            }
            "EXTRW"
            | "EXTRAW"
            | "L2_LOAD"
            | "L2_STORE"
            | "L2_LOAD_CONF"
            | "L2_LOAD_W"
            | "L2_LOAD_W_CONF"
            | "L2_STORE_CONF"
            | "DM_CONF_BROADCAST"
            | "DM_LOAD_L1_CONF"
            | "DM_LOAD_W_CONF"
            | "DM_LOAD_W_CONF2"
            | "DM_LOAD_W_CONF_DEQ"
            | "DM_STORE_OF_CONF"
            | "DM_LOAD_L1"
            | "DM_LOAD_W"
            | "DM_LOAD_ACT0"
            | "DM_STORE_OF"
            | "PU_COMPUTE_CONF"
            | "PU_FETCHIF_CONF1"
            | "PU_FETCHIF_CONF2"
            | "PU_FETCHIF_CONF3"
            | "PU_FETCHIF_CONF4"
            | "PU_FETCHIF_CONF_DEQ"
            | "PU_W_CONF"
            | "PU_OF_CONF1"
            | "PU_OF_CONF2"
            | "PU_COMPUTE"
            | "PU_FORWARD_PSUM"
            | "PU_PDP0_MODE_CONF"
            | "PU_PDP0_FETCHIF_CONF1"
            | "PU_PDP0_FETCHIF_CONF2"
            | "PU_PDP0_FETCHIF_CONF3"
            | "PU_PDP0_FETCHIF_CONF4"
            | "PU_PDP0_CONF_DEQ"
            | "PU_PDP0_W_CONF"
            | "PU_PDP0_OF_CONF"
            | "PU_PDP0_COMPUTE"
            | "ACT0_SRC1_CONF"
            | "ACT0_COMPUTE"
            | "MFU_ACT1_CONF"
            | "MFU_ACT1_CONF_DEQ"
            | "MFU_ACT1_CONF_DEST"
            | "MFU_ACT1_CONF_QUANT"
            | "MFU_ACT1_CONF_SRC1"
            | "MFU_ACT1_CONF_SRC2"
            | "MFU_ACT1_CONF_STRIDE"
            | "MFU_PDP1_CONF1"
            | "MFU_PDP1_CONF2"
            | "MFU_PDP1_CONF3"
            | "MFU_PDP1_CONF4"
            | "MFU_PDP1_CONF_DEQ"
            | "MFU_PDP1_CONF_QUANT"
            | "MFU_TRANSPOSE_CONF"
            | "MFU_MEMCPY"
            | "MFU_MEMSET"
            | "MFU_TRANSPOSE"
            | "MFU_PDP1_COMPUTE"
            | "MFU_ACT1_COMPUTE"
            | "AI2D_COMPUTE" => {
                return Err(Fault::Unsupported {
                    pc,
                    mnemonic: insn.mnemonic(),
                });
            }
            other => {
                return Err(Fault::Unsupported {
                    pc,
                    mnemonic: other,
                });
            }
        }
        self.pc = pc_next;
        Ok(None)
    }
}

/// Sign-extend the low `bits` of `value`.
fn sign_extend(value: u32, bits: u32) -> u32 {
    let shift = 32 - bits;
    (((value << shift) as i32) >> shift) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::isa::{selector_field, INSTRUCTIONS};
    use rhetsim_core::error::OmniResult;
    use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
    use std::sync::{Arc, RwLock};

    const BASE: u32 = 0x1000;
    const RAM_SIZE: usize = 0x3000;

    struct TestRam {
        base: u64,
        data: RwLock<Vec<u8>>,
    }

    impl TestRam {
        fn new(base: u64, size: usize) -> Self {
            Self {
                base,
                data: RwLock::new(vec![0u8; size]),
            }
        }
    }

    impl MemTarget for TestRam {
        fn target_id(&self) -> u32 {
            0
        }

        fn base(&self) -> u64 {
            self.base
        }

        fn size(&self) -> u64 {
            self.data.read().expect("test ram").len() as u64
        }

        fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
            let data = self.data.read().expect("test ram");
            let start = offset as usize;
            let mut value = 0u64;
            for i in 0..size as usize {
                let byte = data
                    .get(start + i)
                    .copied()
                    .ok_or(OmniError::AddressNotMapped(self.base + offset))?;
                value |= u64::from(byte) << (i * 8);
            }
            let mask = match size {
                MemAccessSize::U8 => 0xff,
                MemAccessSize::U16 => 0xffff,
                MemAccessSize::U32 => 0xffff_ffff,
                _ => u64::MAX,
            };
            Ok(value & mask)
        }

        fn write(&self, offset: u64, size: MemAccessSize, val: u64) -> OmniResult<()> {
            let mut data = self.data.write().expect("test ram");
            let start = offset as usize;
            for i in 0..size as usize {
                let byte = data
                    .get_mut(start + i)
                    .ok_or(OmniError::AddressNotMapped(self.base + offset))?;
                *byte = (val >> (i * 8)) as u8;
            }
            Ok(())
        }
    }

    /// Encode one instruction with the ISA table. Fields not given are zero
    /// (the selector field falls back to the class selector).
    fn encode(mnemonic: &str, fields: &[(&str, u32)]) -> Vec<u8> {
        let def = INSTRUCTIONS
            .iter()
            .find(|d| d.mnemonic == mnemonic)
            .unwrap_or_else(|| panic!("no instruction {mnemonic}"));
        let selector_name = selector_field(def.opcode);
        let mut raw = u32::from(def.opcode);
        let mut shift = 7u32;
        for field in def.fields {
            let provided = fields
                .iter()
                .find(|(name, _)| *name == field.name)
                .map(|(_, value)| *value);
            let value = match provided {
                Some(value) => value,
                None if Some(field.name) == selector_name => def.selector.unwrap_or(0),
                None => 0,
            };
            let mask = if field.width >= 32 {
                u32::MAX
            } else {
                (1u32 << field.width) - 1
            };
            raw |= (value & mask) << shift;
            shift += u32::from(field.width);
        }
        if def.bits == 16 {
            (raw as u16).to_le_bytes().to_vec()
        } else {
            raw.to_le_bytes().to_vec()
        }
    }

    struct Program {
        bytes: Vec<u8>,
    }

    impl Program {
        fn new() -> Self {
            Self { bytes: Vec::new() }
        }

        fn at(&self) -> u32 {
            BASE + self.bytes.len() as u32
        }

        fn push(&mut self, mnemonic: &str, fields: &[(&str, u32)]) -> &mut Self {
            self.bytes.extend(encode(mnemonic, fields));
            self
        }

        /// 12-bit PC-relative offset from the next pushed instruction to
        /// `target`.
        fn branch_to(&self, target: u32) -> u32 {
            (target as i64 - self.at() as i64) as u32 & 0xfff
        }
    }

    fn with_vm(
        program: &Program,
        max_steps: u64,
        check: impl FnOnce(&mut Vm<'_>, &MemBus, Result<Stop, Fault>),
    ) {
        let mut bus = MemBus::new("vm-test");
        let ram = Arc::new(TestRam::new(u64::from(BASE), RAM_SIZE));
        bus.map(ram, u64::from(BASE), MemAttrs::rw(), None)
            .expect("map test ram");
        bus.write_bytes(u64::from(BASE), &program.bytes, 2)
            .expect("program image");
        let mut vm = Vm::new(&bus, 2);
        let result = vm.run(BASE, BASE + program.bytes.len() as u32 - 1, max_steps);
        check(&mut vm, &bus, result);
    }

    fn expect_end(result: &Result<Stop, Fault>) {
        match result {
            Ok(Stop::End { .. }) => {}
            other => panic!("expected END, got {other:?}"),
        }
    }

    #[test]
    fn scalar_alu_and_upper_immediates() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 16)])
            .push("LUI", &[("rd", 2), ("imm", 2)])
            .push("AUIPC", &[("rd", 3), ("imm", 0)])
            .push("ADD", &[("rd", 4), ("rs1", 1), ("rs2", 2)])
            .push("ADDI", &[("rd", 5), ("rs", 0), ("imm", 0xffc)])
            .push("SUB", &[("rd", 6), ("rs1", 5), ("rs2", 1)])
            .push("MUL", &[("rd", 7), ("rs1", 1), ("rs2", 2)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            assert_eq!(vm.gpr(1), 16);
            assert_eq!(vm.gpr(2), 0x2000);
            assert_eq!(vm.gpr(3), BASE + 8);
            assert_eq!(vm.gpr(4), 0x2010);
            assert_eq!(vm.gpr(5), 0xffff_fffc);
            assert_eq!(vm.gpr(6), 0xffff_ffec);
            assert_eq!(vm.gpr(7), 0x2_0000);
            assert_eq!(vm.gpr(0), 0, "x0 stays zero");
        });
    }

    #[test]
    fn div_rem_signed_and_unsigned() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 0xff9)])
            .push("ADDI", &[("rd", 2), ("rs", 0), ("imm", 2)])
            .push("DIV", &[("rd", 3), ("rs1", 1), ("rs2", 2)])
            .push("REM", &[("rd", 4), ("rs1", 1), ("rs2", 2)])
            .push("DIVU", &[("rd", 5), ("rs1", 1), ("rs2", 2)])
            .push("REMU", &[("rd", 6), ("rs1", 1), ("rs2", 2)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            assert_eq!(vm.gpr(1), 0xffff_fff9);
            assert_eq!(vm.gpr(3), (-3i32) as u32);
            assert_eq!(vm.gpr(4), (-1i32) as u32);
            assert_eq!(vm.gpr(5), 0x7fff_fffc);
            assert_eq!(vm.gpr(6), 1);
        });
    }

    #[test]
    fn load_store_widths_and_sign_extension() {
        let mut program = Program::new();
        program
            .push("LUI", &[("rd", 1), ("imm", 2)])
            .push("ADDI", &[("rd", 2), ("rs", 0), ("imm", 0xfff)])
            .push("SW", &[("rd", 2), ("rs", 1), ("offset", 0)])
            .push("LB", &[("rd", 3), ("rs", 1), ("offset", 0)])
            .push("LBU", &[("rd", 4), ("rs", 1), ("offset", 0)])
            .push("LH", &[("rd", 5), ("rs", 1), ("offset", 0)])
            .push("LHU", &[("rd", 6), ("rs", 1), ("offset", 0)])
            .push("LW", &[("rd", 7), ("rs", 1), ("offset", 0)])
            .push("SB", &[("rd", 2), ("rs", 1), ("offset", 4)])
            .push("LB", &[("rd", 8), ("rs", 1), ("offset", 4)])
            .push("LBU", &[("rd", 9), ("rs", 1), ("offset", 4)])
            .push("SH", &[("rd", 2), ("rs", 1), ("offset", 6)])
            .push("LH", &[("rd", 10), ("rs", 1), ("offset", 6)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, bus, result| {
            expect_end(&result);
            // LUI x1, 2 -> 0x2000, which is inside the test RAM (0x1000+0x3000).
            assert_eq!(vm.gpr(1), 0x2000);
            assert_eq!(vm.gpr(3), 0xffff_ffff);
            assert_eq!(vm.gpr(4), 0xff);
            assert_eq!(vm.gpr(5), 0xffff_ffff);
            assert_eq!(vm.gpr(6), 0xffff);
            assert_eq!(vm.gpr(7), 0xffff_ffff);
            assert_eq!(vm.gpr(8), 0xffff_ffff);
            assert_eq!(vm.gpr(9), 0xff);
            assert_eq!(vm.gpr(10), 0xffff_ffff);
            let byte = bus.read(0x2004, MemAccessSize::U8, 2).expect("byte");
            assert_eq!(byte, 0xff);
            let half = bus.read(0x2006, MemAccessSize::U16, 2).expect("half");
            assert_eq!(half, 0xffff);
        });
    }

    #[test]
    fn branch_loop_and_unsigned_compares() {
        let mut program = Program::new();
        // ADDI x10, x0, 3
        program.push("ADDI", &[("rd", 10), ("rs", 0), ("imm", 3)]);
        // loop: ADDI x10, x10, -1
        let loop_pc = program.at();
        program.push("ADDI", &[("rd", 10), ("rs", 10), ("imm", 0xfff)]);
        let offset = program.branch_to(loop_pc);
        program.push("BNE", &[("rs1", 10), ("rs2", 0), ("offset", offset)]);
        program.push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            assert_eq!(vm.gpr(10), 0);
        });
    }

    #[test]
    fn signed_and_unsigned_branches() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 0xfff)])
            .push("ADDI", &[("rd", 2), ("rs", 0), ("imm", 1)]);
        // BLT x1, x2, +8 -> taken for -1 < 1 (skip the body to BGEU)
        let blt_target = program.at() + 8;
        let offset = program.branch_to(blt_target);
        program
            .push("BLT", &[("rs1", 1), ("rs2", 2), ("offset", offset)])
            .push("ADDI", &[("rd", 3), ("rs", 0), ("imm", 1)]);
        // BGEU x1, x2, +8 -> taken for 0xffffffff >= 1 (skip the body to END)
        let bgeu_target = program.at() + 8;
        let offset = program.branch_to(bgeu_target);
        program
            .push("BGEU", &[("rs1", 1), ("rs2", 2), ("offset", offset)])
            .push("ADDI", &[("rd", 4), ("rs", 0), ("imm", 1)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            assert_eq!(vm.gpr(3), 0, "BLT must skip the body");
            assert_eq!(vm.gpr(4), 0, "BGEU must skip the body");
        });
    }

    #[test]
    fn jal_and_jalr_link_and_jump() {
        let mut program = Program::new();
        // JAL x1, +12 -> 0x100c
        let target = program.at() + 12;
        let offset = program.branch_to(target);
        program
            .push("JAL", &[("rd", 1), ("offset", offset)])
            .push("ADDI", &[("rd", 2), ("rs", 0), ("imm", 1)])
            .push("ADDI", &[("rd", 5), ("rs", 0), ("imm", 2)])
            .push("LUI", &[("rd", 8), ("imm", 1)])
            .push("ADDI", &[("rd", 8), ("rs", 8), ("imm", 0x1c)])
            .push("JALR", &[("rd", 9), ("rs", 8), ("offset", 0)])
            .push("ADDI", &[("rd", 10), ("rs", 0), ("imm", 3)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            assert_eq!(vm.gpr(1), BASE + 4, "JAL links pc + 4");
            assert_eq!(vm.gpr(2), 0);
            assert_eq!(vm.gpr(5), 0);
            assert_eq!(vm.gpr(8), BASE + 0x1c);
            assert_eq!(vm.gpr(9), BASE + 0x18, "JALR links pc + 4");
            assert_eq!(vm.gpr(10), 0, "JALR must skip the body");
        });
    }

    #[test]
    fn divide_by_zero_faults_instead_of_panicking() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 1)])
            .push("DIVU", &[("rd", 2), ("rs1", 1), ("rs2", 0)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |_, _, result| match result {
            Err(Fault::DivideByZero { mnemonic, .. }) => assert_eq!(mnemonic, "DIVU"),
            other => panic!("expected DivideByZero, got {other:?}"),
        });
    }

    #[test]
    fn shape_mmu_ccr_and_pc_width() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 2)])
            .push("ADDI", &[("rd", 2), ("rs", 0), ("imm", 3)])
            .push("ADDI", &[("rd", 3), ("rs", 0), ("imm", 4)])
            .push("ADDI", &[("rd", 4), ("rs", 0), ("imm", 5)])
            .push(
                "SS_PACK_SHAPE",
                &[("rn", 1), ("rc", 2), ("rh", 3), ("rw", 4), ("rss", 1)],
            )
            .push(
                "SS_PACK_STRIDE",
                &[("rn", 1), ("rc", 2), ("rh", 3), ("rss", 2)],
            )
            .push("MMU_CONF", &[("rstart", 1), ("rdepth", 2), ("mmu_id", 3)])
            .push("ADDI", &[("rd", 5), ("rs", 0), ("imm", 0x123)])
            .push("MMU_SETID", &[("rd", 5), ("mmu_id", 7)])
            .push("CCR_DECL", &[("rnum", 1)])
            .push("CCR_SET", &[("ccr", 3), ("value", 9)])
            .push("CCR_CLR", &[("ccr", 3)])
            .push("FENCE", &[])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            assert_eq!(vm.shape(1), (2u64 << 48) | (3 << 32) | (4 << 16) | 5);
            assert_eq!(vm.shape(2), (2u64 << 48) | (3 << 32) | (4 << 16));
            assert_eq!(vm.mmu(3), MmuItem { start: 2, depth: 3 });
            assert_eq!(vm.gpr(5), 0x7000_0123);
            assert_eq!(vm.ccr_count(), 2);
            assert_eq!(vm.ccr(3), 8);
        });
    }

    #[test]
    fn compute_instructions_fault_as_unsupported() {
        let mut program = Program::new();
        program.push(
            "L2_LOAD",
            &[("raddr_d", 16), ("raddr_s", 15), ("rshape", 2)],
        );
        with_vm(&program, 100, |_, _, result| match result {
            Err(Fault::Unsupported { mnemonic, .. }) => assert_eq!(mnemonic, "L2_LOAD"),
            other => panic!("expected Unsupported, got {other:?}"),
        });
    }

    #[test]
    fn pc_out_of_range_and_step_limit() {
        // Program without END: fall off the end.
        let mut program = Program::new();
        program.push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 1)]);
        with_vm(&program, 100, |_, _, result| match result {
            Ok(Stop::PcOutOfRange { .. }) => {}
            other => panic!("expected PcOutOfRange, got {other:?}"),
        });

        // Infinite loop hits the step limit.
        let mut program = Program::new();
        let loop_pc = program.at();
        program.push("ADDI", &[("rd", 1), ("rs", 1), ("imm", 1)]);
        let offset = program.branch_to(loop_pc);
        program.push("BEQ", &[("rs1", 0), ("rs2", 0), ("offset", offset)]);
        with_vm(&program, 50, |_, _, result| match result {
            Ok(Stop::StepLimit { steps, .. }) => assert_eq!(steps, 50),
            other => panic!("expected StepLimit, got {other:?}"),
        });
    }

    #[test]
    fn interrupt_stop_carries_register_value() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 7), ("rs", 0), ("imm", 42)])
            .push("INTR", &[("rs", 7)])
            .push("END", &[("rs", 0)]);
        with_vm(&program, 100, |_, _, result| match result {
            Ok(Stop::Interrupt { num, .. }) => assert_eq!(num, 42),
            other => panic!("expected Interrupt, got {other:?}"),
        });
    }
}
