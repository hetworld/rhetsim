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
    /// An L2 bank address is outside the modeled bank.
    L2OutOfRange { pc: u32, addr: u32, len: usize },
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
            Fault::L2OutOfRange { pc, addr, len } => {
                write!(
                    f,
                    "L2 access {addr:#010x}+{len} outside the bank at pc={pc:#010x}"
                )
            }
        }
    }
}

impl std::error::Error for Fault {}

/// Number of internal L2 banks selected by address bits [31:28].
pub const L2_BANKS: usize = 16;
/// Capacity of one L2 bank (the vendor C-model allocates 4 MiB per bank).
pub const L2_BANK_SIZE: usize = 4 << 20;

/// Per-dimension strides stored by `SS_PACK_STRIDE`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Strides {
    pub n: u32,
    pub c: u32,
    pub h: u32,
}

/// `L2_LOAD_CONF` / `L2_STORE_CONF` state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct L2Config {
    /// Destination strides (shape-register operands are element counts).
    pub stride_d: Strides,
    /// Source strides.
    pub stride_s: Strides,
    /// `L2_DATATYPE`: 0=i8, 1=fp16, 2=i16.
    pub l2_datatype: u8,
    /// `DDR_DATATYPE`: 0=i8, 1=fp16, 2=fp32, 3=i4, 4=i6, 5=i16.
    pub ddr_datatype: u8,
}

/// `L2_LOAD_W_CONF` state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct L2LoadWConfig {
    pub len_compressed: u32,
    pub len_decompressed: u32,
    pub l2_datatype: u8,
    pub ddr_datatype: u8,
    pub enable_decompress: bool,
}

/// PDP0 max-pool state (the post-conv pooling stage).
#[derive(Debug, Clone, Copy, Default)]
pub struct PdpState {
    pub kernel_h: u32,
    pub kernel_w: u32,
    pub stride_w: u32,
    pub stride_h: u32,
    pub pad_w: u32,
    pub pad_h: u32,
    pub in_shape: u64,
    pub out_shape: u64,
    pub params_addr: u32,
    pub shift: u32,
    pub mode: u32,
    pub store_addr: u32,
    pub store_datatype: u32,
    pub act0_datatype: u32,
}

/// Deferred conv/PU pipeline state built by the DM/PU/ACT0 config
/// instructions and executed by `PU_COMPUTE`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConvState {
    pub if_addr: u32,
    pub if_shape: u64,
    /// `DM_LOAD_L1_CONF.datatype`: 0 = u8, 2 = i16 (split low/high planes).
    pub if_datatype: u8,
    /// `PU_FETCHIF_CONF3.raddr_s`: byte offset of the fetched plane inside a
    /// channel (0 = low byte plane, 0x200 = high byte plane for i16 input).
    pub if_offset: u32,
    /// `PU_FETCHIF_CONF_DEQ.quant_type`: 1 = unsigned bytes, 2 = signed bytes.
    pub if_quant: u8,
    pub weights_addr: u32,
    pub bias_addr: u32,
    pub kernel_h: u32,
    pub kernel_w: u32,
    pub stride_w: u32,
    pub stride_h: u32,
    pub pad_w: u32,
    pub pad_h: u32,
    pub out_channels: u32,
    pub out_shape: u64,
    pub padded_h: u32,
    pub padded_w: u32,
    pub act0_addr: u32,
    pub act0_shift: u32,
    pub act0_datatype: u32,
    pub act0_target: u32,
    pub store_addr: u32,
    pub store_datatype: u32,
    pub pending_store_datatype: u32,
    pub dest_target: u32,
    pub load_psum: bool,
    pub clr_psum: bool,
    pub mode: u32,
    pub weight_group: u32,
}

