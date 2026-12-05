//! Deterministic synthetic frame content for the VSE output channels.

/// Fill one output plane with a deterministic gradient.  The pattern depends
/// only on the channel, plane and frame index, so repeated boots produce the
/// same frame bytes.
pub fn pattern(channel: usize, frame: u64, plane: usize, len: usize) -> Vec<u8> {
    let phase =
        (frame as usize).wrapping_mul(7) ^ channel.wrapping_mul(29) ^ plane.wrapping_mul(53);
    let mut data = Vec::with_capacity(len);
    for index in 0..len {
        data.push(((index / 3 + phase) & 0xFF) as u8);
    }
    data
}

/// FNV-1a update over `data`.
pub fn fnv1a_update(mut hash: u32, data: &[u8]) -> u32 {
    for &byte in data {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_is_deterministic_and_frame_dependent() {
        let first = pattern(1, 0, 0, 16);
        assert_eq!(first, pattern(1, 0, 0, 16));
        assert_ne!(first, pattern(1, 1, 0, 16));
    }

    #[test]
    fn fnv_matches_the_reference_value() {
        assert_eq!(fnv1a_update(0x811c_9dc5, b""), 0x811c_9dc5);
        assert_eq!(fnv1a_update(0x811c_9dc5, b"a"), 0xe40c_292c);
    }
}
