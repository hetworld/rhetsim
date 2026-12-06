//! Work counters derived by the independent trace replay.

/// Instruction-class counts for one analysis.
///
/// The six fields sum to [`KpuWork::instructions`]. They are pure
/// observability for the report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpuInstructionCounts {
    /// Scalar loads/stores and branches.
    pub scalar: u64,
    /// ALU/control/config instructions.
    pub control: u64,
    /// L2/DDR tensor movers (`L2_LOAD`, `L2_STORE`, `L2_LOAD_W`).
    pub l2: u64,
    /// Conv/PU/DM/ACT0 pipeline instructions.
    pub conv: u64,
    /// MFU instructions.
    pub mfu: u64,
    /// PDP0 instructions.
    pub pdp: u64,
}

/// Work counters for the traced KPU jobs.
///
/// L2 bytes are operation-level tensor/parameter traffic, not the
/// functional interpreter's per-element parameter re-reads. `fetch_bytes` is
/// instruction fetch (I-cache) and is excluded from the DMA estimate of the
/// analytical timing model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KpuWork {
    /// Traced (successfully completed) jobs.
    pub jobs: u64,
    pub instructions: u64,
    pub instruction_classes: KpuInstructionCounts,
    pub macs: u64,
    pub mfu_elements: u64,
    pub pdp_elements: u64,
    pub act0_elements: u64,
    pub l2_read_bytes: u64,
    pub l2_write_bytes: u64,
    pub ddr_read_bytes: u64,
    pub ddr_write_bytes: u64,
    pub fetch_bytes: u64,
}

impl KpuWork {
    /// Non-MAC element operations (MFU/PDP/ACT0).
    pub fn element_ops(&self) -> u64 {
        self.mfu_elements
            .saturating_add(self.pdp_elements)
            .saturating_add(self.act0_elements)
    }

    /// Total L2 traffic.
    pub fn l2_bytes(&self) -> u64 {
        self.l2_read_bytes.saturating_add(self.l2_write_bytes)
    }

    /// Total DDR tensor traffic (fetch excluded).
    pub fn ddr_bytes(&self) -> u64 {
        self.ddr_read_bytes.saturating_add(self.ddr_write_bytes)
    }

    /// Saturating field-wise accumulation. Job counts are maintained by the
    /// caller/analyzer, not accumulated from a per-job snapshot.
    pub fn accumulate(&mut self, other: &KpuWork) {
        self.instructions = self.instructions.saturating_add(other.instructions);
        self.instruction_classes.scalar = self
            .instruction_classes
            .scalar
            .saturating_add(other.instruction_classes.scalar);
        self.instruction_classes.control = self
            .instruction_classes
            .control
            .saturating_add(other.instruction_classes.control);
        self.instruction_classes.l2 = self
            .instruction_classes
            .l2
            .saturating_add(other.instruction_classes.l2);
        self.instruction_classes.conv = self
            .instruction_classes
            .conv
            .saturating_add(other.instruction_classes.conv);
        self.instruction_classes.mfu = self
            .instruction_classes
            .mfu
            .saturating_add(other.instruction_classes.mfu);
        self.instruction_classes.pdp = self
            .instruction_classes
            .pdp
            .saturating_add(other.instruction_classes.pdp);
        self.macs = self.macs.saturating_add(other.macs);
        self.mfu_elements = self.mfu_elements.saturating_add(other.mfu_elements);
        self.pdp_elements = self.pdp_elements.saturating_add(other.pdp_elements);
        self.act0_elements = self.act0_elements.saturating_add(other.act0_elements);
        self.l2_read_bytes = self.l2_read_bytes.saturating_add(other.l2_read_bytes);
        self.l2_write_bytes = self.l2_write_bytes.saturating_add(other.l2_write_bytes);
        self.ddr_read_bytes = self.ddr_read_bytes.saturating_add(other.ddr_read_bytes);
        self.ddr_write_bytes = self.ddr_write_bytes.saturating_add(other.ddr_write_bytes);
        self.fetch_bytes = self.fetch_bytes.saturating_add(other.fetch_bytes);
    }
}
