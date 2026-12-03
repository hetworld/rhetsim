//! Bare-metal AArch64 boot test: run a self-checking image through the
//! interpreter and the TCG frontend and compare the final machine state.

use rhetsim_core::backend::execution::ExecutionBackend;
use rhetsim_cpu_arm::cpu::ArmCpu;

const MEM_BASE: u64 = 0;
const MEM_SIZE: usize = 64 * 1024;

/// The image computes 0x100 + (1+2+3+4), stores it at 0x200, calls a
/// function, writes NZCV, stores a magic value at 0x208 and halts via SVC.
fn image() -> Vec<u8> {
    let insns: [u32; 19] = [
        0xD2802000, // MOVZ X0, #0x100
        0xD2804001, // MOVZ X1, #0x200
        0xD2800002, // MOVZ X2, #0
        0x91000442, // ADD X2, X2, #1
        0x8B020000, // ADD X0, X0, X2
        0xF1001043, // SUBS X3, X2, #4
        0x54FFFFA1, // B.NE -12 (loop to ADD X2)
        0xF9000020, // STR X0, [X1]
        0xF9400024, // LDR X4, [X1]
        0x94000008, // BL +32 (function at 0x44)
        0xD2A80007, // MOVZ X7, #0x4000, LSL #16 (Z flag)
        0xD51B4207, // MSR NZCV, X7
        0xD53B4206, // MRS X6, NZCV
        0xD28A69A8, // MOVZ X8, #0x534D
        0xF2AA4A88, // MOVK X8, #0x5254, LSL #16
        0xF9000428, // STR X8, [X1, #8]
        0xD4000001, // SVC #0
        0xD2800545, // MOVZ X5, #42
        0xD65F03C0, // RET
    ];
    let mut bytes = Vec::with_capacity(insns.len() * 4);
    for insn in insns {
        bytes.extend_from_slice(&insn.to_le_bytes());
    }
    bytes
}

fn boot(jit: bool) -> ArmCpu {
    let mut cpu = ArmCpu::new("arm-boot", MEM_SIZE, MEM_BASE);
    cpu.load_binary(&image(), 0);
    cpu.set_pc(0);
    if jit {
        cpu.set_jit_hot_threshold(1);
        cpu.set_jit_enabled(true);
    } else {
        cpu.set_jit_enabled(false);
    }
    cpu.exec(1000).expect("boot");
    cpu
}

#[test]
fn bare_metal_boot_interpreter() {
    let cpu = boot(false);
    assert!(cpu.is_halted());
    assert_eq!(cpu.reg(0), 0x10A);
    assert_eq!(cpu.reg(2), 4);
    assert_eq!(cpu.reg(3), 0);
    assert_eq!(cpu.reg(4), 0x10A);
    assert_eq!(cpu.reg(5), 42);
    assert_eq!(cpu.reg(6), 0x4000_0000);
    assert_eq!(cpu.reg(7), 0x4000_0000);
    assert_eq!(cpu.reg(8), 0x5254_534D);
    assert_eq!(cpu.reg(30), 40);
    assert_eq!(cpu.nzcv(), 0x4000_0000);
    assert_eq!(cpu.read_memory(0x200, 8), 0x10A);
    assert_eq!(cpu.read_memory(0x208, 8), 0x5254_534D);
    assert!(cpu.jit_stats().is_none());
}

#[test]
fn bare_metal_boot_jit_parity() {
    let interp = boot(false);
    let jit = boot(true);

    assert!(jit.is_halted());
    for reg in 0..31 {
        assert_eq!(jit.reg(reg), interp.reg(reg), "x{reg}");
    }
    assert_eq!(jit.sp(), interp.sp());
    assert_eq!(jit.pc(), interp.pc());
    assert_eq!(jit.nzcv(), interp.nzcv());
    assert_eq!(jit.read_memory(0x200, 8), 0x10A);
    assert_eq!(jit.read_memory(0x208, 8), 0x5254_534D);

    // The JIT is host-specific; only assert compilation when it is enabled.
    if let Some((compiles, executions, _)) = jit.jit_stats() {
        assert!(compiles > 0, "JIT compiled no blocks");
        assert!(executions > 0, "JIT executed no blocks");
    }
}