/// `MFU_ACT1_*` configuration (only the linear-activation path is modeled).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MfuAct1Config {
    pub dest_len: u32,
    pub dest_shape: u64,
    pub quant_type: u8,
    pub quant_shift: u8,
    pub deq_type: [u8; 2],
    pub funct4: u8,
    pub is_by_channel: bool,
    pub is_16_segments: bool,
}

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
    l2: Vec<Vec<u8>>,
    l2_load_conf: L2Config,
    l2_store_conf: L2Config,
    l2_load_w_conf: L2LoadWConfig,
    mfu_act1: MfuAct1Config,
    conv: ConvState,
    pdp: PdpState,
    /// Raw per-element accumulators of the split-conv psum path (i32, as in
    /// the C-model) or quantized u8 values when ACT0 targets the psum.
    psum: Vec<i32>,
    psum_shape: Shape,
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
            l2: (0..L2_BANKS).map(|_| vec![0u8; L2_BANK_SIZE]).collect(),
            l2_load_conf: L2Config::default(),
            l2_store_conf: L2Config::default(),
            l2_load_w_conf: L2LoadWConfig::default(),
            mfu_act1: MfuAct1Config::default(),
            conv: ConvState::default(),
            pdp: PdpState::default(),
            psum: Vec::new(),
            psum_shape: Shape::default(),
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

    /// Read `len` bytes from the KPU's internal L2 at a banked address.
    /// Current raw psum buffer (i32 per element, row-major per channel).
    pub fn psum(&self) -> &[i32] {
        &self.psum
    }

    pub fn l2_read(&self, addr: u32, len: usize) -> Result<&[u8], Fault> {
        let bank = (addr >> 28) as usize;
        let offset = (addr & 0x0fff_ffff) as usize;
        let end = offset.checked_add(len).ok_or(Fault::L2OutOfRange {
            pc: self.pc,
            addr,
            len,
        })?;
        self.l2
            .get(bank)
            .and_then(|data| data.get(offset..end))
            .ok_or(Fault::L2OutOfRange {
                pc: self.pc,
                addr,
                len,
            })
    }

    /// Write bytes into the KPU internal (banked) memory.
    pub fn l2_write(&mut self, addr: u32, data: &[u8]) -> Result<(), Fault> {
        let bank = (addr >> 28) as usize;
        let offset = (addr & 0x0fff_ffff) as usize;
        let end = offset.checked_add(data.len()).ok_or(Fault::L2OutOfRange {
            pc: self.pc,
            addr,
            len: data.len(),
        })?;
        let slot = self
            .l2
            .get_mut(bank)
            .and_then(|bank| bank.get_mut(offset..end))
            .ok_or(Fault::L2OutOfRange {
                pc: self.pc,
                addr,
                len: data.len(),
            })?;
        slot.copy_from_slice(data);
        Ok(())
    }

    /// Transfer one tensor between DDR (through the bus) and the internal
    /// L2 banks using the `L2_LOAD_CONF`/`L2_STORE_CONF` stride and datatype
    /// rules.
    fn l2_transfer(
        &mut self,
        l2_addr: u32,
        ddr_addr: u32,
        shape: Shape,
        cfg: L2Config,
        load: bool,
    ) -> Result<(), Fault> {
        if shape.n == 0 || shape.c == 0 || shape.h == 0 || shape.w == 0 {
            return Ok(());
        }
        // The vendor C-model uses one-byte elements for i8 and two-byte
        // elements otherwise; f32->f16 loads read four-byte elements.
        let convert = cfg.l2_datatype == 1 && cfg.ddr_datatype == 2;
        let element = if cfg.l2_datatype == 0 { 1u32 } else { 2u32 };
        let src_element = if load && convert { 4 } else { element };
        let dst_element = if !load && convert { 4 } else { element };
        let row_bytes = shape.w * element;
        for n in 0..shape.n {
            for c in 0..shape.c {
                for h in 0..shape.h {
                    let src_off = n * cfg.stride_s.n + c * cfg.stride_s.c + h * cfg.stride_s.h;
                    let dst_off = n * cfg.stride_d.n + c * cfg.stride_d.c + h * cfg.stride_d.h;
                    if load && convert {
                        let src = u64::from(ddr_addr) + u64::from(src_off) * 4;
                        let bytes = self.read_mem_u64(src, row_bytes as usize * 2)?;
                        let mut out = vec![0u8; row_bytes as usize];
                        for i in 0..shape.w as usize {
                            let value = f32::from_le_bytes([
                                bytes[i * 4],
                                bytes[i * 4 + 1],
                                bytes[i * 4 + 2],
                                bytes[i * 4 + 3],
                            ]);
                            out[i * 2..i * 2 + 2].copy_from_slice(&f32_to_f16(value).to_le_bytes());
                        }
                        let dst = u64::from(l2_addr) + u64::from(dst_off) * 2;
                        let dst = self.checked_addr(dst, out.len())?;
                        self.l2_write(dst, &out)?;
                    } else if !load && convert {
                        let src = u64::from(l2_addr) + u64::from(src_off) * 2;
                        let src = self.checked_addr(src, row_bytes as usize)?;
                        let bytes = self.l2_read(src, row_bytes as usize)?.to_vec();
                        let mut out = vec![0u8; row_bytes as usize * 2];
                        for i in 0..shape.w as usize {
                            let value = u16::from_le_bytes([bytes[i * 2], bytes[i * 2 + 1]]);
                            out[i * 4..i * 4 + 4].copy_from_slice(&f16_to_f32(value).to_le_bytes());
                        }
                        let dst = u64::from(ddr_addr) + u64::from(dst_off) * 4;
                        let dst = self.checked_addr(dst, out.len())?;
                        self.write_mem(dst, &out)?;
                    } else if load {
                        let src = u64::from(ddr_addr) + u64::from(src_off) * u64::from(src_element);
                        let bytes = self.read_mem_u64(src, row_bytes as usize)?;
                        let dst = u64::from(l2_addr) + u64::from(dst_off) * u64::from(dst_element);
                        let dst = self.checked_addr(dst, bytes.len())?;
                        self.l2_write(dst, &bytes)?;
                    } else {
                        let src = u64::from(l2_addr) + u64::from(src_off) * u64::from(src_element);
                        let src = self.checked_addr(src, row_bytes as usize)?;
                        let bytes = self.l2_read(src, row_bytes as usize)?.to_vec();
                        let dst = u64::from(ddr_addr) + u64::from(dst_off) * u64::from(dst_element);
                        let dst = self.checked_addr(dst, bytes.len())?;
                        self.write_mem(dst, &bytes)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Copy a weight block from DDR into L2 with the `L2_LOAD_W_CONF`
    /// layout transform. Only the uncompressed fp16/i8/fp32 paths are
    /// modeled for now.
    fn l2_load_weights(
        &mut self,
        l2_addr: u32,
        ddr_addr: u32,
        valid_c_num: u32,
        cfg: L2LoadWConfig,
    ) -> Result<(), Fault> {
        if cfg.enable_decompress || cfg.ddr_datatype == 3 || cfg.ddr_datatype == 4 {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: "L2_LOAD_W (compressed)",
            });
        }
        let element = match cfg.ddr_datatype {
            0 => 1u32,
            1 | 5 => 2,
            2 => 4,
            _ => {
                return Err(Fault::Unsupported {
                    pc: self.pc,
                    mnemonic: "L2_LOAD_W (datatype)",
                })
            }
        };
        let len = cfg.len_decompressed;
        if len == 0 {
            return Ok(());
        }
        let temp = self.read_mem_u64(u64::from(ddr_addr), (len * element) as usize)?;
        let l2_element = if cfg.l2_datatype == 0 { 1usize } else { 2 };
        let convert = cfg.l2_datatype == 1 && cfg.ddr_datatype == 2;
        let group = valid_c_num + 1;
        let mut out = Vec::with_capacity(len as usize * l2_element);
        for i in 0..len {
            let index = (i / group) * 24 + (i % group);
            let offset = index as usize * l2_element;
            if out.len() < offset + l2_element {
                out.resize(offset + l2_element, 0);
            }
            if convert {
                let value = f32::from_le_bytes([
                    temp[i as usize * 4],
                    temp[i as usize * 4 + 1],
                    temp[i as usize * 4 + 2],
                    temp[i as usize * 4 + 3],
                ]);
                out[offset..offset + 2].copy_from_slice(&f32_to_f16(value).to_le_bytes());
            } else if cfg.l2_datatype == 0 {
                out[offset] = temp[i as usize];
            } else {
                let at = i as usize * 2;
                out[offset..offset + 2].copy_from_slice(&temp[at..at + 2]);
            }
        }
        self.l2_write(l2_addr, &out)
    }

    /// MFU_ACT1_COMPUTE: per-channel piecewise-linear activation followed by
    /// u8 quantization.  This models the `add`/`is_by_channel` configuration
    /// emitted for quantized activations; other modes fault as unsupported.
    fn mfu_act1_compute(
        &mut self,
        dst: u32,
        src: u32,
        _src2: u32,
        arg: u32,
        cfg: MfuAct1Config,
    ) -> Result<(), Fault> {
        let reason = if cfg.funct4 != 0 {
            "MFU_ACT1_COMPUTE[mul]"
        } else if cfg.deq_type != [0, 0] {
            "MFU_ACT1_COMPUTE[deq]"
        } else if cfg.quant_type != 1 {
            "MFU_ACT1_COMPUTE[quant]"
        } else if !cfg.is_by_channel {
            "MFU_ACT1_COMPUTE[scalar]"
        } else if cfg.is_16_segments {
            "MFU_ACT1_COMPUTE[seg16]"
        } else {
            ""
        };
        if !reason.is_empty() {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: reason,
            });
        }
        let shape = unpack_shape(cfg.dest_shape);
        let len = if cfg.dest_len != 0 {
            cfg.dest_len
        } else {
            shape.n * shape.c * shape.h * shape.w
        };
        if len == 0 {
            return Ok(());
        }
        let plane = u64::from(shape.h) * u64::from(shape.w);
        let channels = if shape.c > 1 { u64::from(shape.c) } else { 1 };
        let shift = cfg.quant_shift as i32;
        let mut out = vec![0u8; len as usize];
        for i in 0..u64::from(len) {
            let channel = if shape.c > 1 {
                (i / plane) % channels
            } else {
                0
            };
            let block_addr = arg.wrapping_add((channel as u32) * 14);
            let block = self.l2_read(block_addr, 14)?;
            let mut params = [0f32; 7];
            for (k, slot) in params.iter_mut().enumerate() {
                *slot = f16_to_f32(u16::from_le_bytes([block[k * 2], block[k * 2 + 1]]));
            }
            let at = src.wrapping_add((i as u32) * 2);
            let xb = self.l2_read(at, 2)?;
            let x = f16_to_f32(u16::from_le_bytes([xb[0], xb[1]]));
            let (slope, intercept) = if x >= params[0] {
                (params[2], params[4])
            } else {
                (params[1], params[3])
            };
            // Each fp16 operation rounds back to fp16, mirroring the C-model.
            let prod = f32_to_f16(x * slope);
            let scaled = if shift == 0 {
                prod
            } else {
                f32_to_f16(f16_to_f32(prod) * 2f32.powi(shift))
            };
            let mut y = f16_to_f32(f32_to_f16(f16_to_f32(scaled) + intercept));
            if y < params[5] {
                y = params[5];
            } else if y > params[6] {
                y = params[6];
            }
            let rounded = if y.is_nan() { 0.0 } else { y.round_ties_even() };
            out[i as usize] = rounded.clamp(0.0, 255.0) as u8;
        }
        self.l2_write(dst, &out)
    }

    /// Execute the deferred conv pipeline: 3x3/1x1 quantized convolution from
    /// the L2 input buffer, per-output-channel zero points and fp16 scales,
    /// followed by the ACT0 fixed-point requantization and the DM store.
    fn conv_compute(&mut self, cfg: ConvState, of_shift_mode: u32) -> Result<(), Fault> {
        if cfg.mode != 0 {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: "PU_COMPUTE[mode]",
            });
        }
        if cfg.dest_target > 1 {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: "PU_COMPUTE[target]",
            });
        }
        let to_psum = cfg.dest_target == 0 || cfg.act0_target == 0;
        let fp16_out = if cfg.dest_target == 0 {
            false
        } else {
            match cfg.act0_datatype {
                0 => false,
                2 => true,
                _ => {
                    return Err(Fault::Unsupported {
                        pc: self.pc,
                        mnemonic: "PU_COMPUTE[datatype]",
                    })
                }
            }
        };
        let input = unpack_shape(cfg.if_shape);
        let output = unpack_shape(cfg.out_shape);
        let c_in = input.c;
        let h_in = input.h;
        let w_in = input.w;
        let c_out = if output.c != 0 {
            output.c
        } else {
            cfg.out_channels
        };
        let h_out = output.h;
        let w_out = output.w;
        if c_in == 0 || h_in == 0 || w_in == 0 || c_out == 0 || h_out == 0 || w_out == 0 {
            return Ok(());
        }
        let group = cfg.weight_group.max(1);
        if c_in > group {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: "PU_COMPUTE[group]",
            });
        }
        // The fetch unit pads symmetrically; the configured padded shape
        // gives the total padding.
        let pad_h = cfg.padded_h.saturating_sub(h_in).div_ceil(2);
        let pad_w = cfg.padded_w.saturating_sub(w_in).div_ceil(2);
        let kernel = cfg.kernel_h * cfg.kernel_w;
        let len = (c_out * h_out * w_out) as usize;
        let mut psum_out = vec![0i32; len];
        let mut out = vec![0u8; len * if fp16_out && !to_psum { 2 } else { 1 }];
        let zero_points = self.l2_read(cfg.bias_addr, c_out as usize)?.to_vec();
        let act0_params = if cfg.dest_target == 1 {
            self.l2_read(cfg.act0_addr, (c_out * 14) as usize)?.to_vec()
        } else {
            Vec::new()
        };
        // Weight layout in L2: 24-byte row per (output channel, kernel
        // position), with one byte per input channel in the row.
        let weights = self
            .l2_read(cfg.weights_addr, (c_out * kernel * 24) as usize)?
            .to_vec();
        let input_len = (c_in * h_in * w_in) as usize * if cfg.if_datatype == 2 { 2 } else { 1 };
        let plane = self.l2_read(cfg.if_addr, input_len)?.to_vec();
        if cfg.clr_psum {
            self.psum.clear();
        }
        for oc in 0..c_out {
            let zero_point = i64::from(zero_points[oc as usize]);
            let mut block = [0f32; 7];
            if cfg.dest_target == 1 {
                for (k, slot) in block.iter_mut().enumerate() {
                    let at = (oc * 14 + k as u32 * 2) as usize;
                    *slot = f16_to_f32(u16::from_le_bytes([act0_params[at], act0_params[at + 1]]));
                }
            }
            for oh in 0..h_out {
                for ow in 0..w_out {
                    let mut total = 0i64;
                    // The C-model accumulates one partial sum per kernel row
                    // and applies the output shift to each row separately.
                    for kh in 0..cfg.kernel_h {
                        let mut row = 0i64;
                        for kw in 0..cfg.kernel_w {
                            let ih = oh * cfg.stride_h + kh;
                            let iw = ow * cfg.stride_w + kw;
                            if ih < pad_h || ih >= h_in + pad_h || iw < pad_w || iw >= w_in + pad_w
                            {
                                continue;
                            }
                            let ih = ih - pad_h;
                            let iw = iw - pad_w;
                            let g = oc * kernel + kh * cfg.kernel_w + kw;
                            for ic in 0..c_in {
                                let weight =
                                    i64::from(weights[(g * 24 + ic) as usize]) - zero_point;
                                let act = if cfg.if_datatype == 2 {
                                    // i16 input split into low/high byte planes;
                                    // the fetch selects the plane by RADDR_S.
                                    let at = ((ic * h_in * w_in + ih * w_in + iw) as usize) * 2;
                                    let value = u16::from_le_bytes([plane[at], plane[at + 1]]);
                                    let byte = if cfg.if_offset != 0 {
                                        (value >> 8) as u8
                                    } else {
                                        value as u8
                                    };
                                    if cfg.if_quant == 2 {
                                        i64::from(byte as i8)
                                    } else {
                                        i64::from(byte)
                                    }
                                } else {
                                    let at = (ic * h_in * w_in + ih * w_in + iw) as usize;
                                    let byte = plane[at];
                                    if cfg.if_quant == 2 {
                                        i64::from(byte as i8)
                                    } else {
                                        i64::from(byte)
                                    }
                                };
                                row += act * weight;
                            }
                        }
                        total += match of_shift_mode {
                            1 => row << 4,
                            2 => row >> 4,
                            _ => row,
                        };
                    }
                    let index = (oc * h_out * w_out + oh * w_out + ow) as usize;
                    let mut value = total;
                    if cfg.load_psum {
                        value += i64::from(self.psum.get(index).copied().unwrap_or(0));
                    }
                    let value = value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
                    psum_out[index] = value;
                    if cfg.dest_target == 0 {
                        continue;
                    }
                    let bits = act0_quantize(i64::from(value), cfg.act0_shift, &block);
                    if cfg.act0_target == 0 {
                        psum_out[index] =
                            i32::from(f16_to_f32(bits).round_ties_even().clamp(0.0, 255.0) as u8);
                    } else if fp16_out {
                        out[index * 2..index * 2 + 2].copy_from_slice(&bits.to_le_bytes());
                    } else {
                        out[index] = f16_to_f32(bits).round_ties_even().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        // The psum buffer is updated when the PU targets it directly, when
        // ACT0 writes its quantized result there, and when a second pass
        // accumulates on top of the existing psum (load_psum).
        if to_psum || (cfg.dest_target == 1 && cfg.load_psum) {
            self.psum = psum_out;
            self.psum_shape = Shape {
                n: output.n.max(1),
                c: c_out,
                h: h_out,
                w: w_out,
            };
        }
        if to_psum {
            Ok(())
        } else {
            self.l2_write(cfg.store_addr, &out)
        }
    }

    /// PDP0: max-pool the psum buffer, apply the second ACT0 scaling and
    /// store the u8 result to the configured L2 destination.
    fn pdp_compute(&mut self, cfg: PdpState) -> Result<(), Fault> {
        if cfg.mode != 2 || cfg.act0_datatype != 0 {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: "PU_PDP0_COMPUTE",
            });
        }
        let input = unpack_shape(cfg.in_shape);
        let output = unpack_shape(cfg.out_shape);
        let c = input.c;
        let h_in = input.h;
        let w_in = input.w;
        let h_out = output.h;
        let w_out = output.w;
        if c == 0 || h_in == 0 || w_in == 0 || h_out == 0 || w_out == 0 {
            return Ok(());
        }
        if self.psum.len() < (c * h_in * w_in) as usize {
            return Err(Fault::Unsupported {
                pc: self.pc,
                mnemonic: "PU_PDP0_COMPUTE",
            });
        }
        let pad_h = cfg.pad_h;
        let pad_w = cfg.pad_w;
        let mut out = vec![0u8; (c * h_out * w_out) as usize];
        for oc in 0..c {
            let block = self.l2_read(cfg.params_addr.wrapping_add(oc * 14), 14)?;
            let mut params = [0f32; 7];
            for (k, slot) in params.iter_mut().enumerate() {
                *slot = f16_to_f32(u16::from_le_bytes([block[k * 2], block[k * 2 + 1]]));
            }
            let plane = (oc * h_in * w_in) as usize;
            for oh in 0..h_out {
                for ow in 0..w_out {
                    let mut max_value = 0u64;
                    for kh in 0..cfg.kernel_h {
                        let ih = oh * cfg.stride_h + kh;
                        if ih < pad_h || ih >= h_in + pad_h {
                            continue;
                        }
                        let ih = ih - pad_h;
                        for kw in 0..cfg.kernel_w {
                            let iw = ow * cfg.stride_w + kw;
                            if iw < pad_w || iw >= w_in + pad_w {
                                continue;
                            }
                            let iw = iw - pad_w;
                            let value =
                                self.psum[plane + (ih * w_in + iw) as usize].clamp(0, 255) as u64;
                            max_value = max_value.max(value);
                        }
                    }
                    let bits = act0_quantize(max_value as i64, cfg.shift, &params);
                    out[(oc * h_out * w_out + oh * w_out + ow) as usize] =
                        f16_to_f32(bits).round_ties_even().clamp(0.0, 255.0) as u8;
                }
            }
        }
        self.l2_write(cfg.store_addr, &out)
    }

    fn checked_addr(&self, addr: u64, len: usize) -> Result<u32, Fault> {
        let end = addr + len as u64;
        if end > u64::from(u32::MAX) + 1 {
            return Err(Fault::L2OutOfRange {
                pc: self.pc,
                addr: addr as u32,
                len,
            });
        }
        Ok(addr as u32)
    }

    fn read_mem_u64(&self, addr: u64, len: usize) -> Result<Vec<u8>, Fault> {
        self.bus
            .read_bytes(addr, len, self.initiator)
            .map_err(|error| Fault::Memory { pc: self.pc, error })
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
            // Scalar loads and stores address the KPU's internal banked
            // memory (the vendor C-model resolves them through the 16-bank
            // table, not through DDR). Runtime tensor address tables live in
            // bank 0.
            "LB" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = self.l2_read(addr, 1)?[0] as i8 as i32 as u32;
                self.set_gpr(rd, value);
            }
            "LBU" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.set_gpr(rd, u32::from(self.l2_read(addr, 1)?[0]));
            }
            "LH" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.l2_read(addr, 2)?;
                let value = i16::from_le_bytes([bytes[0], bytes[1]]) as i32 as u32;
                self.set_gpr(rd, value);
            }
            "LHU" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.l2_read(addr, 2)?;
                self.set_gpr(rd, u32::from(u16::from_le_bytes([bytes[0], bytes[1]])));
            }
            "LW" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.l2_read(addr, 4)?;
                self.set_gpr(
                    rd,
                    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                );
            }
            "SB" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = (self.gpr(rd) & 0xff) as u8;
                self.l2_write(addr, &[value])?;
            }
            "SH" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = (self.gpr(rd) & 0xffff) as u16;
                self.l2_write(addr, &value.to_le_bytes())?;
            }
            "SW" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.l2_write(addr, &self.gpr(rd).to_le_bytes())?;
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
                // The C-model packs strides as (n << 32) | (c << 16) | h,
                // unlike the (n, c, h, w) shape packing.
                let rss = self.value(insn, "rss") as usize;
                let packed = (u64::from(self.gpr(self.value(insn, "rn") as usize)) << 32)
                    | (u64::from(self.gpr(self.value(insn, "rc") as usize)) << 16)
                    | u64::from(self.gpr(self.value(insn, "rh") as usize));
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
            "L2_LOAD_CONF" | "L2_STORE_CONF" => {
                let stride_d = strides(self.shape(self.value(insn, "rstride_d") as usize));
                let stride_s = strides(self.shape(self.value(insn, "rstride_s") as usize));
                let conf = L2Config {
                    stride_d,
                    stride_s,
                    l2_datatype: self.value(insn, "l2_datatype") as u8,
                    ddr_datatype: self.value(insn, "ddr_datatype") as u8,
                };
                if insn.mnemonic() == "L2_LOAD_CONF" {
                    self.l2_load_conf = conf;
                } else {
                    self.l2_store_conf = conf;
                }
            }
            "L2_LOAD_W_CONF" => {
                self.l2_load_w_conf = L2LoadWConfig {
                    len_compressed: self.gpr(self.value(insn, "rlen_compressed") as usize),
                    len_decompressed: self.gpr(self.value(insn, "rlen_decompressed") as usize),
                    l2_datatype: self.value(insn, "l2_datatype") as u8,
                    ddr_datatype: self.value(insn, "ddr_datatype") as u8,
                    enable_decompress: self.value(insn, "enable_decompress") != 0,
                };
            }
            "L2_LOAD" => {
                let l2_addr = self.gpr(self.value(insn, "raddr_d") as usize);
                let ddr_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                let shape = unpack_shape(self.shape(self.value(insn, "rshape") as usize));
                let conf = self.l2_load_conf;
                self.l2_transfer(l2_addr, ddr_addr, shape, conf, true)?;
            }
            "L2_STORE" => {
                let ddr_addr = self.gpr(self.value(insn, "raddr_d") as usize);
                let l2_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                let shape = unpack_shape(self.shape(self.value(insn, "rshape") as usize));
                let conf = self.l2_store_conf;
                self.l2_transfer(l2_addr, ddr_addr, shape, conf, false)?;
            }
            "L2_LOAD_W" => {
                let l2_addr = self.gpr(self.value(insn, "raddr_d") as usize);
                let ddr_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                let valid_c_num = self.gpr(self.value(insn, "rvalid_c_num") as usize);
                self.conv.weight_group = valid_c_num + 1;
                let cfg = self.l2_load_w_conf;
                self.l2_load_weights(l2_addr, ddr_addr, valid_c_num, cfg)?;
            }
            "MFU_ACT1_CONF_STRIDE" => {}
            "MFU_ACT1_CONF_SRC1" | "MFU_ACT1_CONF_SRC2" | "MFU_ACT1_CONF_DEST" => {
                if insn.mnemonic() == "MFU_ACT1_CONF_DEST" {
                    self.mfu_act1.dest_len = self.gpr(self.value(insn, "rlen") as usize);
                    self.mfu_act1.dest_shape = self.shape(self.value(insn, "rshape") as usize);
                }
            }
            "MFU_ACT1_CONF_DEQ" => {
                let sid = self.value(insn, "sid") as usize;
                let quant_type = self.value(insn, "quant_type") as u8;
                if let Some(slot) = self.mfu_act1.deq_type.get_mut(sid) {
                    *slot = quant_type;
                }
            }
            "MFU_ACT1_CONF_QUANT" => {
                self.mfu_act1.quant_type = self.value(insn, "quant_type") as u8;
                self.mfu_act1.quant_shift = self.value(insn, "rshift_bits") as u8;
            }
            "MFU_ACT1_CONF" => {
                self.mfu_act1.funct4 = self.value(insn, "funct4") as u8;
                self.mfu_act1.is_by_channel = self.value(insn, "is_by_channel") != 0;
                self.mfu_act1.is_16_segments = self.value(insn, "is_16_segments") != 0;
            }
            "MFU_ACT1_COMPUTE" => {
                let dst = self.gpr(self.value(insn, "raddr_d1") as usize);
                let src = self.gpr(self.value(insn, "raddr_s1") as usize);
                let arg = self.gpr(self.value(insn, "raddr_arg") as usize);
                let src2 = self.gpr(self.value(insn, "raddr_s2") as usize);
                let cfg = self.mfu_act1;
                self.mfu_act1_compute(dst, src, src2, arg, cfg)?;
            }
            "DM_LOAD_L1_CONF" => {
                self.conv.if_datatype = self.value(insn, "datatype") as u8;
            }
            "DM_LOAD_L1" => {
                self.conv.if_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                self.conv.if_shape = self.shape(self.value(insn, "rshape") as usize);
            }
            "DM_LOAD_W_CONF" => {
                self.conv.kernel_h = self.value(insn, "kernel_h");
                self.conv.kernel_w = self.value(insn, "kernel_w");
            }
            "DM_LOAD_W_CONF2" => {
                self.conv.out_channels = self.gpr(self.value(insn, "rgoc") as usize);
            }
            "PU_W_CONF" => {
                self.conv.kernel_h = self.value(insn, "kernel_h");
                self.conv.kernel_w = self.value(insn, "kernel_w");
            }
            "DM_LOAD_W_CONF_DEQ" => {}
            "DM_LOAD_W" => {
                self.conv.weights_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                self.conv.bias_addr = self.gpr(self.value(insn, "raddr_bw") as usize);
            }
            "DM_LOAD_ACT0" => {
                let channel = self.value(insn, "dest_channel");
                let addr = self.gpr(self.value(insn, "raddr_s") as usize);
                if channel == 0 {
                    self.conv.act0_addr = addr;
                } else {
                    self.pdp.params_addr = addr;
                }
            }
            "DM_STORE_OF_CONF" => {
                self.conv.pending_store_datatype = self.value(insn, "datatype");
            }
            "DM_STORE_OF" => {
                let channel = self.value(insn, "src_channel");
                let addr = self.gpr(self.value(insn, "raddr_d") as usize);
                let datatype = self.conv.pending_store_datatype;
                if channel == 0 {
                    self.conv.store_addr = addr;
                    self.conv.store_datatype = datatype;
                } else {
                    self.pdp.store_addr = addr;
                    self.pdp.store_datatype = datatype;
                }
            }
            "ACT0_SRC1_CONF" => {
                let channel = self.value(insn, "channel");
                let shift = self.value(insn, "rshift_bits");
                if channel == 0 {
                    self.conv.act0_shift = shift;
                } else {
                    self.pdp.shift = shift;
                }
            }
            "ACT0_COMPUTE" => {
                let channel = self.value(insn, "channel");
                let datatype = self.value(insn, "dest_datatype");
                let target = self.value(insn, "target");
                if channel == 0 {
                    self.conv.act0_datatype = datatype;
                    self.conv.act0_target = target;
                } else {
                    self.pdp.act0_datatype = datatype;
                }
            }
            "PU_FETCHIF_CONF1" => {
                self.conv.stride_w = self.value(insn, "stride_w");
                self.conv.stride_h = self.value(insn, "stride_h");
            }
            "PU_FETCHIF_CONF2" => {}
            "PU_FETCHIF_CONF_DEQ" => {
                self.conv.if_quant = self.value(insn, "quant_type") as u8;
            }
            "PU_FETCHIF_CONF3" => {
                let padded = unpack_shape(self.shape(self.value(insn, "rshape") as usize));
                self.conv.padded_h = padded.h;
                self.conv.padded_w = padded.w;
                self.conv.if_offset = self.gpr(self.value(insn, "raddr_s") as usize);
            }
            "PU_FETCHIF_CONF4" => {}
            "PU_OF_CONF1" => {
                self.conv.out_channels = self.gpr(self.value(insn, "rgoc") as usize);
            }
            "PU_OF_CONF2" => {
                self.conv.out_shape = self.shape(self.value(insn, "rshape_d") as usize);
            }
            "PU_COMPUTE_CONF" => {
                self.conv.load_psum = self.value(insn, "load_psum") != 0;
                self.conv.clr_psum = self.value(insn, "clr_psum") != 0;
                self.conv.dest_target = self.value(insn, "dest_target");
                self.conv.mode = self.value(insn, "mode");
            }
            "PU_COMPUTE" => {
                let cfg = self.conv;
                let of_shift_mode = self.value(insn, "of_shift_mode");
                self.conv_compute(cfg, of_shift_mode)?;
            }
            "PU_PDP0_W_CONF" => {
                self.pdp.kernel_h = self.value(insn, "kernel_h");
                self.pdp.kernel_w = self.value(insn, "kernel_w");
            }
            "PU_PDP0_MODE_CONF" => {
                self.pdp.mode = self.value(insn, "mode");
            }
            "PU_PDP0_FETCHIF_CONF1" => {
                self.pdp.stride_w = self.value(insn, "stride_w");
                self.pdp.stride_h = self.value(insn, "stride_h");
            }
            "PU_PDP0_FETCHIF_CONF2" => {}
            "PU_PDP0_FETCHIF_CONF3" => {
                self.pdp.in_shape = self.shape(self.value(insn, "rshape") as usize);
            }
            "PU_PDP0_FETCHIF_CONF4" => {
                let sspad = unpack_shape(self.shape(self.value(insn, "sspad") as usize));
                self.pdp.pad_h = sspad.h;
                self.pdp.pad_w = sspad.w;
            }
            "PU_PDP0_CONF_DEQ" => {}
            "PU_PDP0_OF_CONF" => {
                self.pdp.out_shape = self.shape(self.value(insn, "rshape_d") as usize);
            }
            "PU_PDP0_COMPUTE" => {
                let cfg = self.pdp;
                self.pdp_compute(cfg)?;
            }
            "EXTRW"
            | "EXTRAW"
            | "DM_CONF_BROADCAST"
            | "PU_FORWARD_PSUM"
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

