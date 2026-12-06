//! AI2D work counters shared by the functional and performance models.
//!
//! The functional model counts the rows/pixels it actually reads and writes;
//! [`measure`] derives the same quantities from the decoded window with
//! [`crate::job::plan_tile`].  The cross-model gate compares the two.

use crate::job::{plan_tile, Config};

/// Work performed by one or more AI2D tile jobs.
///
/// A job is one register-window trigger (one tile).  `jobs` is the number of
/// completed tiles; the remaining fields are the content and padding work.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ai2dWork {
    /// Completed tile jobs.
    pub jobs: u64,
    /// Content pixels written (`channels * tile_w * tile_h`).
    pub output_pixels: u64,
    /// Constant-padding pixels written by the first/last tile row.
    pub pad_pixels: u64,
    /// Bilinear taps evaluated (four per content pixel).
    pub taps: u64,
    /// Source bytes read from DDR (two rows of `span` per output row).
    pub src_bytes: u64,
    /// Destination bytes written (content and padding).
    pub dst_bytes: u64,
    /// Source row read transactions.
    pub dma_reads: u64,
    /// Destination row write transactions.
    pub dma_writes: u64,
}

impl Ai2dWork {
    /// Content plus padding pixels.
    pub fn pixels(&self) -> u64 {
        self.output_pixels.saturating_add(self.pad_pixels)
    }

    /// Source plus destination bytes.
    pub fn bytes(&self) -> u64 {
        self.src_bytes.saturating_add(self.dst_bytes)
    }

    /// Read plus write transactions.
    pub fn dma_ops(&self) -> u64 {
        self.dma_reads.saturating_add(self.dma_writes)
    }

    /// Saturating field-wise accumulation.
    pub fn accumulate(&mut self, other: &Ai2dWork) {
        self.jobs = self.jobs.saturating_add(other.jobs);
        self.output_pixels = self.output_pixels.saturating_add(other.output_pixels);
        self.pad_pixels = self.pad_pixels.saturating_add(other.pad_pixels);
        self.taps = self.taps.saturating_add(other.taps);
        self.src_bytes = self.src_bytes.saturating_add(other.src_bytes);
        self.dst_bytes = self.dst_bytes.saturating_add(other.dst_bytes);
        self.dma_reads = self.dma_reads.saturating_add(other.dma_reads);
        self.dma_writes = self.dma_writes.saturating_add(other.dma_writes);
    }
}

/// Derive one tile's work analytically from its decoded configuration.
///
/// The functional [`crate::job::execute`] counts the same quantities in its
/// loops; the two must agree for every supported window.
pub fn measure(cfg: &Config) -> Ai2dWork {
    let plan = plan_tile(cfg);
    let channels = cfg.channels as u64;
    let tile_w = cfg.tile_w as u64;
    let tile_h = cfg.tile_h as u64;
    let output_pixels = channels.saturating_mul(tile_w).saturating_mul(tile_h);
    let pad_rows = (plan.top_rows.saturating_add(plan.bottom_rows)) as u64;
    let pad_pixels = channels.saturating_mul(pad_rows).saturating_mul(tile_w);
    let src_bytes = channels
        .saturating_mul(tile_h)
        .saturating_mul(2)
        .saturating_mul(plan.span as u64);
    let dst_bytes = output_pixels.saturating_add(pad_pixels);
    let taps = output_pixels.saturating_mul(4);
    let dma_reads = channels.saturating_mul(tile_h).saturating_mul(2);
    let dma_writes = channels.saturating_mul(tile_h.saturating_add(pad_rows));
    Ai2dWork {
        jobs: 1,
        output_pixels,
        pad_pixels,
        taps,
        src_bytes,
        dst_bytes,
        dma_reads,
        dma_writes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::decode;

    /// 4x4 two-channel source, scale 2; tile at the origin.
    fn base_words() -> [u32; 36] {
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
    fn measure_counts_a_plain_tile() {
        let cfg = decode(&base_words()).expect("config");
        let work = measure(&cfg);
        assert_eq!(work.jobs, 1);
        assert_eq!(work.output_pixels, 8);
        assert_eq!(work.pad_pixels, 0);
        assert_eq!(work.taps, 32);
        assert_eq!(work.src_bytes, 32);
        assert_eq!(work.dst_bytes, 8);
        assert_eq!(work.dma_reads, 8);
        assert_eq!(work.dma_writes, 4);
    }

    #[test]
    fn measure_counts_top_and_bottom_padding() {
        // 8x4 two-channel source, scale 2 -> 4x2 content in a 4x4 frame with
        // one constant row above and below.  One 2x2 tile covers the content.
        let mut w = [0u32; 36];
        w[0] = 0x1000;
        w[1] = 0x1020;
        w[2] = 0x1040;
        w[3] = 0x1060;
        w[4] = 0x2000;
        w[5] = 0x2010;
        w[6] = 0x2020;
        w[7] = 0x2030;
        w[8] = 8 | (8 << 16);
        w[10] = 4 | (4 << 16);
        w[12] = 2048.0f32.to_bits(); // scale_x = 2
        w[15] = 2048.0f32.to_bits(); // scale_y = 2
        w[18] = 2 | (2 << 3) | (1 << 8) | (3 << 24) | (3 << 28);
        w[28] = 1 | (1 << 16); // pad_top = pad_bottom = 1
        w[31] = 2 | (2 << 16);
        w[34] = 0; // src_x/src_y
        w[35] = 0x8000_0000 | (1 << 16); // dst_y = 1 (content origin)
        let cfg = decode(&w).expect("padded config");
        let work = measure(&cfg);
        assert_eq!(work.output_pixels, 2 * 2 * 2);
        assert_eq!(work.pad_pixels, 2 * 2 * 2);
        assert_eq!(work.dst_bytes, work.output_pixels + work.pad_pixels);
        assert_eq!(work.dma_writes, 2 * (2 + 1 + 1));
    }

    #[test]
    fn accumulate_sums_jobs_and_saturates() {
        let one = Ai2dWork {
            jobs: 1,
            output_pixels: 8,
            taps: 32,
            ..Ai2dWork::default()
        };
        let mut total = Ai2dWork::default();
        total.accumulate(&one);
        total.accumulate(&one);
        assert_eq!(total.jobs, 2);
        assert_eq!(total.output_pixels, 16);
        assert_eq!(total.taps, 64);
        let mut maxed = Ai2dWork {
            src_bytes: u64::MAX,
            ..Ai2dWork::default()
        };
        maxed.accumulate(&Ai2dWork {
            src_bytes: 1,
            ..Ai2dWork::default()
        });
        assert_eq!(maxed.src_bytes, u64::MAX);
    }
}
