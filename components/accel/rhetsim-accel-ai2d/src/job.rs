//! Functional AI2D job execution (K3.2).
//!
//! The runtime's `ai2d_builder` programs the nine 128-bit registers with one
//! tile of the job and triggers it by writing bit 31 of the `calc_enable`
//! word; a full resize is split into 64x64 (or smaller edge) tiles, one
//! trigger each.  The vendor C-model computes the tile with fp64 bilinear
//! sampling using the tf_bilinear/half_pixel mapping and constant padding;
//! this module reproduces that arithmetic.
//!
//! Decoded window (word index = byte offset / 4):
//!   0..3   source channel pointers (NCHW planes)
//!   4..7   destination channel pointers
//!   8      source channel 0/1 row width (16 bit each)
//!   10     destination channel 0/1 row width (16 bit each)
//!   12/13/14/15  M0/M1/M3/M4 (f32 bits, Q10 fixed point in the low bits)
//!   18     channel:3, dst_channel:3, cord_round:2, interpolation:2,
//!          pad_mode:2, shift:8, bound_ind:4, src_format:4, dst_format:4
//!   24     yuv coefs + const_pad_ch0 (8 bit)
//!   25     const_pad_ch1..3 + src_ind/dst_ind/cmd_id/sign flags
//!   28     pad amount (10 bit, used on the visited outer edge)
//!   29     horizontal pad fields (unsupported for now)
//!   30     source tile span (13 bit each)
//!   31     tile width:13, tile height:13, csc_en, intr_mask
//!   32/33  M2/M5 (f32 bits)
//!   34     source tile origin x/y (16 bit each)
//!   35     destination tile origin x/y, bit31 = calc_enable

use crate::work::Ai2dWork;
use rhetsim_core::bus::mem_bus::MemBus;

/// Result of one successfully executed AI2D job.
pub struct Outcome {
    /// `cmd_id` from the register window: the KPU driver path suppresses the
    /// CPU interrupt and polls the status instead.
    pub cmd_id: bool,
    /// Work counted by the execution loops.
    pub work: Ai2dWork,
}

pub struct Config {
    pub channels: usize,
    pub src: [u32; 4],
    pub dst: [u32; 4],
    pub src_w: usize,
    pub dst_w: usize,
    pub src_h: usize,
    pub dst_h: usize,
    pub scale_x: f64,
    pub scale_y: f64,
    pub content_h: usize,
    pub pad_top: usize,
    pub pad_bottom: usize,
    pub pad_val: [u8; 4],
    pub dst_x: usize,
    pub dst_y: usize,
    pub tile_w: usize,
    pub tile_h: usize,
    pub src_x: u32,
    pub src_y: u32,
    pub cmd_id: bool,
    /// Word 31 bit 30: intermediate tiles of a batch mask the completion IRQ.
    pub intr_mask: bool,
}