/// Tensor dimensions packed in a shape register.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shape {
    pub n: u32,
    pub c: u32,
    pub h: u32,
    pub w: u32,
}

/// Unpack `SS_PACK_SHAPE` (`n << 48 | c << 32 | h << 16 | w`).
fn unpack_shape(value: u64) -> Shape {
    Shape {
        n: ((value >> 48) & 0xffff) as u32,
        c: ((value >> 32) & 0xffff) as u32,
        h: ((value >> 16) & 0xffff) as u32,
        w: (value & 0xffff) as u32,
    }
}

/// Unpack `SS_PACK_STRIDE` (`n << 32 | c << 16 | h`).
fn strides(value: u64) -> Strides {
    Strides {
        n: ((value >> 32) & 0xffff) as u32,
        c: ((value >> 16) & 0xffff) as u32,
        h: (value & 0xffff) as u32,
    }
}

/// IEEE binary32 to binary16 with round-to-nearest-even; NaNs become
/// `0x7e00` (quiet), matching the vendor C-model.
pub fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x7f_ffff;
    if exp == 0xff {
        return sign | if mant != 0 { 0x7e00 } else { 0x7c00 };
    }
    let new_exp = exp - 127 + 15;
    if new_exp >= 0x1f {
        return sign | 0x7c00;
    }
    if new_exp <= 0 {
        if new_exp < -10 {
            return sign;
        }
        let mant = mant | 0x80_0000;
        let shift = (14 - new_exp) as u32;
        let half = (mant >> shift) as u16;
        let rem = mant & ((1 << shift) - 1);
        let halfway = 1u32 << (shift - 1);
        let round = rem > halfway || (rem == halfway && (half & 1) == 1);
        return sign | (half + u16::from(round));
    }
    let mut half_exp = new_exp as u32;
    let mut half_mant = mant >> 13;
    let rem = mant & 0x1fff;
    let round = rem > 0x1000 || (rem == 0x1000 && (half_mant & 1) == 1);
    if round {
        half_mant += 1;
        if half_mant == 0x400 {
            half_mant = 0;
            half_exp += 1;
            if half_exp >= 0x1f {
                return sign | 0x7c00;
            }
        }
    }
    sign | ((half_exp as u16) << 10) | half_mant as u16
}

