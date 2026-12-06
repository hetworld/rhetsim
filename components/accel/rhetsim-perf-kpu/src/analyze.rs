//! Count-only replay of functional KPU job traces.
//!
//! The replay executes only the scalar/control/configuration part of the
//! GNNE program and derives the accelerator work (MACs, element operations,
//! L2/DDR traffic) from the configuration instructions. It never executes
//! the functional conv/PDP/MFU math and never touches guest memory: all
//! data it needs is in the trace.
//!
//! The replay's dynamic instruction count is compared with the functional
//! interpreter's step count for the same job. Any divergence fails the
//! analysis, so the report cannot silently mix functional and performance
//! results from different execution paths.

use crate::work::KpuWork;
use rhetsim_accel_kpu::isa::{self, Decoded};
use rhetsim_accel_kpu::vm::{ConvState, L2Config, L2LoadWConfig, MfuAct1Config, PdpState, Strides};
use std::collections::HashMap;
use std::fmt;

/// One completed job's trace for the independent analysis.
///
/// The functional model records the input data the model needs and nothing
/// else: the patched GNNE program, the CPU-visible tensor table that was
/// mirrored into L2 bank 0, and the functional instruction count. The
/// performance crate replays this trace in count-only mode and cross-checks
/// its own instruction count against `functional_steps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KpuJobTrace {
    pub start_pc: u32,
    pub end_pc: u32,
    /// Dynamic instruction count reported by the functional interpreter.
    pub functional_steps: u64,
    /// Program bytes covering `[start_pc, end_pc]` (patched DDR image).
    pub program: Vec<u8>,
    /// The CPU-visible tensor-address table mirrored into L2 bank 0.
    pub tensor_table: Vec<u8>,
}

/// Result of analysing one or more job traces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Analysis {
    pub work: KpuWork,
    /// Sum of the functional interpreters' step counts.
    pub functional_steps: u64,
    /// Sum of the independent replay's instruction counts.
    pub replay_steps: u64,
    /// Traced jobs.
    pub jobs: usize,
}

/// Why a trace could not be analysed.
#[derive(Debug)]
pub enum AnalyzeError {
    NoTraces,
    EmptyProgram {
        job: usize,
    },
    MissingTensorTable {
        job: usize,
    },
    ProgramOutOfRange {
        job: usize,
        pc: u32,
    },
    Decode {
        job: usize,
        pc: u32,
    },
    StepMismatch {
        job: usize,
        functional: u64,
        replay: u64,
    },
    StepLimit {
        job: usize,
        steps: u64,
    },
    ProgramCounterBelowStart {
        job: usize,
        pc: u32,
        start: u32,
    },
    DivideByZero {
        job: usize,
        pc: u32,
        mnemonic: &'static str,
    },
    Unsupported {
        job: usize,
        pc: u32,
        mnemonic: &'static str,
    },
    BadConfig {
        job: usize,
        pc: u32,
        reason: &'static str,
    },
}

impl fmt::Display for AnalyzeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AnalyzeError::NoTraces => write!(f, "no KPU job traces"),
            AnalyzeError::EmptyProgram { job } => {
                write!(f, "job {job}: empty program snapshot")
            }
            AnalyzeError::MissingTensorTable { job } => {
                write!(f, "job {job}: missing 512-byte tensor table")
            }
            AnalyzeError::ProgramOutOfRange { job, pc } => {
                write!(f, "job {job}: pc {pc:#010x} outside the program snapshot")
            }
            AnalyzeError::Decode { job, pc } => {
                write!(f, "job {job}: undecodable instruction at pc {pc:#010x}")
            }
            AnalyzeError::StepMismatch {
                job,
                functional,
                replay,
            } => write!(
                f,
                "job {job}: replay executed {replay} instructions, functional model {functional}"
            ),
            AnalyzeError::StepLimit { job, steps } => {
                write!(f, "job {job}: replay exceeded its step budget at {steps}")
            }
            AnalyzeError::ProgramCounterBelowStart { job, pc, start } => {
                write!(f, "job {job}: pc {pc:#010x} below start {start:#010x}")
            }
            AnalyzeError::DivideByZero { job, pc, mnemonic } => {
                write!(f, "job {job}: {mnemonic} by zero at pc {pc:#010x}")
            }
            AnalyzeError::Unsupported { job, pc, mnemonic } => write!(
                f,
                "job {job}: unsupported instruction {mnemonic} at pc {pc:#010x}"
            ),
            AnalyzeError::BadConfig { job, pc, reason } => {
                write!(f, "job {job}: bad configuration at pc {pc:#010x}: {reason}")
            }
        }
    }
}

impl std::error::Error for AnalyzeError {}

/// Result of replaying one job without a functional step oracle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct JobReplay {
    pub work: KpuWork,
    pub steps: u64,
}

/// Replay a single job's program/table without a functional step oracle.
///
/// This is the performance device's entry point: the program and tensor
/// table come from the device's own DDR snapshot, and `step_limit` is the
/// same budget the functional interpreter would use.
pub fn replay_job(
    job: usize,
    program: &[u8],
    tensor_table: &[u8],
    start_pc: u32,
    end_pc: u32,
    step_limit: u64,
) -> Result<JobReplay, AnalyzeError> {
    if program.is_empty() {
        return Err(AnalyzeError::EmptyProgram { job });
    }
    if tensor_table.len() != 512 {
        return Err(AnalyzeError::MissingTensorTable { job });
    }
    if end_pc < start_pc {
        return Err(AnalyzeError::ProgramCounterBelowStart {
            job,
            pc: end_pc,
            start: start_pc,
        });
    }
    let mut replay = Replay::new(program, tensor_table, start_pc, end_pc);
    let steps = replay.run(job, step_limit)?;
    Ok(JobReplay {
        work: replay.work,
        steps,
    })
}

