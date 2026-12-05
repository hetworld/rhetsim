//! K230 KPU (GNNE) instruction encoding.
//!
//! Derived from `Nncase.Modules.K230.dll` 2.10.0, class
//! `InstructionOp` implementations of `ISerializeInst.Serialize`: each
//! instruction is a 16- or 32-bit little-endian word whose fields are
//! packed LSB-first in the order below (7-bit opcode first).
//! Pseudo instructions (`LoadImm`, `LoadDDrAddr`) are expanded by the
//! assembler before encoding and therefore never appear in a kmodel.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    GpReg,
    ShapeReg,
    Imm,
    Enum(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct FieldDef {
    pub name: &'static str,
    pub width: u8,
    pub kind: FieldKind,
}

#[derive(Debug, Clone, Copy)]
pub struct InsnDef {
    pub mnemonic: &'static str,
    pub opcode: u8,
    pub bits: u8,
    pub fields: &'static [FieldDef],
    /// Expected value of the selector field when several classes share an opcode.
    pub selector: Option<u32>,
}

/// Field that selects between classes sharing an opcode.
pub fn selector_field(opcode: u8) -> Option<&'static str> {
    match opcode {
        0x06 => Some("funct3"),
        0x08 => Some("funct3"),
        0x0c => Some("funct5"),
        0x10 => Some("funct3"),
        0x50 => Some("funct4"),
        0x5a => Some("funct4"),
        0x5e => Some("funct4"),
        0x60 => Some("funct3"),
        0x62 => Some("funct5"),
        _ => None,
    }
}