/// IEEE binary16 to binary32.
pub fn f16_to_f32(value: u16) -> f32 {
    let sign = u32::from(value & 0x8000) << 16;
    let exp = u32::from((value >> 10) & 0x1f);
    let mant = u32::from(value & 0x3ff);
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Normalize the subnormal.
            let mut exp = 127 - 15 + 1;
            let mut mant = mant;
            while mant & 0x400 == 0 {
                mant <<= 1;
                exp -= 1;
            }
            sign | ((exp as u32) << 23) | ((mant & 0x3ff) << 13)
        }
    } else if exp == 0x1f {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

/// Convert f32 to f16 truncating toward zero (the ACT0 accumulator path in
/// the vendor C-model truncates the mantissa instead of rounding).
fn f32_to_f16_trunc(value: f32) -> u16 {
    let half = f32_to_f16(value);
    let back = f16_to_f32(half);
    let rounded_away = if value >= 0.0 {
        back > value
    } else {
        back < value
    };
    if rounded_away {
        let magnitude = half & 0x7fff;
        let stepped = if magnitude == 0x7c00 {
            0x7bff
        } else {
            magnitude.saturating_sub(1)
        };
        (half & 0x8000) | stepped
    } else {
        half
    }
}

/// ACT0 requantization used by the PU/DM store path and PDP0.
///
/// The integer accumulator is converted to fp16 with the configured right
/// shift folded into the exponent (truncating toward zero). The piecewise
/// linear segment is selected by the threshold (segment 0 below it), the
/// slope multiply and intercept add are fp16 round-to-nearest-even
/// operations, and the result is clamped to `[params[4], params[5]]`.
fn act0_quantize(acc: i64, shift: u32, params: &[f32; 7]) -> u16 {
    let scaled = (acc as f32) * 2f32.powi(-(shift as i32));
    let x = f16_to_f32(f32_to_f16_trunc(scaled));
    let (slope, intercept) = if x < params[6] {
        (params[0], params[2])
    } else {
        (params[1], params[3])
    };
    let product = f32_to_f16(x * slope);
    let sum = f32_to_f16(f16_to_f32(product) + intercept);
    let mut value = f16_to_f32(sum);
    if value < params[4] {
        value = params[4];
    }
    if value > params[5] {
        value = params[5];
    }
    f32_to_f16(value)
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

    fn with_vm_data(
        program: &Program,
        data: &[(u32, Vec<u8>)],
        max_steps: u64,
        check: impl FnOnce(&mut Vm<'_>, &MemBus, Result<Stop, Fault>),
    ) {
        let mut bus = MemBus::new("vm-test");
        let ram = Arc::new(TestRam::new(u64::from(BASE), RAM_SIZE));
        bus.map(ram, u64::from(BASE), MemAttrs::rw(), None)
            .expect("map test ram");
        bus.write_bytes(u64::from(BASE), &program.bytes, 2)
            .expect("program image");
        for (addr, bytes) in data {
            bus.write_bytes(u64::from(*addr), bytes, 2)
                .expect("test data");
        }
        let mut vm = Vm::new(&bus, 2);
        let result = vm.run(BASE, BASE + program.bytes.len() as u32 - 1, max_steps);
        check(&mut vm, &bus, result);
    }

    fn with_vm(
        program: &Program,
        max_steps: u64,
        check: impl FnOnce(&mut Vm<'_>, &MemBus, Result<Stop, Fault>),
    ) {
        with_vm_data(program, &[], max_steps, check);
    }

    fn with_vm_l2(
        program: &Program,
        l2: &[(u32, Vec<u8>)],
        max_steps: u64,
        check: impl FnOnce(&mut Vm<'_>, Result<Stop, Fault>),
    ) {
        let mut bus = MemBus::new("vm-test");
        let ram = Arc::new(TestRam::new(u64::from(BASE), RAM_SIZE));
        bus.map(ram, u64::from(BASE), MemAttrs::rw(), None)
            .expect("map test ram");
        bus.write_bytes(u64::from(BASE), &program.bytes, 2)
            .expect("program image");
        let mut vm = Vm::new(&bus, 2);
        for (addr, bytes) in l2 {
            vm.l2_write(*addr, bytes).expect("l2 image");
        }
        let result = vm.run(BASE, BASE + program.bytes.len() as u32 - 1, max_steps);
        check(&mut vm, result);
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
        with_vm(&program, 100, |vm, _, result| {
            expect_end(&result);
            // LUI x1, 2 -> 0x2000 (bank 0 offset 0x2000).
            assert_eq!(vm.gpr(1), 0x2000);
            assert_eq!(vm.gpr(3), 0xffff_ffff);
            assert_eq!(vm.gpr(4), 0xff);
            assert_eq!(vm.gpr(5), 0xffff_ffff);
            assert_eq!(vm.gpr(6), 0xffff);
            assert_eq!(vm.gpr(7), 0xffff_ffff);
            assert_eq!(vm.gpr(8), 0xffff_ffff);
            assert_eq!(vm.gpr(9), 0xff);
            assert_eq!(vm.gpr(10), 0xffff_ffff);
            assert_eq!(vm.l2_read(0x2004, 1).expect("byte"), [0xff]);
            assert_eq!(vm.l2_read(0x2006, 2).expect("half"), [0xff, 0xff]);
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
            assert_eq!(vm.shape(2), (2u64 << 32) | (3 << 16) | 4);
            assert_eq!(vm.mmu(3), MmuItem { start: 2, depth: 3 });
            assert_eq!(vm.gpr(5), 0x7000_0123);
            assert_eq!(vm.ccr_count(), 2);
            assert_eq!(vm.ccr(3), 8);
        });
    }

    #[test]
    fn mfu_act1_quantizes_with_per_channel_linefit() {
        let mut program = Program::new();
        program
            .push("ADDI", &[("rd", 1), ("rs", 0), ("imm", 1)])
            .push("ADDI", &[("rd", 2), ("rs", 0), ("imm", 1)])
            .push("ADDI", &[("rd", 3), ("rs", 0), ("imm", 1)])
            .push("ADDI", &[("rd", 8), ("rs", 0), ("imm", 4)])
            .push(
                "SS_PACK_SHAPE",
                &[("rn", 1), ("rc", 2), ("rh", 3), ("rw", 8), ("rss", 1)],
            )
            .push("ADDI", &[("rd", 7), ("rs", 0), ("imm", 4)])
            .push("LUI", &[("rd", 4), ("imm", 0x10004)])
            .push("LUI", &[("rd", 5), ("imm", 0x10000)])
            .push("LUI", &[("rd", 6), ("imm", 0x60000)])
            .push(
                "MFU_ACT1_CONF_STRIDE",
                &[("rstride_s1", 0), ("rstride_s2", 0), ("rstride_d1", 0)],
            )
            .push(
                "MFU_ACT1_CONF_SRC1",
                &[
                    ("rslice", 7),
                    ("rright_repeats", 1),
                    ("rslice_repeats", 1),
                    ("sid", 0),
                    ("slice_loc", 1),
                ],
            )
            .push(
                "MFU_ACT1_CONF_SRC2",
                &[
                    ("rleft_repeats", 1),
                    ("rshape", 1),
                    ("sid", 0),
                    ("source_type", 0),
                ],
            )
            .push("MFU_ACT1_CONF_DEST", &[("rlen", 7), ("rshape", 1)])
            .push(
                "MFU_ACT1_CONF_DEQ",
                &[
                    ("rscale", 0),
                    ("rbias", 0),
                    ("quant_type", 0),
                    ("sid", 0),
                    ("rshift_bits", 0),
                ],
            )
            .push(
                "MFU_ACT1_CONF_DEQ",
                &[
                    ("rscale", 0),
                    ("rbias", 0),
                    ("quant_type", 0),
                    ("sid", 1),
                    ("rshift_bits", 0),
                ],
            )
            .push(
                "MFU_ACT1_CONF_QUANT",
                &[("quant_type", 1), ("rshift_bits", 0)],
            )
            .push(
                "MFU_ACT1_CONF",
                &[("funct4", 0), ("is_by_channel", 1), ("is_16_segments", 0)],
            )
            .push(
                "MFU_ACT1_COMPUTE",
                &[
                    ("raddr_d1", 4),
                    ("raddr_s1", 5),
                    ("raddr_s2", 0),
                    ("raddr_arg", 6),
                ],
            )
            .push("END", &[("rs", 0)]);

        let input: [f32; 4] = [0.0, 0.5, 1.0, -0.5];
        let input_bytes: Vec<u8> = input
            .iter()
            .flat_map(|v| f32_to_f16(*v).to_le_bytes())
            .collect();
        let arg: Vec<u8> = [0.0f32, 255.0, 255.0, 0.0, 0.0, 0.0, 255.0]
            .iter()
            .flat_map(|v| f32_to_f16(*v).to_le_bytes())
            .collect();
        let l2 = vec![(0x1000_0000u32, input_bytes), (0x6000_0000u32, arg)];
        with_vm_l2(&program, &l2, 100, |vm, result| {
            expect_end(&result);
            assert_eq!(vm.l2_read(0x1000_4000, 4).expect("out"), [0, 128, 255, 0]);
        });
    }

    fn pack_shape(n: u64, c: u64, h: u64, w: u64) -> u64 {
        (n << 48) | (c << 32) | (h << 16) | w
    }

    #[test]
    fn split_conv_uses_per_row_shifts_and_psum() {
        let bus = MemBus::new("vm-test");
        let mut vm = Vm::new(&bus, 2);
        // One input channel with a 3x3 i16 tile (low byte 5, high byte 2).
        let value: i16 = 5 | (2 << 8);
        let mut input = Vec::new();
        for _ in 0..9 {
            input.extend_from_slice(&value.to_le_bytes());
        }
        vm.l2_write(0x2000_0000, &input).expect("input");
        // Nine 24-byte weight rows with a single unit weight per row.
        let mut weights = vec![0u8; 9 * 24];
        for row in 0..9 {
            weights[row * 24] = 1;
        }
        vm.l2_write(0x3000_0000, &weights).expect("weights");
        vm.l2_write(0x5000_0000, &[0]).expect("zero point");
        let act0: Vec<u8> = [1.0f32, 1.0, 0.0, 0.0, 0.0, 255.0, 0.0]
            .iter()
            .flat_map(|v| f32_to_f16(*v).to_le_bytes())
            .collect();
        vm.l2_write(0x4000_0000, &act0).expect("act0 params");
        let cfg = ConvState {
            if_addr: 0x2000_0000,
            if_shape: pack_shape(1, 1, 3, 3),
            if_datatype: 2,
            if_offset: 0,
            if_quant: 1,
            weights_addr: 0x3000_0000,
            bias_addr: 0x5000_0000,
            kernel_h: 3,
            kernel_w: 3,
            stride_w: 1,
            stride_h: 1,
            padded_h: 3,
            padded_w: 3,
            out_channels: 1,
            out_shape: pack_shape(1, 1, 1, 1),
            act0_addr: 0x4000_0000,
            act0_shift: 4,
            act0_datatype: 2,
            act0_target: 1,
            store_addr: 0x1000_1000,
            store_datatype: 1,
            dest_target: 0,
            weight_group: 1,
            ..Default::default()
        };
        // Each kernel row sums 3 * 5 = 15 and is shifted right by four
        // separately, so the psum is 0 (a total shift would give 2).
        vm.conv_compute(cfg, 2).expect("first pass");
        assert_eq!(vm.psum(), &[0]);
        // The second pass accumulates the high byte plane (3 * 2 * 16 per
        // row) and applies ACT0 with a shift of four: 288 / 16 = 18.
        let cfg = ConvState {
            dest_target: 1,
            load_psum: true,
            if_offset: 0x200,
            if_quant: 2,
            ..cfg
        };
        vm.conv_compute(cfg, 1).expect("second pass");
        let out = vm.l2_read(0x1000_1000, 2).expect("output");
        assert_eq!(
            u16::from_le_bytes([out[0], out[1]]),
            f32_to_f16(18.0),
            "ACT0 output"
        );
    }

    #[test]
    fn conv_and_pdp_pipeline_math() {
        let bus = MemBus::new("vm-test");
        let mut vm = Vm::new(&bus, 2);
        vm.l2_write(0x1000_0000, &[1, 2, 3, 4]).expect("input");
        vm.l2_write(0x2000_0000, &[2]).expect("weight");
        vm.l2_write(0x5000_0000, &[0]).expect("zero point");
        let act0: Vec<u8> = [1.0f32, 1.0, 0.0, 0.0, 0.0, 255.0, 0.0]
            .iter()
            .flat_map(|v| f32_to_f16(*v).to_le_bytes())
            .collect();
        vm.l2_write(0x3000_0000, &act0).expect("act0 params");
        let cfg = ConvState {
            if_addr: 0x1000_0000,
            if_shape: pack_shape(1, 1, 2, 2),
            weights_addr: 0x2000_0000,
            bias_addr: 0x5000_0000,
            kernel_h: 1,
            kernel_w: 1,
            stride_w: 1,
            stride_h: 1,
            padded_h: 2,
            padded_w: 2,
            out_channels: 1,
            out_shape: pack_shape(1, 1, 2, 2),
            act0_addr: 0x3000_0000,
            act0_shift: 0,
            act0_datatype: 0,
            act0_target: 1,
            store_addr: 0x1000_1000,
            store_datatype: 0,
            dest_target: 1,
            weight_group: 1,
            ..Default::default()
        };
        vm.conv_compute(cfg, 0).expect("conv");
        assert_eq!(vm.l2_read(0x1000_1000, 4).expect("conv out"), [2, 4, 6, 8]);

        vm.psum = (1..=16i32).collect();
        let pdp_act0: Vec<u8> = [1.0f32, 1.0, 0.0, 0.0, 0.0, 255.0, 0.0]
            .iter()
            .flat_map(|v| f32_to_f16(*v).to_le_bytes())
            .collect();
        vm.l2_write(0x4000_0000, &pdp_act0)
            .expect("pool act0 params");
        let pdp = PdpState {
            kernel_h: 2,
            kernel_w: 2,
            stride_w: 2,
            stride_h: 2,
            in_shape: pack_shape(1, 1, 4, 4),
            out_shape: pack_shape(1, 1, 2, 2),
            params_addr: 0x4000_0000,
            shift: 0,
            mode: 2,
            store_addr: 0x1000_2000,
            act0_datatype: 0,
            ..Default::default()
        };
        vm.pdp_compute(pdp).expect("pool");
        assert_eq!(
            vm.l2_read(0x1000_2000, 4).expect("pool out"),
            [6, 8, 14, 16]
        );
    }

    #[test]
    fn compute_instructions_fault_as_unsupported() {
        let mut program = Program::new();
        // Mode 1 (a non-conv PU mode) is not modeled.
        program.push("PU_COMPUTE_CONF", &[("mode", 1)]);
        program.push("PU_COMPUTE", &[("tcu_id", 0)]);
        with_vm(&program, 100, |_, _, result| match result {
            Err(Fault::Unsupported { mnemonic, .. }) => {
                assert!(mnemonic.starts_with("PU_COMPUTE"), "{mnemonic}")
            }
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
    fn float16_conversions_match_ieee() {
        let cases: &[(f32, u16)] = &[
            (0.0, 0x0000),
            (-0.0, 0x8000),
            (1.0, 0x3c00),
            (-2.0, 0xc000),
            (65504.0, 0x7bff),
            (65520.0, 0x7c00),
            (2f32.powi(-24), 0x0001),
            (2f32.powi(-25), 0x0000),
            (3.0 * 2f32.powi(-25), 0x0002),
            (1.0 + 2f32.powi(-10), 0x3c01),
            (1.0 + 2f32.powi(-11), 0x3c00),
            (1e-8, 0x0000),
            (f32::from_bits(0x4049_0fd0), 0x4248),
            (-0.1, 0xae66),
            (f32::INFINITY, 0x7c00),
            (f32::NEG_INFINITY, 0xfc00),
        ];
        for (value, bits) in cases {
            assert_eq!(f32_to_f16(*value), *bits, "f32 {value} -> f16");
        }
        assert_eq!(f32_to_f16(f32::NAN), 0x7e00);
        assert_eq!(f32_to_f16(-f32::NAN), 0xfe00);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x0001), 2f32.powi(-24));
        assert_eq!(f16_to_f32(0x7bff), 65504.0);
        assert_eq!(f16_to_f32(0xfc00), f32::NEG_INFINITY);
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    fn l2_program(l2_datatype: u32, ddr_datatype: u32, ddr_store: u32, w: u32) -> Program {
        let mut program = Program::new();
        program
            .push("LUI", &[("rd", 1), ("imm", 0x10000)])
            .push("LUI", &[("rd", 2), ("imm", 2)])
            .push("ADDI", &[("rd", 3), ("rs", 0), ("imm", w)])
            .push("ADDI", &[("rd", 4), ("rs", 0), ("imm", 1)])
            .push("ADDI", &[("rd", 5), ("rs", 0), ("imm", 1)])
            .push("ADDI", &[("rd", 6), ("rs", 0), ("imm", 1)])
            .push(
                "SS_PACK_SHAPE",
                &[("rn", 4), ("rc", 5), ("rh", 6), ("rw", 3), ("rss", 1)],
            )
            .push(
                "L2_LOAD_CONF",
                &[
                    ("rstride_d", 0),
                    ("rstride_s", 0),
                    ("l2_datatype", l2_datatype),
                    ("ddr_datatype", ddr_datatype),
                ],
            )
            .push("L2_LOAD", &[("raddr_d", 1), ("raddr_s", 2), ("rshape", 1)])
            .push("LUI", &[("rd", 7), ("imm", ddr_store >> 12)])
            .push("ADDI", &[("rd", 7), ("rs", 7), ("imm", ddr_store & 0xfff)])
            .push(
                "L2_STORE_CONF",
                &[
                    ("rstride_d", 0),
                    ("rstride_s", 0),
                    ("l2_datatype", l2_datatype),
                    ("ddr_datatype", ddr_datatype),
                ],
            )
            .push("L2_STORE", &[("raddr_d", 7), ("raddr_s", 1), ("rshape", 1)])
            .push("END", &[("rs", 0)]);
        program
    }

    #[test]
    fn l2_load_store_raw_bytes() {
        let payload: Vec<u8> = (0..16u8).collect();
        let program = l2_program(0, 0, 0x2100, 16);
        let data = vec![(0x2000u32, payload.clone())];
        with_vm_data(&program, &data, 100, |vm, bus, result| {
            expect_end(&result);
            assert_eq!(vm.l2_read(0x1000_0000, 16).expect("l2"), payload.as_slice());
            let out = bus.read_bytes(0x2100, 16, 2).expect("ddr");
            assert_eq!(out, payload);
        });
    }

    #[test]
    fn l2_load_store_convert_f32_f16() {
        let values: [f32; 4] = [1.0, -2.5, 0.25, 65504.0];
        let mut bytes = Vec::new();
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        let program = l2_program(1, 2, 0x2200, 4);
        let data = vec![(0x2000u32, bytes)];
        with_vm_data(&program, &data, 100, |vm, bus, result| {
            expect_end(&result);
            let expected: Vec<u8> = values
                .iter()
                .flat_map(|v| f32_to_f16(*v).to_le_bytes())
                .collect();
            assert_eq!(
                vm.l2_read(0x1000_0000, expected.len()).expect("l2"),
                expected.as_slice()
            );
            let out = bus.read_bytes(0x2200, expected.len() * 2, 2).expect("ddr");
            for (i, value) in values.iter().enumerate() {
                let got = f32::from_le_bytes([
                    out[i * 4],
                    out[i * 4 + 1],
                    out[i * 4 + 2],
                    out[i * 4 + 3],
                ]);
                assert_eq!(got, f16_to_f32(f32_to_f16(*value)));
            }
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