/// Replay every trace and cross-check its instruction count.
pub fn analyze(traces: &[KpuJobTrace]) -> Result<Analysis, AnalyzeError> {
    if traces.is_empty() {
        return Err(AnalyzeError::NoTraces);
    }
    let mut work = KpuWork::default();
    let mut functional_steps = 0u64;
    let mut replay_steps = 0u64;
    for (job, trace) in traces.iter().enumerate() {
        let (job_work, steps) = analyze_job(job, trace)?;
        work.accumulate(&job_work);
        work.jobs = work.jobs.saturating_add(1);
        functional_steps = functional_steps.saturating_add(trace.functional_steps);
        replay_steps = replay_steps.saturating_add(steps);
    }
    Ok(Analysis {
        work,
        functional_steps,
        replay_steps,
        jobs: traces.len(),
    })
}

fn analyze_job(job: usize, trace: &KpuJobTrace) -> Result<(KpuWork, u64), AnalyzeError> {
    match replay_job(
        job,
        &trace.program,
        &trace.tensor_table,
        trace.start_pc,
        trace.end_pc,
        trace.functional_steps,
    ) {
        Ok(replay) if replay.steps == trace.functional_steps => Ok((replay.work, replay.steps)),
        Ok(replay) => Err(AnalyzeError::StepMismatch {
            job,
            functional: trace.functional_steps,
            replay: replay.steps,
        }),
        Err(AnalyzeError::StepLimit { job, steps }) => Err(AnalyzeError::StepMismatch {
            job,
            functional: trace.functional_steps,
            replay: steps,
        }),
        Err(other) => Err(other),
    }
}

struct Shape {
    n: u32,
    c: u32,
    h: u32,
    w: u32,
}

fn unpack_shape(value: u64) -> Shape {
    Shape {
        n: ((value >> 48) & 0xffff) as u32,
        c: ((value >> 32) & 0xffff) as u32,
        h: ((value >> 16) & 0xffff) as u32,
        w: (value & 0xffff) as u32,
    }
}

fn strides(value: u64) -> Strides {
    Strides {
        n: ((value >> 32) & 0xffff) as u32,
        c: ((value >> 16) & 0xffff) as u32,
        h: (value & 0xffff) as u32,
    }
}

enum Flow {
    Next(u32),
    Stop,
}

struct Replay<'a> {
    program: &'a [u8],
    start_pc: u32,
    end_pc: u32,
    gpr: [u32; 32],
    shape: [u64; 8],
    l2: HashMap<u32, u8>,
    l2_load_conf: L2Config,
    l2_store_conf: L2Config,
    l2_load_w_conf: L2LoadWConfig,
    conv: ConvState,
    pdp: PdpState,
    mfu: MfuAct1Config,
    weight_rows: Vec<(u32, u32)>,
    pc: u32,
    work: KpuWork,
}

impl<'a> Replay<'a> {
    fn new(program: &'a [u8], tensor_table: &[u8], start_pc: u32, end_pc: u32) -> Self {
        let mut l2 = HashMap::new();
        for (index, byte) in tensor_table.iter().enumerate() {
            l2.insert(index as u32, *byte);
        }
        // The functional model mirrors the 512-byte tensor table into L2
        // bank 0 before every job; the probe/device input carries that table.
        let work = KpuWork {
            ddr_read_bytes: tensor_table.len() as u64,
            l2_write_bytes: tensor_table.len() as u64,
            ..KpuWork::default()
        };
        Self {
            program,
            start_pc,
            end_pc,
            gpr: [0; 32],
            shape: [0; 8],
            l2,
            l2_load_conf: L2Config::default(),
            l2_store_conf: L2Config::default(),
            l2_load_w_conf: L2LoadWConfig::default(),
            conv: ConvState::default(),
            pdp: PdpState::default(),
            mfu: MfuAct1Config::default(),
            weight_rows: Vec::new(),
            pc: start_pc,
            work,
        }
    }

    /// Execute until the program stops or `step_limit` instructions are
    /// reached. The step limit is the functional interpreter's budget.
    fn run(&mut self, job: usize, step_limit: u64) -> Result<u64, AnalyzeError> {
        let mut steps = 0u64;
        loop {
            if self.pc > self.end_pc {
                break;
            }
            if self.pc < self.start_pc {
                return Err(AnalyzeError::ProgramCounterBelowStart {
                    job,
                    pc: self.pc,
                    start: self.start_pc,
                });
            }
            if steps >= step_limit {
                return Err(AnalyzeError::StepLimit { job, steps });
            }
            let (insn, used) = self.fetch(job)?;
            steps += 1;
            match self.execute(job, &insn, used)? {
                Flow::Next(pc) => self.pc = pc,
                Flow::Stop => break,
            }
        }
        Ok(steps)
    }