pub static INSTRUCTIONS: &[InsnDef] = &[
    InsnDef {
        mnemonic: "INTR",
        opcode: 1,
        bits: 16,
        fields: &[
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "LUI",
        opcode: 2,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "imm",
                width: 20,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "END",
        opcode: 3,
        bits: 16,
        fields: &[
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "AUIPC",
        opcode: 4,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "imm",
                width: 20,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "FENCE",
        opcode: 5,
        bits: 16,
        fields: &[FieldDef {
            name: "reserved0",
            width: 9,
            kind: FieldKind::Imm,
        }],
        selector: None,
    },
    InsnDef {
        mnemonic: "LB",
        opcode: 6,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("LOAD_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(3),
    },
    InsnDef {
        mnemonic: "LBU",
        opcode: 6,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("LOAD_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "LH",
        opcode: 6,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("LOAD_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "LHU",
        opcode: 6,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("LOAD_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "LW",
        opcode: 6,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("LOAD_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "FENCE_I",
        opcode: 7,
        bits: 16,
        fields: &[FieldDef {
            name: "reserved0",
            width: 9,
            kind: FieldKind::Imm,
        }],
        selector: None,
    },
    InsnDef {
        mnemonic: "SB",
        opcode: 8,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("STORE_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "SH",
        opcode: 8,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("STORE_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "SW",
        opcode: 8,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("STORE_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "ADD",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "DIV",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(3),
    },
    InsnDef {
        mnemonic: "DIVU",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "MUL",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "REM",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(5),
    },
    InsnDef {
        mnemonic: "REMU",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(6),
    },
    InsnDef {
        mnemonic: "SUB",
        opcode: 12,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("ARITHMETIC_FUNCTION"),
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "ADDI",
        opcode: 14,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct5",
                width: 3,
                kind: FieldKind::Enum("ARITHMETIC_IMM_FUNCTION"),
            },
            FieldDef {
                name: "imm",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "BEQ",
        opcode: 16,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("BRANCH_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "BGE",
        opcode: 16,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("BRANCH_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "BGEU",
        opcode: 16,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("BRANCH_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(5),
    },
    InsnDef {
        mnemonic: "BLT",
        opcode: 16,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("BRANCH_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "BLTU",
        opcode: 16,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("BRANCH_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(3),
    },
    InsnDef {
        mnemonic: "BNE",
        opcode: 16,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rs1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("BRANCH_FUNCTION"),
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "JAL",
        opcode: 18,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "offset",
                width: 20,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "JALR",
        opcode: 20,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "offset",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "EXTRW",
        opcode: 22,
        bits: 32,
        fields: &[
            FieldDef {
                name: "extrd",
                width: 10,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "imm",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "EXTRAW",
        opcode: 24,
        bits: 32,
        fields: &[
            FieldDef {
                name: "extrd",
                width: 10,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rs",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "imm",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "SS_PACK_SHAPE",
        opcode: 64,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rn",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rc",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rh",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rw",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rss",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "CCR_DECL",
        opcode: 65,
        bits: 16,
        fields: &[
            FieldDef {
                name: "rnum",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "SS_PACK_STRIDE",
        opcode: 66,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rn",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rc",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rh",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rss",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved1",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "CCR_SET",
        opcode: 67,
        bits: 16,
        fields: &[
            FieldDef {
                name: "ccr",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "value",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "MMU_CONF",
        opcode: 68,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rstart",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rdepth",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "mmu_id",
                width: 4,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 11,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "CCR_CLR",
        opcode: 69,
        bits: 16,
        fields: &[
            FieldDef {
                name: "ccr",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "L2_LOAD_CONF",
        opcode: 70,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "l2_datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "ddr_datatype",
                width: 3,
                kind: FieldKind::Enum("DDR_DATATYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 14,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "L2_LOAD_W_CONF",
        opcode: 72,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rlen_compressed",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rlen_decompressed",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "l2_datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "ddr_datatype",
                width: 3,
                kind: FieldKind::Enum("DDR_DATATYPE"),
            },
            FieldDef {
                name: "enable_decompress",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 9,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "MMU_SETID",
        opcode: 73,
        bits: 16,
        fields: &[
            FieldDef {
                name: "rd",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "mmu_id",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "L2_STORE_CONF",
        opcode: 74,
        bits: 32,
        fields: &[
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "l2_datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "ddr_datatype",
                width: 3,
                kind: FieldKind::Enum("DDR_DATATYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 14,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "DM_CONF_BROADCAST",
        opcode: 75,
        bits: 16,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "broadcast_if",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "broadcast_w",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "psum_cascade",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "L2_LOAD",
        opcode: 76,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "PU_COMPUTE",
        opcode: 77,
        bits: 16,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "of_shift_mode",
                width: 2,
                kind: FieldKind::Enum("PU_OF_SHIFT_MODE"),
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "L2_STORE",
        opcode: 78,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "PU_PDP0_COMPUTE",
        opcode: 79,
        bits: 16,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 1,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "DM_LOAD_L1_CONF",
        opcode: 80,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("DM_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "l1_type",
                width: 2,
                kind: FieldKind::Enum("L1_TYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 8,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "DM_LOAD_W_CONF",
        opcode: 80,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("DM_CONF_FUNCTION"),
            },
            FieldDef {
                name: "kernel_h",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "kernel_w",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rstride_oc",
                width: 5,
                kind: FieldKind::GpReg,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "DM_LOAD_W_CONF2",
        opcode: 80,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("DM_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rgroups",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rgoc",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(5),
    },
    InsnDef {
        mnemonic: "DM_LOAD_W_CONF_DEQ",
        opcode: 80,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("DM_CONF_FUNCTION"),
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 13,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "DM_STORE_OF_CONF",
        opcode: 80,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("DM_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "AI2D_COMPUTE",
        opcode: 81,
        bits: 16,
        fields: &[FieldDef {
            name: "reserved0",
            width: 9,
            kind: FieldKind::Imm,
        }],
        selector: None,
    },
    InsnDef {
        mnemonic: "DM_LOAD_L1",
        opcode: 82,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rhtoc_window",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "l1_type",
                width: 2,
                kind: FieldKind::Enum("L1_TYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "DM_LOAD_W",
        opcode: 84,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_bw",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "r_iochannels",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "dest_type",
                width: 2,
                kind: FieldKind::Enum("DM_LOAD_W_DEST"),
            },
            FieldDef {
                name: "reserved0",
                width: 4,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "DM_LOAD_ACT0",
        opcode: 86,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rlen",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "dest_channel",
                width: 1,
                kind: FieldKind::Enum("ACT0_CHANNEL"),
            },
            FieldDef {
                name: "is_by_channel",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 7,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "L2_LOAD_W",
        opcode: 87,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rvalid_c_num",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "DM_STORE_OF",
        opcode: 88,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "src_channel",
                width: 1,
                kind: FieldKind::Enum("ACT0_CHANNEL"),
            },
            FieldDef {
                name: "reserved0",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "PU_COMPUTE_CONF",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "load_psum",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "clr_psum",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "dest_target",
                width: 1,
                kind: FieldKind::Enum("PU_OUTPUT_DEST"),
            },
            FieldDef {
                name: "release_if",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "mode",
                width: 1,
                kind: FieldKind::Enum("PU_COMPUTE_MODE"),
            },
            FieldDef {
                name: "reserved0",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(8),
    },
    InsnDef {
        mnemonic: "PU_FETCHIF_CONF1",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "stride_w",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "stride_h",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "PU_FETCHIF_CONF2",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rgic",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rgic_last",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "PU_FETCHIF_CONF3",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rgroups",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "PU_FETCHIF_CONF4",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rpad_value",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "sspad",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved1",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(3),
    },
    InsnDef {
        mnemonic: "PU_FETCHIF_CONF_DEQ",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "ric",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rbx",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "PU_OF_CONF1",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rgoc",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rgoc_last",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(6),
    },
    InsnDef {
        mnemonic: "PU_OF_CONF2",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rshape_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved1",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(7),
    },
    InsnDef {
        mnemonic: "PU_W_CONF",
        opcode: 90,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "kernel_h",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "kernel_w",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(5),
    },
    InsnDef {
        mnemonic: "PU_FORWARD_PSUM",
        opcode: 92,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rlen",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 9,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "PU_PDP0_CONF_DEQ",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rbx",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 8,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(5),
    },
    InsnDef {
        mnemonic: "PU_PDP0_FETCHIF_CONF1",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "stride_w",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "stride_h",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "PU_PDP0_FETCHIF_CONF2",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rgic",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rgic_last",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "PU_PDP0_FETCHIF_CONF3",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "reserved0",
                width: 10,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved1",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(3),
    },
    InsnDef {
        mnemonic: "PU_PDP0_FETCHIF_CONF4",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rpad_value",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "sspad",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 7,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "PU_PDP0_MODE_CONF",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "mode",
                width: 3,
                kind: FieldKind::Enum("PU_PDP0_MODE"),
            },
            FieldDef {
                name: "reserved0",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "PU_PDP0_OF_CONF",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rshape_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 9,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(7),
    },
    InsnDef {
        mnemonic: "PU_PDP0_W_CONF",
        opcode: 94,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("PU_PDP0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "kernel_h",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "kernel_w",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(6),
    },
    InsnDef {
        mnemonic: "ACT0_SRC1_CONF",
        opcode: 96,
        bits: 32,
        fields: &[
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "pu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "funct3",
                width: 3,
                kind: FieldKind::Enum("ACT0_CONF_FUNCTION"),
            },
            FieldDef {
                name: "channel",
                width: 1,
                kind: FieldKind::Enum("ACT0_CHANNEL"),
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rshift_bits",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 7,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "funct4",
                width: 4,
                kind: FieldKind::Enum("MFU_ACT1_FUNCTION"),
            },
            FieldDef {
                name: "is_by_channel",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "is_16_segments",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 14,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(14),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF_DEQ",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rscale",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rbias",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "sid",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rshift_bits",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(12),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF_DEST",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rlen",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(11),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF_QUANT",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "rshift_bits",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 13,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(13),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF_SRC1",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rslice",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rright_repeats",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rslice_repeats",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "sid",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "slice_loc",
                width: 1,
                kind: FieldKind::Enum("SLICE_LOCATION"),
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(9),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF_SRC2",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rleft_repeats",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "sid",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "source_type",
                width: 1,
                kind: FieldKind::Enum("ACT1_SOURCE_TYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 10,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(10),
    },
    InsnDef {
        mnemonic: "MFU_ACT1_CONF_STRIDE",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rstride_s1",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rstride_s2",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rstride_d1",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 11,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(8),
    },
    InsnDef {
        mnemonic: "MFU_PDP1_CONF1",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "stride_w",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "stride_h",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "funct2",
                width: 2,
                kind: FieldKind::Enum("PDP_FUNCTION"),
            },
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(1),
    },
    InsnDef {
        mnemonic: "MFU_PDP1_CONF2",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rcount_w",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rcount_h",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rpe_h",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rpe_last_h",
                width: 5,
                kind: FieldKind::GpReg,
            },
        ],
        selector: Some(2),
    },
    InsnDef {
        mnemonic: "MFU_PDP1_CONF3",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rpe_channels",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rpe_last_channels",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rpad_value",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "sspad",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 2,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(3),
    },
    InsnDef {
        mnemonic: "MFU_PDP1_CONF4",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rwindow_w",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rwindow_h",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rscale",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "enable_h2c",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "enable_bw",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(4),
    },
    InsnDef {
        mnemonic: "MFU_PDP1_CONF_DEQ",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rscale",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rbias",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "rshift_bits",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(6),
    },
    InsnDef {
        mnemonic: "MFU_PDP1_CONF_QUANT",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rscale",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rbias",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "quant_type",
                width: 2,
                kind: FieldKind::Enum("QUANT_TYPE"),
            },
            FieldDef {
                name: "rshift_bits",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved0",
                width: 3,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(7),
    },
    InsnDef {
        mnemonic: "MFU_TRANSPOSE_CONF",
        opcode: 98,
        bits: 32,
        fields: &[
            FieldDef {
                name: "funct5",
                width: 5,
                kind: FieldKind::Enum("MFU_CONF_FUNCTION"),
            },
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "l2_datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "permute",
                width: 5,
                kind: FieldKind::Enum("MFU_TRANS_PERMUTE"),
            },
            FieldDef {
                name: "reserved0",
                width: 7,
                kind: FieldKind::Imm,
            },
        ],
        selector: Some(0),
    },
    InsnDef {
        mnemonic: "MFU_MEMCPY",
        opcode: 100,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rstride_d",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rstride_s",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 6,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "MFU_MEMSET",
        opcode: 102,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rv",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rstride",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "l2_datatype",
                width: 2,
                kind: FieldKind::Enum("L2_DATATYPE"),
            },
            FieldDef {
                name: "reserved0",
                width: 7,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "MFU_TRANSPOSE",
        opcode: 104,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved0",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "MFU_PDP1_COMPUTE",
        opcode: 106,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "rshape",
                width: 3,
                kind: FieldKind::ShapeReg,
            },
            FieldDef {
                name: "reserved1",
                width: 12,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "MFU_ACT1_COMPUTE",
        opcode: 114,
        bits: 32,
        fields: &[
            FieldDef {
                name: "raddr_d1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s1",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_s2",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "raddr_arg",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
    InsnDef {
        mnemonic: "ACT0_COMPUTE",
        opcode: 116,
        bits: 32,
        fields: &[
            FieldDef {
                name: "reserved0",
                width: 5,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "raddr_d",
                width: 5,
                kind: FieldKind::GpReg,
            },
            FieldDef {
                name: "tcu_id",
                width: 3,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "channel",
                width: 1,
                kind: FieldKind::Enum("ACT0_CHANNEL"),
            },
            FieldDef {
                name: "target",
                width: 2,
                kind: FieldKind::Enum("ACT0_OUTPUT_DEST"),
            },
            FieldDef {
                name: "dest_datatype",
                width: 2,
                kind: FieldKind::Enum("ACT_OUTPUT_TYPE"),
            },
            FieldDef {
                name: "is_by_channel",
                width: 1,
                kind: FieldKind::Imm,
            },
            FieldDef {
                name: "reserved1",
                width: 6,
                kind: FieldKind::Imm,
            },
        ],
        selector: None,
    },
];

/// True when the opcode encodes a 16-bit instruction.
pub fn is_16bit(opcode: u8) -> bool {
    matches!(
        opcode,
        0x01 | 0x03 | 0x05 | 0x07 | 0x41 | 0x43 | 0x45 | 0x49 | 0x4b | 0x4d | 0x4f | 0x51
    )
}

/// Encode one instruction with the ISA table. Fields not given are zero
/// (the selector field falls back to the class selector). Returns `None`
/// for an unknown mnemonic.
pub fn encode(mnemonic: &str, fields: &[(&str, u32)]) -> Option<Vec<u8>> {
    let def = INSTRUCTIONS.iter().find(|d| d.mnemonic == mnemonic)?;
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
        Some((raw as u16).to_le_bytes().to_vec())
    } else {
        Some(raw.to_le_bytes().to_vec())
    }
}

/// Maximum number of fields in any instruction (`PU_COMPUTE_CONF` has 9).
pub const MAX_FIELDS: usize = 16;

/// One decoded instruction: raw word, definition and field values.
#[derive(Debug, Clone, Copy)]
pub struct Decoded {
    pub def: &'static InsnDef,
    pub raw: u32,
    pub values: [u32; MAX_FIELDS],
    pub count: u8,
}

impl Decoded {
    pub fn value(&self, name: &str) -> Option<u32> {
        self.def
            .fields
            .iter()
            .take(self.count as usize)
            .position(|f| f.name == name)
            .map(|i| self.values[i])
    }

    pub fn mnemonic(&self) -> &'static str {
        self.def.mnemonic
    }
}

fn extract_fields(raw: u32, def: &'static InsnDef) -> Decoded {
    let mut values = [0u32; MAX_FIELDS];
    let mut shift = 7u32;
    let mut count = 0u8;
    for field in def.fields {
        let mask = if field.width >= 32 {
            u32::MAX
        } else {
            (1u32 << field.width) - 1
        };
        values[count as usize] = (raw >> shift) & mask;
        shift += u32::from(field.width);
        count += 1;
    }

    Decoded {
        def,
        raw,
        values,
        count,
    }
}

/// Decode the instruction at `bytes[offset..]`. Returns the decoded
/// instruction and the number of bytes consumed (2 or 4).
pub fn decode(bytes: &[u8], offset: usize) -> Option<(Decoded, usize)> {
    let half = u16::from_le_bytes([*bytes.get(offset)?, *bytes.get(offset + 1)?]);
    let opcode = (half & 0x7f) as u8;
    let (raw, bits) = if is_16bit(opcode) {
        (u32::from(half), 2usize)
    } else {
        let word = u32::from_le_bytes([
            *bytes.get(offset)?,
            *bytes.get(offset + 1)?,
            *bytes.get(offset + 2)?,
            *bytes.get(offset + 3)?,
        ]);
        (word, 4usize)
    };

    let candidates: Vec<&'static InsnDef> =
        INSTRUCTIONS.iter().filter(|d| d.opcode == opcode).collect();
    if candidates.is_empty() {
        return None;
    }
    let selector_name = selector_field(opcode);
    let selector_value = selector_name.and_then(|name| {
        let field = candidates[0].fields.iter().find(|f| f.name == name)?;
        let mut shift = 7u32;
        for f in candidates[0].fields {
            if f.name == field.name {
                let mask = if f.width >= 32 {
                    u32::MAX
                } else {
                    (1u32 << f.width) - 1
                };
                return Some((raw >> shift) & mask);
            }
            shift += u32::from(f.width);
        }
        None
    });
    let def = if candidates.len() == 1 {
        candidates[0]
    } else {
        candidates
            .iter()
            .copied()
            .find(|d| d.selector == selector_value)?
    };
    Some((extract_fields(raw, def), bits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opcode_of(name: &str) -> u8 {
        INSTRUCTIONS
            .iter()
            .find(|d| d.mnemonic == name)
            .unwrap()
            .opcode
    }

    #[test]
    fn table_is_consistent() {
        for def in INSTRUCTIONS {
            let total: u32 = 7 + def.fields.iter().map(|f| u32::from(f.width)).sum::<u32>();
            assert_eq!(total, u32::from(def.bits), "{} width", def.mnemonic);
            assert!(def.opcode < 128);
            assert!(def.fields.len() <= MAX_FIELDS, "{} fields", def.mnemonic);
        }
    }

    #[test]
    fn decodes_addi_and_mmu_conf() {
        // ADDI x1, x0, 16 -> 0x0100008e; MMU_CONF rs=x0, depth=x1, id=0 -> 0x00001044
        let bytes = [0x8e, 0x00, 0x00, 0x01, 0x44, 0x10, 0x00, 0x00];
        let (insn, used) = decode(&bytes, 0).expect("addi");
        assert_eq!(used, 4);
        assert_eq!(insn.mnemonic(), "ADDI");
        assert_eq!(insn.value("rd"), Some(1));
        assert_eq!(insn.value("imm"), Some(16));
        let (insn, used) = decode(&bytes, 4).expect("mmu_conf");
        assert_eq!(used, 4);
        assert_eq!(insn.mnemonic(), "MMU_CONF");
        assert_eq!(insn.value("rstart"), Some(0));
        assert_eq!(insn.value("rdepth"), Some(1));
        assert_eq!(insn.value("mmu_id"), Some(0));
    }

    #[test]
    fn opcode_values_match_the_compiler() {
        assert_eq!(opcode_of("ADDI"), 0x0e);
        assert_eq!(opcode_of("MMU_CONF"), 0x44);
        assert_eq!(opcode_of("L2_LOAD"), 0x4c);
        assert_eq!(opcode_of("END"), 0x03);
    }

    /// Pack `values` into the encoding of `def`, using the class selector for
    /// the field that selects between classes sharing an opcode.
    fn encode(def: &InsnDef, values: &[u32]) -> u32 {
        let selector_name = selector_field(def.opcode);
        let mut raw = u32::from(def.opcode);
        let mut shift = 7u32;
        for (index, field) in def.fields.iter().enumerate() {
            let mask = if field.width >= 32 {
                u32::MAX
            } else {
                (1u32 << field.width) - 1
            };
            let value = if Some(field.name) == selector_name {
                def.selector.expect("shared opcode needs a selector")
            } else {
                values[index] & mask
            };
            raw |= (value & mask) << shift;
            shift += u32::from(field.width);
        }
        assert_eq!(shift, u32::from(def.bits));
        raw
    }

    /// Every table entry must be reachable: encode a word from its own
    /// definition and decode it back to the same class.
    #[test]
    fn every_instruction_round_trips() {
        for def in INSTRUCTIONS {
            let values: Vec<u32> = def
                .fields
                .iter()
                .enumerate()
                .map(|(index, field)| {
                    ((index as u32 + 1) << 1) & ((1u32 << field.width.min(31)) - 1)
                })
                .collect();
            let raw = encode(def, &values);
            let bytes = raw.to_le_bytes();
            let (decoded, used) =
                decode(&bytes, 0).unwrap_or_else(|| panic!("{} does not decode", def.mnemonic));
            assert_eq!(
                used,
                if def.bits == 16 { 2 } else { 4 },
                "{} length",
                def.mnemonic
            );
            assert_eq!(
                decoded.def.mnemonic, def.mnemonic,
                "{} decoded as {} (selector {:?})",
                def.mnemonic, decoded.def.mnemonic, def.selector
            );
        }
    }

    /// Within one opcode, class selectors must be unique.
    #[test]
    fn selectors_are_unique_per_opcode() {
        for def in INSTRUCTIONS {
            if selector_field(def.opcode).is_none() {
                continue;
            }
            let mut seen = Vec::new();
            for other in INSTRUCTIONS.iter().filter(|d| d.opcode == def.opcode) {
                if let Some(selector) = other.selector {
                    assert!(
                        !seen.contains(&selector),
                        "opcode {:#04x} reuses selector {selector}",
                        def.opcode
                    );
                    seen.push(selector);
                }
            }
        }
    }
}
