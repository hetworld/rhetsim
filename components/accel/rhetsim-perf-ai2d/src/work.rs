//! Count-only AI2D job preparation.
//!
//! The device snapshot is the 36-word register window; decoding it and
//! deriving the tile work never touches guest memory.

pub use rhetsim_accel_ai2d::Ai2dWork;

/// A decoded tile ready for the delayed-completion device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedJob {
    /// Analytic work for this tile.
    pub work: Ai2dWork,
    /// `cmd_id` suppresses the completion IRQ (KPU-driver poll path).
    pub cmd_id: bool,
    /// Intermediate tiles of a runtime batch mask the completion IRQ.
    pub intr_mask: bool,
}

/// Decode a register window and derive its work.
pub fn prepare(words: &[u32; 36]) -> Result<PreparedJob, &'static str> {
    let cfg = rhetsim_accel_ai2d::decode(words)?;
    Ok(PreparedJob {
        work: rhetsim_accel_ai2d::measure(&cfg),
        cmd_id: cfg.cmd_id,
        intr_mask: cfg.intr_mask,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4x4 two-channel source, scale 2, one 2x2 tile at the origin.
    fn valid_words() -> [u32; 36] {
        let mut w = [0u32; 36];
        w[0] = 0x1000;
        w[1] = 0x1010;
        w[2] = 0x1020;
        w[3] = 0x1030;
        w[4] = 0x2000;
        w[5] = 0x2004;
        w[6] = 0x2008;
        w[7] = 0x200c;
        w[8] = 4 | (4 << 16);
        w[10] = 2 | (2 << 16);
        w[12] = 2048.0f32.to_bits();
        w[15] = 2048.0f32.to_bits();
        w[18] = 2 | (2 << 3) | (1 << 8) | (3 << 24) | (3 << 28);
        w[31] = 2 | (2 << 16);
        w[34] = 0;
        w[35] = 0x8000_0000;
        w
    }

    #[test]
    fn prepare_decodes_a_valid_window() {
        let job = prepare(&valid_words()).expect("job");
        assert!(!job.cmd_id);
        assert!(!job.intr_mask);
        assert_eq!(job.work.jobs, 1);
        assert_eq!(job.work.output_pixels, 8);
        assert_eq!(job.work.taps, 32);
        assert_eq!(job.work.src_bytes, 32);
        assert_eq!(job.work.dst_bytes, 8);
    }

    #[test]
    fn prepare_reads_the_batch_interrupt_mask() {
        let mut words = valid_words();
        words[31] |= 1 << 30;
        let job = prepare(&words).expect("job");
        assert!(job.intr_mask);
    }

    #[test]
    fn prepare_rejects_an_empty_window() {
        assert_eq!(prepare(&[0u32; 36]), Err("channel count"));
    }
}