    fn fetch(&mut self, job: usize) -> Result<(Decoded, usize), AnalyzeError> {
        let offset = self.pc.wrapping_sub(self.start_pc) as usize;
        if offset + 2 > self.program.len() {
            return Err(AnalyzeError::ProgramOutOfRange { job, pc: self.pc });
        }
        let half = u16::from_le_bytes([self.program[offset], self.program[offset + 1]]);
        let opcode = (half & 0x7f) as u8;
        let used = if isa::is_16bit(opcode) { 2 } else { 4 };
        if offset + used > self.program.len() {
            return Err(AnalyzeError::ProgramOutOfRange { job, pc: self.pc });
        }
        let (insn, _) = isa::decode(&self.program[offset..offset + used], 0)
            .ok_or(AnalyzeError::Decode { job, pc: self.pc })?;
        self.work.instructions = self.work.instructions.saturating_add(1);
        self.work.fetch_bytes = self.work.fetch_bytes.saturating_add(2 + used as u64);
        let classes = &mut self.work.instruction_classes;
        match classify(insn.mnemonic()) {
            InsnClass::Scalar => classes.scalar = classes.scalar.saturating_add(1),
            InsnClass::Control => classes.control = classes.control.saturating_add(1),
            InsnClass::L2 => classes.l2 = classes.l2.saturating_add(1),
            InsnClass::Conv => classes.conv = classes.conv.saturating_add(1),
            InsnClass::Mfu => classes.mfu = classes.mfu.saturating_add(1),
            InsnClass::Pdp => classes.pdp = classes.pdp.saturating_add(1),
        }
        Ok((insn, used))
    }

    fn value(&self, insn: &Decoded, name: &str) -> u32 {
        insn.value(name).unwrap_or(0)
    }

    fn gpr(&self, index: usize) -> u32 {
        self.gpr[index.min(31)]
    }

    fn set_gpr(&mut self, index: usize, value: u32) {
        let index = index.min(31);
        if index != 0 {
            self.gpr[index] = value;
        }
    }

    fn shape(&self, index: usize) -> u64 {
        self.shape[index.min(7)]
    }