pub fn decode(words: &[u32; 36]) -> Result<Config, &'static str> {
    let channel = (words[18] & 7) as usize;
    let dst_channel = ((words[18] >> 3) & 7) as usize;
    let interpolation = (words[18] >> 8) & 3;
    let pad_mode = (words[18] >> 10) & 3;
    let src_format = (words[18] >> 24) & 0xf;
    let dst_format = (words[18] >> 28) & 0xf;
    if channel != dst_channel || !(2..=4).contains(&channel) {
        return Err("channel count");
    }
    if interpolation != 1 {
        return Err("interpolation");
    }
    if pad_mode != 0 {
        return Err("pad mode");
    }
    if src_format != 3 || dst_format != 3 {
        return Err("format");
    }
    let mut src = [0u32; 4];
    let mut dst = [0u32; 4];
    src.copy_from_slice(&words[0..4]);
    dst.copy_from_slice(&words[4..8]);
    let src_w = (words[8] & 0xffff) as usize;
    let dst_w = (words[10] & 0xffff) as usize;
    if src_w == 0 || dst_w == 0 || src[0] == 0 || dst[0] == 0 {
        return Err("geometry");
    }
    // Pure resize: the affine components are zero and the scales come from
    // the M matrix (stored as f32, Q10).
    if words[13] != 0 || words[14] != 0 {
        return Err("affine");
    }
    let scale_x = f64::from(f32::from_bits(words[12])) / 1024.0;
    let scale_y = f64::from(f32::from_bits(words[15])) / 1024.0;
    if scale_x <= 0.0 || scale_y <= 0.0 {
        return Err("scale");
    }
    let src_stride = u64::from(src[1]) - u64::from(src[0]);
    let dst_stride = u64::from(dst[1]) - u64::from(dst[0]);
    if src_stride == 0 || dst_stride == 0 {
        return Err("channel stride");
    }
    let src_h = (src_stride / src_w as u64) as usize;
    let dst_h = (dst_stride / dst_w as u64) as usize;
    if src_h == 0 || dst_h == 0 {
        return Err("plane size");
    }
    let content_w = (src_w as f64 / scale_x).round() as usize;
    let content_h = (src_h as f64 / scale_y).round() as usize;
    // The pad word carries the pad this tile writes on its outer edge: the
    // low field above the first content row, the high field below the last
    // one.  Middle tiles carry zero.  Horizontal pads are not decoded yet.
    let pad_top = (words[28] & 0x3ff) as usize;
    let pad_bottom = ((words[28] >> 16) & 0x3ff) as usize;
    if words[29] != 0 {
        return Err("padding");
    }
    if content_w != dst_w || content_h > dst_h {
        return Err("destination shape");
    }
    let tile_w = (words[31] & 0x1fff) as usize;
    let tile_h = ((words[31] >> 16) & 0x1fff) as usize;
    if tile_w == 0 || tile_h == 0 {
        return Err("tile");
    }
    let src_x = words[34] & 0xffff;
    let src_y = (words[34] >> 16) & 0xffff;
    let cx0 = (f64::from(src_x) / scale_x).round() as usize;
    let cy0 = (f64::from(src_y) / scale_y).round() as usize;
    if cx0 + tile_w > content_w || cy0 + tile_h > content_h {
        return Err("tile bounds");
    }
    let dst_x = (words[35] & 0xffff) as usize;
    let dst_y = ((words[35] >> 16) & 0x1fff) as usize;
    if cy0 == 0 && pad_top + content_h > dst_h {
        return Err("destination shape");
    }
    if cy0 + tile_h == content_h && dst_y + tile_h + pad_bottom != dst_h {
        return Err("destination shape");
    }
    let pad_val = [
        (words[24] >> 24) as u8,
        (words[25] & 0xff) as u8,
        ((words[25] >> 8) & 0xff) as u8,
        ((words[25] >> 16) & 0xff) as u8,
    ];
    let cmd_id = (words[25] >> 26) & 1 != 0;
    // The runtime masks completion IRQs for intermediate tiles of a batch
    // and clears the mask on the batch's last tile.
    let intr_mask = (words[31] >> 30) & 1 != 0;
    Ok(Config {
        channels: channel,
        src,
        dst,
        src_w,
        dst_w,
        src_h,
        dst_h,
        scale_x,
        scale_y,
        content_h,
        pad_top,
        pad_bottom,
        pad_val,
        dst_x,
        dst_y,
        tile_w,
        tile_h,
        src_x,
        src_y,
        cmd_id,
        intr_mask,
    })
}

fn clamp_index(value: i64, limit: usize) -> usize {
    value.clamp(0, limit as i64 - 1) as usize
}

/// Per-tile geometry shared by the functional loops and the analytic work
/// model, so both derive identical pixels/taps/bytes.
pub(crate) struct TilePlan {
    pub cy0: usize,
    pub content_x: usize,
    pub content_y: usize,
    pub columns: Vec<(usize, usize, f64)>,
    pub x_min: usize,
    pub span: usize,
    pub top_rows: usize,
    pub bottom_rows: usize,
}

