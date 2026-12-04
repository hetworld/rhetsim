//! NPU descriptor encoding — matches docs/memory/plans/npu-abi.md v0.1.

/// Descriptor size in bytes.
pub const DESCRIPTOR_SIZE: usize = 64;

/// ABI version reported by the device.
pub const ABI_VERSION: u32 = 0x0001_0000;

/// Relu applied to GEMM output.
pub const FLAG_RELU: u32 = 1 << 0;

/// Bias flag (reserved; unsupported in v0.1).
pub const FLAG_BIAS: u32 = 1 << 1;

/// Command opcodes.
pub mod opcode {
    /// No operation.
    pub const NOP: u32 = 0;
    /// INT8 GEMM.
    pub const GEMM_INT8: u32 = 1;
    /// FP16 GEMM (optional in v0.1).
    pub const GEMM_FP16: u32 = 2;
    /// Row softmax.
    pub const SOFTMAX: u32 = 3;
    /// Queue/fence barrier.
    pub const SYNC: u32 = 4;
}

/// Descriptor completion status.
pub mod completion {
    /// Not processed yet.
    pub const PENDING: u32 = 0;
    /// Completed successfully.
    pub const DONE: u32 = 1;
    /// Unknown opcode or unsupported flags/dtype.
    pub const INVALID_OPCODE: u32 = 2;
    /// Guest address is not DMA-accessible.
    pub const BAD_ADDRESS: u32 = 3;
    /// Shape/length is out of range.
    pub const OUT_OF_RANGE: u32 = 4;
    /// Queue state is invalid.
    pub const QUEUE_ERROR: u32 = 5;
    /// Operation timed out.
    pub const TIMEOUT: u32 = 6;
    /// Internal device error.
    pub const DEVICE_ERROR: u32 = 7;
}

/// Descriptor data types.
pub mod dtype {
    /// Signed 8-bit integer.
    pub const INT8: u32 = 0;
    /// IEEE FP16.
    pub const FP16: u32 = 1;
    /// bfloat16.
    pub const BF16: u32 = 2;
    /// IEEE FP32.
    pub const FP32: u32 = 3;
}

/// One queue entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Descriptor {
    /// Operation opcode.
    pub opcode: u32,
    /// Operation flags.
    pub flags: u32,
    /// Input buffer address (A for GEMM; input vector for softmax).
    pub input_addr: u64,
    /// Input buffer length in bytes (GEMM: A + B bytes).
    pub input_len: u64,
    /// Output buffer address.
    pub output_addr: u64,
    /// Output buffer length in bytes.
    pub output_len: u64,
    /// GEMM M.
    pub m: u32,
    /// GEMM N / softmax length.
    pub n: u32,
    /// GEMM K.
    pub k: u32,
    /// Data type.
    pub dtype: u32,
    /// Q8.8 scale (0 = none).
    pub scale: u32,
    /// Completion status written by the device.
    pub status: u32,
}

impl Descriptor {
    /// Decode a 64-byte descriptor.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < DESCRIPTOR_SIZE {
            return None;
        }
        Some(Self {
            opcode: u32_at(bytes, 0x00),
            flags: u32_at(bytes, 0x04),
            input_addr: u64_at(bytes, 0x08),
            input_len: u64_at(bytes, 0x10),
            output_addr: u64_at(bytes, 0x18),
            output_len: u64_at(bytes, 0x20),
            m: u32_at(bytes, 0x28),
            n: u32_at(bytes, 0x2C),
            k: u32_at(bytes, 0x30),
            dtype: u32_at(bytes, 0x34),
            scale: u32_at(bytes, 0x38),
            status: u32_at(bytes, 0x3C),
        })
    }

    /// Encode this descriptor into 64 bytes.
    pub fn encode(&self) -> [u8; DESCRIPTOR_SIZE] {
        let mut bytes = [0u8; DESCRIPTOR_SIZE];
        put_u32(&mut bytes, 0x00, self.opcode);
        put_u32(&mut bytes, 0x04, self.flags);
        put_u64(&mut bytes, 0x08, self.input_addr);
        put_u64(&mut bytes, 0x10, self.input_len);
        put_u64(&mut bytes, 0x18, self.output_addr);
        put_u64(&mut bytes, 0x20, self.output_len);
        put_u32(&mut bytes, 0x28, self.m);
        put_u32(&mut bytes, 0x2C, self.n);
        put_u32(&mut bytes, 0x30, self.k);
        put_u32(&mut bytes, 0x34, self.dtype);
        put_u32(&mut bytes, 0x38, self.scale);
        put_u32(&mut bytes, 0x3C, self.status);
        bytes
    }
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_round_trip() {
        let desc = Descriptor {
            opcode: opcode::GEMM_INT8,
            flags: FLAG_RELU,
            input_addr: 0x1234_5678_9ABC_DEF0,
            input_len: 128,
            output_addr: 0x2000,
            output_len: 64,
            m: 4,
            n: 8,
            k: 4,
            dtype: dtype::INT8,
            scale: 0,
            status: completion::DONE,
        };
        let bytes = desc.encode();
        assert_eq!(Descriptor::decode(&bytes), Some(desc));
    }

    #[test]
    fn short_descriptor_is_rejected() {
        assert!(Descriptor::decode(&[0u8; 32]).is_none());
    }
}