    fn execute(&mut self, job: usize, insn: &Decoded, used: usize) -> Result<Flow, AnalyzeError> {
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
                    return Err(AnalyzeError::DivideByZero {
                        job,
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
                    return Err(AnalyzeError::DivideByZero {
                        job,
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
                    return Err(AnalyzeError::DivideByZero {
                        job,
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
                    return Err(AnalyzeError::DivideByZero {
                        job,
                        pc,
                        mnemonic: "REMU",
                    });
                }
                self.set_gpr(rd, a % b);
            }
            "LB" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = self.l2_read(addr, 1)?[0] as i8 as i32 as u32;
                self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(1);
                self.set_gpr(rd, value);
            }
            "LBU" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let value = u32::from(self.l2_read(addr, 1)?[0]);
                self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(1);
                self.set_gpr(rd, value);
            }
            "LH" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.l2_read(addr, 2)?;
                self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(2);
                self.set_gpr(rd, i16::from_le_bytes([bytes[0], bytes[1]]) as i32 as u32);
            }
            "LHU" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.l2_read(addr, 2)?;
                self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(2);
                self.set_gpr(rd, u32::from(u16::from_le_bytes([bytes[0], bytes[1]])));
            }
            "LW" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                let bytes = self.l2_read(addr, 4)?;
                self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(4);
                self.set_gpr(
                    rd,
                    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                );
            }
            "SB" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.l2_write(addr, &[self.gpr(rd) as u8]);
                self.work.l2_write_bytes = self.work.l2_write_bytes.saturating_add(1);
            }
            "SH" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.l2_write(addr, &(self.gpr(rd) as u16).to_le_bytes());
                self.work.l2_write_bytes = self.work.l2_write_bytes.saturating_add(2);
            }
            "SW" => {
                let addr = self.gpr(rs).wrapping_add(off12);
                self.l2_write(addr, &self.gpr(rd).to_le_bytes());
                self.work.l2_write_bytes = self.work.l2_write_bytes.saturating_add(4);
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
            "END" | "INTR" => return Ok(Flow::Stop),
            "FENCE" | "FENCE_I" => {}
            "CCR_DECL" | "CCR_SET" | "CCR_CLR" => {}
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
                let packed = (u64::from(self.gpr(self.value(insn, "rn") as usize)) << 32)
                    | (u64::from(self.gpr(self.value(insn, "rc") as usize)) << 16)
                    | u64::from(self.gpr(self.value(insn, "rh") as usize));
                if let Some(slot) = self.shape.get_mut(rss) {
                    *slot = packed;
                }
            }
            "MMU_CONF" => {}
            "MMU_SETID" => {
                let mmu_id = self.value(insn, "mmu_id");
                let bank = (mmu_id & 0xf) << 28;
                self.set_gpr(rd, bank | (self.gpr(rd) & 0x0fff_ffff));
            }
            "L2_LOAD_CONF" | "L2_STORE_CONF" => {
                let conf = L2Config {
                    stride_d: strides(self.shape(self.value(insn, "rstride_d") as usize)),
                    stride_s: strides(self.shape(self.value(insn, "rstride_s") as usize)),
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
                let shape = unpack_shape(self.shape(self.value(insn, "rshape") as usize));
                let conf = self.l2_load_conf;
                self.account_l2_transfer(job, pc, shape, conf, true)?;
            }
            "L2_STORE" => {
                let shape = unpack_shape(self.shape(self.value(insn, "rshape") as usize));
                let conf = self.l2_store_conf;
                self.account_l2_transfer(job, pc, shape, conf, false)?;
            }
            "L2_LOAD_W" => {
                let l2_addr = self.gpr(self.value(insn, "raddr_d") as usize);
                let valid_c_num = self.gpr(self.value(insn, "rvalid_c_num") as usize);
                self.conv.weight_group = valid_c_num.saturating_add(1);
                if let Some(slot) = self
                    .weight_rows
                    .iter_mut()
                    .find(|(addr, _)| *addr == l2_addr)
                {
                    slot.1 = valid_c_num.saturating_add(1);
                } else {
                    self.weight_rows
                        .push((l2_addr, valid_c_num.saturating_add(1)));
                }
                let cfg = self.l2_load_w_conf;
                self.account_l2_load_w(job, pc, valid_c_num, cfg)?;
            }
            "MFU_ACT1_CONF_STRIDE" => {}
            "MFU_ACT1_CONF_SRC1" => {
                if self.value(insn, "sid") == 0 {
                    self.mfu.right_repeats =
                        self.gpr(self.value(insn, "rright_repeats") as usize).max(1);
                    self.mfu.slice_repeats =
                        self.gpr(self.value(insn, "rslice_repeats") as usize).max(1);
                }
            }
            "MFU_ACT1_CONF_SRC2" => {
                if self.value(insn, "sid") == 0 {
                    self.mfu.src_shape = self.shape(self.value(insn, "rshape") as usize);
                }
            }
            "MFU_ACT1_CONF_DEST" => {
                self.mfu.dest_len = self.gpr(self.value(insn, "rlen") as usize);
                self.mfu.dest_shape = self.shape(self.value(insn, "rshape") as usize);
            }
            "MFU_ACT1_CONF_DEQ" => {
                let sid = self.value(insn, "sid") as usize;
                let quant_type = self.value(insn, "quant_type") as u8;
                let scale = self.gpr(self.value(insn, "rscale") as usize) as u16;
                let bias = self.gpr(self.value(insn, "rbias") as usize) as u16;
                let shift = self.value(insn, "rshift_bits") as u8;
                if let Some(slot) = self.mfu.deq_type.get_mut(sid) {
                    *slot = quant_type;
                }
                if let Some(slot) = self.mfu.deq_scale.get_mut(sid) {
                    *slot = scale;
                }
                if let Some(slot) = self.mfu.deq_bias.get_mut(sid) {
                    *slot = bias;
                }
                if let Some(slot) = self.mfu.deq_shift.get_mut(sid) {
                    *slot = shift;
                }
            }
            "MFU_ACT1_CONF_QUANT" => {
                self.mfu.quant_type = self.value(insn, "quant_type") as u8;
                self.mfu.quant_shift = self.value(insn, "rshift_bits") as u8;
            }
            "MFU_ACT1_CONF" => {
                self.mfu.funct4 = self.value(insn, "funct4") as u8;
                self.mfu.is_by_channel = self.value(insn, "is_by_channel") != 0;
                self.mfu.is_16_segments = self.value(insn, "is_16_segments") != 0;
            }
            "MFU_ACT1_COMPUTE" => {
                let src2 = self.gpr(self.value(insn, "raddr_s2") as usize);
                let cfg = self.mfu;
                self.account_mfu(cfg, src2);
            }
            "DM_LOAD_L1_CONF" => {
                self.conv.if_datatype = self.value(insn, "datatype") as u8;
                let stride = strides(self.shape(self.value(insn, "rstride_s") as usize));
                self.conv.if_c_stride = stride.c.saturating_mul(stride.h);
                self.conv.if_row_stride = stride.h;
            }
            "DM_LOAD_L1" => {
                self.conv.if_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                self.conv.if_shape = self.shape(self.value(insn, "rshape") as usize);
            }
            "DM_LOAD_W_CONF" => {
                self.conv.kernel_h = self.value(insn, "kernel_h");
                self.conv.kernel_w = self.value(insn, "kernel_w");
                let oc_stride = self.gpr(self.value(insn, "rstride_oc") as usize);
                self.conv.weight_oc_stride = oc_stride;
                self.pdp.weight_oc_stride = oc_stride;
            }
            "DM_LOAD_W_CONF2" => {
                self.conv.weight_groups = self.gpr(self.value(insn, "rgroups") as usize);
                self.conv.oc_per_group = self.gpr(self.value(insn, "rgoc") as usize);
                self.conv.out_channels = self
                    .conv
                    .weight_groups
                    .saturating_mul(self.conv.oc_per_group);
            }
            "PU_W_CONF" => {
                self.conv.kernel_h = self.value(insn, "kernel_h");
                self.conv.kernel_w = self.value(insn, "kernel_w");
            }
            "DM_LOAD_W_CONF_DEQ" => {}
            "DM_LOAD_W" => {
                let weights_addr = self.gpr(self.value(insn, "raddr_s") as usize);
                let bias_addr = self.gpr(self.value(insn, "raddr_bw") as usize);
                if self.value(insn, "dest_type") != 0 {
                    self.pdp.weights_addr = weights_addr;
                    self.pdp.bias_addr = bias_addr;
                } else {
                    self.conv.weights_addr = weights_addr;
                    self.conv.bias_addr = bias_addr;
                    if let Some((_, rows)) = self
                        .weight_rows
                        .iter()
                        .rev()
                        .find(|(addr, _)| *addr == self.conv.weights_addr)
                    {
                        self.conv.weight_group = *rows;
                    }
                }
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
                let stride = strides(self.shape(self.value(insn, "rstride_d") as usize));
                self.conv.pending_store_c_stride = stride.c.saturating_mul(stride.h);
                self.conv.pending_store_row_stride = stride.h;
            }
            "DM_STORE_OF" => {
                let channel = self.value(insn, "src_channel");
                let addr = self.gpr(self.value(insn, "raddr_d") as usize);
                let datatype = self.conv.pending_store_datatype;
                if channel == 0 {
                    self.conv.store_addr = addr;
                    self.conv.store_datatype = datatype;
                    self.conv.store_c_stride = self.conv.pending_store_c_stride;
                    self.conv.store_row_stride = self.conv.pending_store_row_stride;
                } else {
                    self.pdp.store_addr = addr;
                    self.pdp.store_datatype = datatype;
                    self.pdp.store_c_stride = self.conv.pending_store_c_stride;
                    self.pdp.store_row_stride = self.conv.pending_store_row_stride;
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
                self.conv.if_zero_point = self.gpr(self.value(insn, "rbx") as usize);
            }
            "PU_FETCHIF_CONF3" => {
                let padded = unpack_shape(self.shape(self.value(insn, "rshape") as usize));
                self.conv.padded_h = padded.h;
                self.conv.padded_w = padded.w;
                self.conv.if_offset = self.gpr(self.value(insn, "raddr_s") as usize);
            }
            "PU_FETCHIF_CONF4" => {
                let sspad = unpack_shape(self.shape(self.value(insn, "sspad") as usize));
                self.conv.pad_top = sspad.n;
                self.conv.pad_bottom = sspad.c;
                self.conv.pad_left = sspad.h;
                self.conv.pad_right = sspad.w;
            }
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
                self.account_conv(job, pc, cfg)?;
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
                self.pdp.pad_top = sspad.n;
                self.pdp.pad_bottom = sspad.c;
                self.pdp.pad_left = sspad.h;
                self.pdp.pad_right = sspad.w;
            }
            "PU_PDP0_CONF_DEQ" => {
                self.pdp.if_quant = self.value(insn, "quant_type") as u8;
                self.pdp.if_zero_point = self.gpr(self.value(insn, "rbx") as usize);
            }
            "PU_PDP0_OF_CONF" => {
                self.pdp.out_shape = self.shape(self.value(insn, "rshape_d") as usize);
            }
            "PU_PDP0_COMPUTE" => {
                let cfg = self.pdp;
                self.account_pdp(job, pc, cfg)?;
            }
            other => {
                return Err(AnalyzeError::Unsupported {
                    job,
                    pc,
                    mnemonic: other,
                })
            }
        }
        Ok(Flow::Next(pc_next))
    }

    fn l2_read(&self, addr: u32, len: usize) -> Result<Vec<u8>, AnalyzeError> {
        Ok((0..len)
            .map(|index| *self.l2.get(&addr.wrapping_add(index as u32)).unwrap_or(&0))
            .collect())
    }

    fn l2_write(&mut self, addr: u32, data: &[u8]) {
        for (index, byte) in data.iter().enumerate() {
            self.l2.insert(addr.wrapping_add(index as u32), *byte);
        }
    }

    fn account_l2_transfer(
        &mut self,
        job: usize,
        pc: u32,
        shape: Shape,
        cfg: L2Config,
        load: bool,
    ) -> Result<(), AnalyzeError> {
        if shape.n == 0 || shape.c == 0 || shape.h == 0 || shape.w == 0 {
            return Ok(());
        }
        let convert = cfg.l2_datatype == 1 && cfg.ddr_datatype == 2;
        let element = if cfg.l2_datatype == 0 { 1u64 } else { 2u64 };
        let row_bytes = u64::from(shape.w) * element;
        let rows = u64::from(shape.n)
            .saturating_mul(u64::from(shape.c))
            .saturating_mul(u64::from(shape.h));
        let _ = (job, pc);
        if load && convert {
            self.work.ddr_read_bytes = self
                .work
                .ddr_read_bytes
                .saturating_add(rows.saturating_mul(row_bytes * 2));
            self.work.l2_write_bytes = self
                .work
                .l2_write_bytes
                .saturating_add(rows.saturating_mul(row_bytes));
        } else if !load && convert {
            self.work.l2_read_bytes = self
                .work
                .l2_read_bytes
                .saturating_add(rows.saturating_mul(row_bytes));
            self.work.ddr_write_bytes = self
                .work
                .ddr_write_bytes
                .saturating_add(rows.saturating_mul(row_bytes * 2));
        } else if load {
            self.work.ddr_read_bytes = self
                .work
                .ddr_read_bytes
                .saturating_add(rows.saturating_mul(row_bytes));
            self.work.l2_write_bytes = self
                .work
                .l2_write_bytes
                .saturating_add(rows.saturating_mul(row_bytes));
        } else {
            self.work.l2_read_bytes = self
                .work
                .l2_read_bytes
                .saturating_add(rows.saturating_mul(row_bytes));
            self.work.ddr_write_bytes = self
                .work
                .ddr_write_bytes
                .saturating_add(rows.saturating_mul(row_bytes));
        }
        Ok(())
    }

    fn account_l2_load_w(
        &mut self,
        job: usize,
        pc: u32,
        valid_c_num: u32,
        cfg: L2LoadWConfig,
    ) -> Result<(), AnalyzeError> {
        if cfg.enable_decompress || cfg.ddr_datatype == 3 || cfg.ddr_datatype == 4 {
            return Err(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "compressed weights are not modeled",
            });
        }
        let element = match cfg.ddr_datatype {
            0 => 1u64,
            1 | 5 => 2,
            2 => 4,
            _ => {
                return Err(AnalyzeError::BadConfig {
                    job,
                    pc,
                    reason: "unsupported weight datatype",
                })
            }
        };
        let len = u64::from(cfg.len_decompressed);
        if len == 0 {
            return Ok(());
        }
        let l2_element = if cfg.l2_datatype == 0 { 1u64 } else { 2 };
        let group = u64::from(valid_c_num) + 1;
        let last_index = (len - 1) / group * 24 + (len - 1) % group;
        let l2_bytes = (last_index + 1) * l2_element;
        self.work.ddr_read_bytes = self
            .work
            .ddr_read_bytes
            .saturating_add(len.saturating_mul(element));
        self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(l2_bytes);
        self.work.l2_write_bytes = self.work.l2_write_bytes.saturating_add(l2_bytes);
        Ok(())
    }

    fn account_mfu(&mut self, cfg: MfuAct1Config, src2: u32) {
        let shape = unpack_shape(cfg.dest_shape);
        let len = if cfg.dest_len != 0 {
            cfg.dest_len
        } else {
            shape
                .n
                .saturating_mul(shape.c)
                .saturating_mul(shape.h)
                .saturating_mul(shape.w)
        };
        if len == 0 {
            return;
        }
        let channels = if shape.c > 1 { u64::from(shape.c) } else { 1 };
        let src_element = if cfg.deq_type[0] == 0 || cfg.deq_type[0] == 3 {
            2u64
        } else {
            1
        };
        let src2_element = if cfg.deq_type[1] == 0 || cfg.deq_type[1] == 3 {
            2u64
        } else {
            1
        };
        let out_element = if (1..=2).contains(&cfg.quant_type) {
            1u64
        } else {
            2
        };
        let len = u64::from(len);
        let read_bytes = len
            .saturating_mul(src_element)
            .saturating_add(if src2 != 0 {
                len.saturating_mul(src2_element)
            } else {
                0
            })
            .saturating_add(channels.saturating_mul(14));
        self.work.mfu_elements = self.work.mfu_elements.saturating_add(len);
        self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(read_bytes);
        self.work.l2_write_bytes = self
            .work
            .l2_write_bytes
            .saturating_add(len.saturating_mul(out_element));
    }

    fn account_conv(&mut self, job: usize, pc: u32, cfg: ConvState) -> Result<(), AnalyzeError> {
        if cfg.mode != 0 {
            return Err(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "unsupported PU mode",
            });
        }
        if cfg.dest_target > 1 {
            return Err(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "unsupported PU destination target",
            });
        }
        let to_psum = cfg.dest_target == 0 || cfg.act0_target == 0;
        let out_element = if to_psum || cfg.dest_target == 0 {
            1u64
        } else {
            match cfg.act0_datatype {
                0 => 1,
                2 | 3 => 2,
                _ => {
                    return Err(AnalyzeError::BadConfig {
                        job,
                        pc,
                        reason: "unsupported ACT0 datatype",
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
        let group_size = cfg.weight_group.max(1);
        let groups = cfg.weight_groups.max(1);
        let oc_per_group = cfg.oc_per_group.max(1);
        if groups.saturating_mul(group_size) != c_in {
            return Err(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "convolution group does not cover the input channels",
            });
        }
        let kernel = cfg
            .kernel_h
            .checked_mul(cfg.kernel_w)
            .ok_or(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "kernel size overflow",
            })?;
        let element = if cfg.if_datatype == 2 { 2u64 } else { 1 };
        let (if_c_stride, if_row_stride) = if cfg.if_c_stride != 0 {
            (u64::from(cfg.if_c_stride), u64::from(cfg.if_row_stride))
        } else {
            (u64::from(h_in) * u64::from(w_in), u64::from(w_in))
        };
        let input_len = (u64::from(c_in - 1) * if_c_stride
            + u64::from(h_in - 1) * if_row_stride
            + u64::from(w_in))
            * element;
        let (store_c_stride, store_row_stride) = if cfg.store_c_stride != 0 {
            (
                u64::from(cfg.store_c_stride),
                u64::from(cfg.store_row_stride),
            )
        } else {
            (u64::from(h_out) * u64::from(w_out), u64::from(w_out))
        };
        let store_len = u64::from(c_out - 1) * store_c_stride
            + u64::from(h_out - 1) * store_row_stride
            + u64::from(w_out);
        let weight_row = if kernel != 0 && cfg.weight_oc_stride != 0 {
            u64::from(cfg.weight_oc_stride / kernel)
        } else {
            24
        };
        let weights_len = u64::from(c_out) * u64::from(kernel) * weight_row;
        let _ = cfg.act0_addr;
        let reads = input_len
            .saturating_add(weights_len)
            .saturating_add(u64::from(c_out))
            .saturating_add(if cfg.dest_target == 1 {
                u64::from(c_out) * 14
            } else {
                0
            })
            .saturating_add(if to_psum {
                0
            } else {
                store_len.saturating_mul(out_element)
            });
        self.work.l2_read_bytes = self.work.l2_read_bytes.saturating_add(reads);
        if !to_psum {
            self.work.l2_write_bytes = self
                .work
                .l2_write_bytes
                .saturating_add(store_len.saturating_mul(out_element));
        }
        let _ = job;
        let _ = pc;
        let _kernel = kernel;
        let pad_top = cfg.pad_top;
        let pad_left = cfg.pad_left;
        for oc in 0..c_out {
            let group_index = (oc / oc_per_group).min(groups - 1);
            let ic_base = group_index * group_size;
            let valid_ic = u64::from(c_in.saturating_sub(ic_base).min(group_size));
            for oh in 0..h_out {
                for ow in 0..w_out {
                    let mut taps = 0u64;
                    for kh in 0..cfg.kernel_h {
                        let ih = oh * cfg.stride_h + kh;
                        if ih < pad_top || ih >= h_in + pad_top {
                            continue;
                        }
                        for kw in 0..cfg.kernel_w {
                            let iw = ow * cfg.stride_w + kw;
                            if iw < pad_left || iw >= w_in + pad_left {
                                continue;
                            }
                            taps = taps.saturating_add(1);
                        }
                    }
                    self.work.macs = self.work.macs.saturating_add(taps.saturating_mul(valid_ic));
                }
            }
        }
        if cfg.dest_target != 0 {
            self.work.act0_elements = self
                .work
                .act0_elements
                .saturating_add(u64::from(c_out) * u64::from(h_out) * u64::from(w_out));
        }
        Ok(())
    }

    fn account_pdp(&mut self, job: usize, pc: u32, cfg: PdpState) -> Result<(), AnalyzeError> {
        let out_element = match cfg.act0_datatype {
            0 => 1u64,
            2 | 3 => 2,
            _ => {
                return Err(AnalyzeError::BadConfig {
                    job,
                    pc,
                    reason: "unsupported PDP ACT0 datatype",
                })
            }
        };
        if cfg.mode != 0 && cfg.mode != 2 {
            return Err(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "unsupported PDP mode",
            });
        }
        let fetch = unpack_shape(cfg.in_shape);
        let output = unpack_shape(cfg.out_shape);
        let c = fetch.c;
        let h_in = fetch
            .h
            .saturating_sub(cfg.pad_top)
            .saturating_sub(cfg.pad_bottom);
        let w_in = fetch
            .w
            .saturating_sub(cfg.pad_left)
            .saturating_sub(cfg.pad_right);
        let h_out = output.h;
        let w_out = output.w;
        if c == 0 || h_in == 0 || w_in == 0 || h_out == 0 || w_out == 0 {
            return Ok(());
        }
        let kernel = cfg
            .kernel_h
            .checked_mul(cfg.kernel_w)
            .ok_or(AnalyzeError::BadConfig {
                job,
                pc,
                reason: "PDP kernel overflow",
            })?;
        if cfg.mode == 0 {
            let row_bytes = if kernel != 0 && cfg.weight_oc_stride != 0 {
                u64::from(cfg.weight_oc_stride / kernel)
            } else {
                32
            };
            let weights = u64::from(kernel).saturating_mul(row_bytes);
            self.work.l2_read_bytes = self
                .work
                .l2_read_bytes
                .saturating_add(weights)
                .saturating_add(u64::from(c));
        }
        let (store_c, store_row) = if cfg.store_c_stride != 0 {
            (
                u64::from(cfg.store_c_stride),
                u64::from(cfg.store_row_stride),
            )
        } else {
            (u64::from(h_out) * u64::from(w_out), u64::from(w_out))
        };
        let store_len =
            u64::from(c - 1) * store_c + u64::from(h_out - 1) * store_row + u64::from(w_out);
        let store_bytes = store_len.saturating_mul(out_element);
        self.work.l2_read_bytes = self
            .work
            .l2_read_bytes
            .saturating_add(store_bytes)
            .saturating_add(u64::from(c) * 14);
        self.work.l2_write_bytes = self.work.l2_write_bytes.saturating_add(store_bytes);
        for oh in 0..h_out {
            for ow in 0..w_out {
                for kh in 0..cfg.kernel_h {
                    let ih = (oh * cfg.stride_h + kh) as i32 - cfg.pad_top as i32;
                    if ih < 0 || ih >= h_in as i32 {
                        continue;
                    }
                    for kw in 0..cfg.kernel_w {
                        let iw = (ow * cfg.stride_w + kw) as i32 - cfg.pad_left as i32;
                        if iw < 0 || iw >= w_in as i32 {
                            continue;
                        }
                        if cfg.mode == 2 {
                            self.work.pdp_elements = self.work.pdp_elements.saturating_add(1);
                        } else {
                            self.work.macs = self.work.macs.saturating_add(1);
                        }
                    }
                }
            }
        }
        self.work.act0_elements = self
            .work
            .act0_elements
            .saturating_add(u64::from(c) * u64::from(h_out) * u64::from(w_out));
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InsnClass {
    Scalar,
    Control,
    L2,
    Conv,
    Mfu,
    Pdp,
}

fn classify(mnemonic: &str) -> InsnClass {
    match mnemonic {
        "L2_LOAD" | "L2_STORE" | "L2_LOAD_W" => InsnClass::L2,
        _ if mnemonic.starts_with("MFU_") => InsnClass::Mfu,
        _ if mnemonic.starts_with("PU_PDP0") => InsnClass::Pdp,
        _ if mnemonic.starts_with("PU_")
            || mnemonic.starts_with("DM_")
            || mnemonic.starts_with("ACT0") =>
        {
            InsnClass::Conv
        }
        "LUI" | "AUIPC" | "ADDI" | "ADD" | "SUB" | "MUL" | "DIV" | "DIVU" | "REM" | "REMU"
        | "JAL" | "JALR" | "END" | "INTR" | "FENCE" | "FENCE_I" | "SS_PACK_SHAPE"
        | "SS_PACK_STRIDE" | "MMU_CONF" | "MMU_SETID" | "L2_LOAD_CONF" | "L2_STORE_CONF"
        | "L2_LOAD_W_CONF" => InsnClass::Control,
        _ if mnemonic.starts_with("CCR_") => InsnClass::Control,
        _ => InsnClass::Scalar,
    }
}

fn sign_extend(value: u32, bits: u32) -> u32 {
    let shift = 32 - bits;
    (((value << shift) as i32) >> shift) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_accel_kpu::isa;

    fn program(instructions: &[(&str, &[(&str, u32)])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (mnemonic, fields) in instructions {
            bytes.extend(isa::encode(mnemonic, fields).expect("encode"));
        }
        bytes
    }

    fn trace(program: Vec<u8>, table: Vec<u8>, steps: u64) -> KpuJobTrace {
        KpuJobTrace {
            start_pc: 0x100,
            end_pc: 0x1000,
            functional_steps: steps,
            program,
            tensor_table: table,
        }
    }

    fn table() -> Vec<u8> {
        vec![0u8; 512]
    }

    #[test]
    fn replays_scalar_program_and_cross_checks_steps() {
        let bytes = program(&[
            ("ADDI", &[("rd", 1), ("rs", 0), ("imm", 42)]),
            ("ADD", &[("rd", 2), ("rs1", 1), ("rs2", 1)]),
            ("END", &[("rs", 0)]),
        ]);
        let analysis = analyze(&[trace(bytes, table(), 3)]).expect("analysis");
        assert_eq!(analysis.jobs, 1);
        assert_eq!(analysis.functional_steps, 3);
        assert_eq!(analysis.replay_steps, 3);
        assert_eq!(analysis.work.instructions, 3);
        assert_eq!(analysis.work.instruction_classes.control, 3);
        assert_eq!(analysis.work.jobs, 1);
        assert_eq!(
            analysis.work.ddr_read_bytes, 512,
            "tensor-table mirror is modeled per job"
        );
        assert_eq!(analysis.work.l2_write_bytes, 512);
    }

    #[test]
    fn replay_without_oracle_returns_steps_and_work() {
        let bytes = program(&[
            ("ADDI", &[("rd", 1), ("rs", 0), ("imm", 1)]),
            ("END", &[("rs", 0)]),
        ]);
        let replay = replay_job(0, &bytes, &table(), 0x100, 0x1000, 100).expect("replay");
        assert_eq!(replay.steps, 2);
        assert_eq!(replay.work.instructions, 2);
        assert_eq!(replay.work.ddr_read_bytes, 512);
        assert_eq!(replay.work.l2_write_bytes, 512);
    }

    #[test]
    fn replay_step_limit_is_reported() {
        let bytes = program(&[
            ("ADDI", &[("rd", 1), ("rs", 1), ("imm", 1)]),
            ("BEQ", &[("rs1", 0), ("rs2", 0), ("offset", 0xffc)]),
        ]);
        let err = replay_job(0, &bytes, &table(), 0x100, 0x1000, 10).expect_err("limit");
        match err {
            AnalyzeError::StepLimit { steps, .. } => assert_eq!(steps, 10),
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn step_mismatch_is_rejected() {
        let bytes = program(&[
            ("ADDI", &[("rd", 1), ("rs", 0), ("imm", 1)]),
            ("END", &[("rs", 0)]),
        ]);
        let err = analyze(&[trace(bytes, table(), 3)]).expect_err("mismatch");
        match err {
            AnalyzeError::StepMismatch {
                functional, replay, ..
            } => {
                assert_eq!(functional, 3);
                assert_eq!(replay, 2);
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn branch_control_flow_is_replayed() {
        // ADDI x1, x0, 1; BEQ x1, x0, +0 (not taken, falls through);
        // ADDI x2, x0, 2; END.
        let bytes = program(&[
            ("ADDI", &[("rd", 1), ("rs", 0), ("imm", 1)]),
            ("BEQ", &[("rs1", 1), ("rs2", 0), ("offset", 0)]),
            ("ADDI", &[("rd", 2), ("rs", 0), ("imm", 2)]),
            ("END", &[("rs", 0)]),
        ]);
        let analysis = analyze(&[trace(bytes, table(), 4)]).expect("analysis");
        assert_eq!(analysis.replay_steps, 4);
        assert_eq!(analysis.work.instruction_classes.scalar, 1, "BEQ");
    }

    #[test]
    fn l2_transfer_bytes_are_counted() {
        let bytes = program(&[
            ("LUI", &[("rd", 1), ("imm", 0x10000)]),
            ("LUI", &[("rd", 2), ("imm", 2)]),
            ("ADDI", &[("rd", 3), ("rs", 0), ("imm", 16)]),
            ("ADDI", &[("rd", 4), ("rs", 0), ("imm", 1)]),
            ("ADDI", &[("rd", 5), ("rs", 0), ("imm", 1)]),
            ("ADDI", &[("rd", 6), ("rs", 0), ("imm", 1)]),
            (
                "SS_PACK_SHAPE",
                &[("rn", 4), ("rc", 5), ("rh", 6), ("rw", 3), ("rss", 1)],
            ),
            (
                "L2_LOAD_CONF",
                &[
                    ("rstride_d", 0),
                    ("rstride_s", 0),
                    ("l2_datatype", 0),
                    ("ddr_datatype", 0),
                ],
            ),
            ("L2_LOAD", &[("raddr_d", 1), ("raddr_s", 2), ("rshape", 1)]),
            ("END", &[("rs", 0)]),
        ]);
        let analysis = analyze(&[trace(bytes, table(), 10)]).expect("analysis");
        assert_eq!(analysis.work.ddr_read_bytes, 512 + 16);
        assert_eq!(analysis.work.l2_write_bytes, 512 + 16);
        assert_eq!(analysis.work.instruction_classes.l2, 1);
    }

    #[test]
    fn missing_tensor_table_is_rejected() {
        let bytes = program(&[("END", &[("rs", 0)])]);
        let err = analyze(&[trace(bytes, Vec::new(), 1)]).expect_err("table");
        assert!(matches!(err, AnalyzeError::MissingTensorTable { .. }));
    }
}