pub(crate) fn plan_tile(cfg: &Config) -> TilePlan {
    let cx0 = (f64::from(cfg.src_x) / cfg.scale_x).round() as usize;
    let cy0 = (f64::from(cfg.src_y) / cfg.scale_y).round() as usize;
    // The first tile row's dst_y is the slice origin including the top pad;
    // every other row carries the content origin directly.
    let content_y = if cfg.pad_top > 0 {
        cfg.pad_top + cy0
    } else {
        cfg.dst_y
    };
    let content_x = cfg.dst_x;

    // Per-column source geometry is shared by every row and channel.
    let mut columns = Vec::with_capacity(cfg.tile_w);
    let mut x_min = usize::MAX;
    let mut x_max = 0usize;
    for u in 0..cfg.tile_w {
        let cx = cx0 + u;
        let sx = (cx as f64 + 0.5) * cfg.scale_x - 0.5;
        let x0f = sx.floor();
        let frac = sx - x0f;
        let x0 = clamp_index(x0f as i64, cfg.src_w);
        let x1 = clamp_index(x0f as i64 + 1, cfg.src_w);
        x_min = x_min.min(x0);
        x_max = x_max.max(x1);
        columns.push((x0, x1, frac));
    }
    let span = x_max - x_min + 1;
    let top_rows = if cfg.pad_top > 0 && cy0 == 0 {
        cfg.pad_top
    } else {
        0
    };
    let bottom_rows = if cfg.pad_bottom > 0 && cy0 + cfg.tile_h == cfg.content_h {
        cfg.dst_h.saturating_sub(content_y + cfg.tile_h)
    } else {
        0
    };
    TilePlan {
        cy0,
        content_x,
        content_y,
        columns,
        x_min,
        span,
        top_rows,
        bottom_rows,
    }
}

