//! Cross-hart atomic tests for the opt-in MTTCG CPU mode.
//!
//! Two harts share a DRAM bus and run hand-encoded RV64 programs. The AMO and
//! LR/SC programs both increment one shared counter; the final value must be
//! the sum of both harts' iterations for the interpreter and JIT engines.

use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_core::bus::mem_bus::MemBus;
use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
use rhetsim_cpu_riscv::{AtomicMonitor, RiscvCpu, RiscvCpuType};
use rhetsim_mem_dram::Dram;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

const MEM_BASE: u64 = 0;
const MEM_SIZE: usize = 1 << 20;
const COUNTER_OFF: u64 = 0x100;
const MAX_STEPS: u64 = 4_000_000;

const T0: u32 = 5;
const T1: u32 = 6;
const T2: u32 = 7;
const T3: u32 = 28;
const T4: u32 = 29;

fn i_type(opcode: u32, rd: u32, funct3: u32, rs1: u32, imm: i32) -> u32 {
    ((imm as u32 & 0xFFF) << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | opcode
}

fn b_type(opcode: u32, funct3: u32, rs1: u32, rs2: u32, offset: i32) -> u32 {
    let imm = offset as u32;
    let b12 = (imm >> 12) & 1;
    let b11 = (imm >> 11) & 1;
    let b10_5 = (imm >> 5) & 0x3F;
    let b4_1 = (imm >> 1) & 0xF;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (funct3 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | opcode
}

fn amo(funct5: u32, rd: u32, funct3: u32, rs1: u32, rs2: u32) -> u32 {
    (funct5 << 27) | (rs2 << 20) | (rs1 << 15) | (funct3 << 12) | (rd << 7) | 0x2F
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    i_type(0x13, rd, 0, rs1, imm)
}

fn bne(rs1: u32, rs2: u32, offset: i32) -> u32 {
    b_type(0x63, 1, rs1, rs2, offset)
}

fn counter_setup() -> u32 {
    // Low memory avoids RISC-V's LUI sign-extension on RV64.
    addi(T2, 0, COUNTER_OFF as i32)
}

/// `amoadd.w t3, t1, (t2)` in a loop, then ecall.
fn amo_program(iterations: u32) -> Vec<u32> {
    vec![
        addi(T0, 0, iterations as i32),
        addi(T1, 0, 1),
        counter_setup(),
        amo(0x00, T3, 2, T2, T1),
        addi(T0, T0, -1),
        bne(T0, 0, -8),
        0x0000_0073, // ecall
    ]
}

/// LR/SC increment loop: lr.w, addi, sc.w, retry on SC failure.
fn lrsc_program(iterations: u32) -> Vec<u32> {
    vec![
        addi(T0, 0, iterations as i32),
        counter_setup(),
        amo(0x02, T3, 2, T2, 0),  // lr.w t3, (t2)
        addi(T3, T3, 1),          // t3 = old + 1
        amo(0x03, T4, 2, T2, T3), // sc.w t4, t3, (t2)
        bne(T4, 0, -12),          // retry at lr.w
        addi(T0, T0, -1),
        bne(T0, 0, -20), // loop back to lr.w
        0x0000_0073,     // ecall
    ]
}

fn program_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn run_atomics(words: &[u32], jit: bool, raw: bool, harts: u64) -> u64 {
    let dram = Arc::new(Dram::with_base("dram", MEM_SIZE, MEM_BASE));
    dram.write_bulk(0, &program_bytes(words)).unwrap();
    let direct = if raw {
        Some(
            dram.enable_mttcg_raw()
                .expect("raw mode needs an aligned DRAM buffer"),
        )
    } else {
        None
    };

    let mut bus = MemBus::new("test-bus");
    bus.map(
        dram.clone() as Arc<dyn MemTarget>,
        MEM_BASE,
        MemAttrs::rw(),
        None,
    )
    .unwrap();
    let bus = Arc::new(bus);

    let clock = Arc::new(AtomicU64::new(0));
    let fence_epoch = Arc::new(AtomicU64::new(0));
    let monitor = Arc::new(AtomicMonitor::new());

    let mut handles = Vec::new();
    for hart in 0..harts {
        let bus = Arc::clone(&bus);
        let clock = Arc::clone(&clock);
        let fence_epoch = Arc::clone(&fence_epoch);
        let monitor = Arc::clone(&monitor);
        handles.push(std::thread::spawn(move || {
            let mut cpu = RiscvCpu::with_bus_type(
                &format!("hart{hart}"),
                bus,
                MEM_BASE,
                RiscvCpuType::default(),
            );
            if let Some(dm) = direct {
                cpu.set_dram_direct(dm.ptr(), dm.base(), dm.size());
            }
            cpu.set_hartid(hart);
            cpu.set_reg(10, hart);
            cpu.set_pc(MEM_BASE);
            cpu.set_jit_enabled(jit);
            cpu.set_jit_hot_threshold(1);
            cpu.enable_mttcg(clock, fence_epoch, monitor);

            let mut steps = 0;
            while !cpu.is_halted() && steps < MAX_STEPS {
                steps += cpu.exec(1024).unwrap();
            }
            assert!(
                cpu.is_halted(),
                "hart {hart} did not halt within {MAX_STEPS} steps (pc=0x{:X}, insns={})",
                cpu.pc(),
                cpu.insn_count()
            );
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }

    dram.read(COUNTER_OFF, MemAccessSize::U64).unwrap()
}

#[test]
fn mttcg_amo_add_is_atomic() {
    for _ in 0..10 {
        assert_eq!(run_atomics(&amo_program(2000), true, false, 2), 4000);
        assert_eq!(run_atomics(&amo_program(2000), false, false, 2), 4000);
    }
}

#[test]
fn mttcg_lr_sc_is_atomic() {
    for _ in 0..10 {
        assert_eq!(run_atomics(&lrsc_program(1000), true, false, 2), 2000);
        assert_eq!(run_atomics(&lrsc_program(1000), false, false, 2), 2000);
    }
}

#[test]
fn mttcg_fast_amo_add_is_atomic() {
    for _ in 0..10 {
        assert_eq!(run_atomics(&amo_program(2000), true, true, 2), 4000);
        assert_eq!(run_atomics(&amo_program(2000), false, true, 2), 4000);
    }
}

#[test]
fn mttcg_fast_lr_sc_is_atomic() {
    for _ in 0..10 {
        assert_eq!(run_atomics(&lrsc_program(1000), true, true, 2), 2000);
        assert_eq!(run_atomics(&lrsc_program(1000), false, true, 2), 2000);
    }
}

#[test]
fn mttcg_four_hart_amo_add_is_atomic() {
    for _ in 0..3 {
        assert_eq!(run_atomics(&amo_program(500), true, false, 4), 2000);
        assert_eq!(run_atomics(&amo_program(500), false, false, 4), 2000);
        assert_eq!(run_atomics(&amo_program(500), true, true, 4), 2000);
        assert_eq!(run_atomics(&amo_program(500), false, true, 4), 2000);
    }
}

#[test]
fn mttcg_four_hart_lr_sc_is_atomic() {
    for _ in 0..3 {
        assert_eq!(run_atomics(&lrsc_program(500), true, false, 4), 2000);
        assert_eq!(run_atomics(&lrsc_program(500), false, false, 4), 2000);
        assert_eq!(run_atomics(&lrsc_program(500), true, true, 4), 2000);
        assert_eq!(run_atomics(&lrsc_program(500), false, true, 4), 2000);
    }
}