/// Execute one AI2D tile from the register window words.
pub fn execute(words: &[u32; 36], bus: &MemBus, initiator: u32) -> Result<Outcome, &'static str> {
    let cfg = decode(words)?;
    let plan = plan_tile(&cfg);
    let mut work = Ai2dWork {
        jobs: 1,
        ..Ai2dWork::default()
    };
    for ch in 0..cfg.channels {
        let src_base = u64::from(cfg.src[ch]);
        let dst_base = u64::from(cfg.dst[ch]);
        let pad_val = cfg.pad_val[ch];
        for v in 0..cfg.tile_h {
            let cy = plan.cy0 + v;
            let sy = (cy as f64 + 0.5) * cfg.scale_y - 0.5;
            let y0f = sy.floor();
            let fy = sy - y0f;
            let y0 = clamp_index(y0f as i64, cfg.src_h);
            let y1 = clamp_index(y0f as i64 + 1, cfg.src_h);
            let row0 = bus
                .read_bytes(
                    src_base + (y0 * cfg.src_w + plan.x_min) as u64,
                    plan.span,
                    initiator,
                )
                .map_err(|_| "source read")?;
            let row1 = bus
                .read_bytes(
                    src_base + (y1 * cfg.src_w + plan.x_min) as u64,
                    plan.span,
                    initiator,
                )
                .map_err(|_| "source read")?;
            work.dma_reads = work.dma_reads.saturating_add(2);
            work.src_bytes = work
                .src_bytes
                .saturating_add((row0.len() + row1.len()) as u64);
            let mut out = vec![0u8; cfg.tile_w];
            for (u, &(x0, x1, fx)) in plan.columns.iter().enumerate() {
                let p00 = f64::from(row0[x0 - plan.x_min]);
                let p01 = f64::from(row0[x1 - plan.x_min]);
                let p10 = f64::from(row1[x0 - plan.x_min]);
                let p11 = f64::from(row1[x1 - plan.x_min]);
                let value = p00 * (1.0 - fx) * (1.0 - fy)
                    + p01 * fx * (1.0 - fy)
                    + p10 * (1.0 - fx) * fy
                    + p11 * fx * fy;
                // The vendor engine rounds exact .5 ties away from zero
                // (validated against the C-model on 43k tie pixels).
                out[u] = value.round().clamp(0.0, 255.0) as u8;
            }
            work.output_pixels = work.output_pixels.saturating_add(cfg.tile_w as u64);
            work.taps = work.taps.saturating_add(4 * cfg.tile_w as u64);
            let at = dst_base + ((plan.content_y + v) * cfg.dst_w + plan.content_x) as u64;
            bus.write_bytes(at, &out, initiator)
                .map_err(|_| "destination write")?;
            work.dma_writes = work.dma_writes.saturating_add(1);
            work.dst_bytes = work.dst_bytes.saturating_add(cfg.tile_w as u64);
        }

        // Constant padding above the first content row and below the last.
        if plan.top_rows > 0 {
            let row = vec![pad_val; cfg.tile_w];
            for y in 0..plan.top_rows {
                let at = dst_base + (y * cfg.dst_w + plan.content_x) as u64;
                bus.write_bytes(at, &row, initiator)
                    .map_err(|_| "pad write")?;
                work.pad_pixels = work.pad_pixels.saturating_add(cfg.tile_w as u64);
                work.dst_bytes = work.dst_bytes.saturating_add(cfg.tile_w as u64);
                work.dma_writes = work.dma_writes.saturating_add(1);
            }
        }
        if plan.bottom_rows > 0 {
            let row = vec![pad_val; cfg.tile_w];
            for offset in 0..plan.bottom_rows {
                let y = plan.content_y + cfg.tile_h + offset;
                let at = dst_base + (y * cfg.dst_w + plan.content_x) as u64;
                bus.write_bytes(at, &row, initiator)
                    .map_err(|_| "pad write")?;
                work.pad_pixels = work.pad_pixels.saturating_add(cfg.tile_w as u64);
                work.dst_bytes = work.dst_bytes.saturating_add(cfg.tile_w as u64);
                work.dma_writes = work.dma_writes.saturating_add(1);
            }
        }
    }
    Ok(Outcome {
        cmd_id: cfg.cmd_id,
        work,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::bus::mem_bus::MemBus;
    use rhetsim_core::error::OmniResult;
    use rhetsim_core::mem::{MemAccessSize, MemAttrs, MemTarget};
    use std::sync::{Arc, RwLock};

    struct Ram {
        data: RwLock<Vec<u8>>,
    }

    impl Ram {
        fn new(size: usize) -> Self {
            Self {
                data: RwLock::new(vec![0u8; size]),
            }
        }
    }

    impl MemTarget for Ram {
        fn target_id(&self) -> u32 {
            0
        }
        fn base(&self) -> u64 {
            0
        }
        fn size(&self) -> u64 {
            self.data.read().expect("ram").len() as u64
        }
        fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
            let data = self.data.read().expect("ram");
            let start = offset as usize;
            let mut value = 0u64;
            for i in 0..size as usize {
                value |= u64::from(data[start + i]) << (i * 8);
            }
            Ok(value)
        }
        fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
            let mut data = self.data.write().expect("ram");
            let start = offset as usize;
            for i in 0..size as usize {
                data[start + i] = (value >> (i * 8)) as u8;
            }
            Ok(())
        }
    }

    fn bus() -> Arc<MemBus> {
        let mut bus = MemBus::new("ai2d-test");
        bus.map(Arc::new(Ram::new(0x1_0000)), 0, MemAttrs::rw(), None)
            .expect("map ddr");
        Arc::new(bus)
    }

    /// 4x4 two-channel source, scale 2, one 2x2 tile at the origin.
    fn config() -> [u32; 36] {
        let mut w = [0u32; 36];
        w[0] = 0x1000;
        w[1] = 0x1010; // plane stride 16 = 4x4
        w[2] = 0x1020;
        w[3] = 0x1030;
        w[4] = 0x2000;
        w[5] = 0x2004; // 2x2 planes
        w[6] = 0x2008;
        w[7] = 0x200c;
        w[8] = 4 | (4 << 16);
        w[10] = 2 | (2 << 16);
        w[12] = 2048.0f32.to_bits(); // scale_x = 2
        w[15] = 2048.0f32.to_bits(); // scale_y = 2
        w[18] = 2 | (2 << 3) | (1 << 8) | (3 << 24) | (3 << 28);
        w[31] = 2 | (2 << 16);
        w[34] = 0; // src_x
        w[35] = 0x8000_0000; // enable, dst_x/dst_y = 0
        w
    }

    #[test]
    fn bilinear_tile_matches_float_reference() {
        let bus = bus();
        let data: Vec<u8> = (0..32).map(|i| (i * 11 + 3) as u8).collect();
        bus.write_bytes(0x1000, &data, 2).expect("source");
        let w = config();
        let outcome = execute(&w, &bus, 2).expect("job");
        assert!(!outcome.cmd_id);
        assert_eq!(outcome.work.jobs, 1);
        assert_eq!(outcome.work.output_pixels, 8);
        assert_eq!(outcome.work.taps, 32);
        assert_eq!(outcome.work.src_bytes, 32);
        assert_eq!(outcome.work.dst_bytes, 8);
        assert_eq!(outcome.work.dma_reads, 8);
        assert_eq!(outcome.work.dma_writes, 4);
        let out = bus.read_bytes(0x2000, 8, 2).expect("dest");
        // Content pixel (0,0): src (0.5, 0.5) -> average of the 2x2
        // neighbourhood (3, 14, 47, 58) = 30.5, rounded up.
        assert_eq!(out[0], 31);
        // Pixel (1,1): src (2.5, 2.5) -> rows 2/3, cols 2/3 = 140.5.
        let p = |y: usize, x: usize| data[y * 4 + x] as f64;
        let expect = (p(2, 2) + p(2, 3) + p(3, 2) + p(3, 3)) / 4.0;
        assert_eq!(out[3], expect.round() as u8);
        assert_eq!(out[3], 141);
    }

    #[test]
    fn unsupported_mode_reports_error() {
        let bus = bus();
        let mut w = config();
        w[18] = (w[18] & !(3 << 8)) | (3 << 8); // cv2_bilinear
        assert!(execute(&w, &bus, 2).is_err());
    }

    #[test]
    fn measure_matches_execute_on_a_plain_tile() {
        let bus = bus();
        let data: Vec<u8> = (0..32).map(|i| (i * 7 + 1) as u8).collect();
        bus.write_bytes(0x1000, &data, 2).expect("source");
        let w = config();
        let cfg = decode(&w).expect("config");
        let expected = crate::work::measure(&cfg);
        let outcome = execute(&w, &bus, 2).expect("job");
        assert_eq!(outcome.work, expected);
    }

    #[test]
    fn measure_matches_execute_with_padding() {
        let bus = bus();
        let data: Vec<u8> = (0..64).map(|i| (i * 5 + 9) as u8).collect();
        bus.write_bytes(0x1000, &data, 2).expect("source");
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
        w[12] = 2048.0f32.to_bits();
        w[15] = 2048.0f32.to_bits();
        w[18] = 2 | (2 << 3) | (1 << 8) | (3 << 24) | (3 << 28);
        w[28] = 1 | (1 << 16);
        w[31] = 2 | (2 << 16);
        w[34] = 0;
        w[35] = 0x8000_0000 | (1 << 16);
        let cfg = decode(&w).expect("config");
        let expected = crate::work::measure(&cfg);
        let outcome = execute(&w, &bus, 2).expect("job");
        assert_eq!(outcome.work, expected);
        assert_eq!(outcome.work.pad_pixels, 8);
    }
}
