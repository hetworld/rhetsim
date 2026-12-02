//! Serial console output filtering.
//!
//! OVMF clears its serial screen (`ESC [ 2 J`, cursor home, 132-column mode)
//! and emits an xterm text-area resize request (`ESC [ 8 ; rows ; cols t`)
//! while initialising its terminal. On a real terminal the clear archives the
//! mostly empty screen into the scrollback, so a full screen of blank lines
//! appears before `BdsDxe`, and the resize adds more blank space. Neither has
//! any effect on the guest, so leading screen clearing and resize requests
//! are dropped from the console mirror. Later control sequences pass through
//! unchanged.

/// Escape byte that starts the sequences handled here.
const ESC: u8 = 0x1b;
/// `ESC [ 8 ;` prefix of the text-area resize request.
const RESIZE_PREFIX: &[u8] = b"\x1b[8;";
/// Erase the entire display.
const CLEAR: &[u8] = b"\x1b[2J";
/// Set 132-column mode.
const COLUMNS: &[u8] = b"\x1b[=3h";
/// Longest plausible suppressed sequence; a longer partial match is not one.
const MAX_SEQUENCE: usize = 32;

/// Filters startup screen clearing and xterm text-area resize requests from a
/// console byte stream.
///
/// Sequences may be split across writes, so a trailing partial sequence is
/// held until the next chunk completes or refutes it.
pub struct ConsoleFilter {
    pending: Vec<u8>,
    /// True until a non-suppressed byte reaches the terminal.
    leading: bool,
}

impl Default for ConsoleFilter {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            leading: true,
        }
    }
}

impl ConsoleFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Filter `chunk`, returning the bytes that should reach the terminal.
    pub fn filter(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(chunk);
        let mut output = Vec::with_capacity(input.len());
        let mut index = 0;
        while index < input.len() {
            if input[index] == ESC {
                match resize_match(&input[index..]) {
                    Sequence::Complete(length) => {
                        index += length;
                        continue;
                    }
                    Sequence::Partial if input.len() - index <= MAX_SEQUENCE => {
                        self.pending.extend_from_slice(&input[index..]);
                        return output;
                    }
                    _ => {}
                }
                if self.leading {
                    match startup_match(&input[index..]) {
                        Sequence::Complete(length) => {
                            index += length;
                            continue;
                        }
                        Sequence::Partial if input.len() - index <= MAX_SEQUENCE => {
                            self.pending.extend_from_slice(&input[index..]);
                            return output;
                        }
                        _ => {}
                    }
                }
            }
            self.leading = false;
            output.push(input[index]);
            index += 1;
        }
        output
    }
}

enum Sequence {
    /// A complete sequence of the given length.
    Complete(usize),
    /// The bytes start with a prefix of the sequence but end too early.
    Partial,
    /// Not a sequence handled here.
    None,
}

fn resize_match(bytes: &[u8]) -> Sequence {
    let common = bytes.len().min(RESIZE_PREFIX.len());
    if bytes[..common] != RESIZE_PREFIX[..common] {
        return Sequence::None;
    }
    if bytes.len() < RESIZE_PREFIX.len() {
        return Sequence::Partial;
    }
    for (index, &byte) in bytes.iter().enumerate().skip(RESIZE_PREFIX.len()) {
        match byte {
            b'0'..=b'9' | b';' => {}
            b't' => return Sequence::Complete(index + 1),
            _ => return Sequence::None,
        }
    }
    Sequence::Partial
}

fn startup_match(bytes: &[u8]) -> Sequence {
    match fixed_match(bytes, CLEAR) {
        Sequence::None => {}
        matched => return matched,
    }
    match fixed_match(bytes, COLUMNS) {
        Sequence::None => {}
        matched => return matched,
    }
    home_match(bytes)
}

fn fixed_match(bytes: &[u8], sequence: &[u8]) -> Sequence {
    let common = bytes.len().min(sequence.len());
    if bytes[..common] != sequence[..common] {
        return Sequence::None;
    }
    if bytes.len() >= sequence.len() {
        Sequence::Complete(sequence.len())
    } else {
        Sequence::Partial
    }
}

/// Match a cursor-home request: `ESC [ H` or `ESC [ row ; col H` with both
/// positions omitted or one.
fn home_match(bytes: &[u8]) -> Sequence {
    if bytes.len() < 2 {
        return if b"\x1b[".starts_with(bytes) {
            Sequence::Partial
        } else {
            Sequence::None
        };
    }
    if &bytes[..2] != b"\x1b[" {
        return Sequence::None;
    }
    let mut params: [Option<u32>; 2] = [None, None];
    let mut current: Option<u32> = None;
    let mut count = 0;
    let mut index = 2;
    while index < bytes.len() {
        match bytes[index] {
            b'0'..=b'9' => {
                let digit = u32::from(bytes[index] - b'0');
                current = Some(
                    current
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(digit),
                );
            }
            b';' if count < 2 => {
                params[count] = current;
                count += 1;
                current = None;
            }
            b'H' => {
                if count >= 2 {
                    return Sequence::None;
                }
                params[count] = current;
                count += 1;
                let home = match count {
                    1 => params[0].is_none_or(|value| value == 1),
                    2 => {
                        params[0].is_none_or(|value| value == 1)
                            && params[1].is_none_or(|value| value == 1)
                    }
                    _ => false,
                };
                return if home {
                    Sequence::Complete(index + 1)
                } else {
                    Sequence::None
                };
            }
            _ => return Sequence::None,
        }
        index += 1;
    }
    Sequence::Partial
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_leading_screen_clear() {
        let mut filter = ConsoleFilter::new();
        let output = filter.filter(b"\x1b[2J\x1b[001;001H\x1b[=3hBdsDxe\r\n");
        assert_eq!(output, b"BdsDxe\r\n");
    }

    #[test]
    fn strips_leading_clear_split_across_chunks() {
        let mut filter = ConsoleFilter::new();
        assert_eq!(filter.filter(b"\x1b[2"), b"");
        assert_eq!(filter.filter(b"J\x1b[001;001Hx"), b"x");
    }

    #[test]
    fn strips_resize_request() {
        let mut filter = ConsoleFilter::new();
        let output = filter.filter(b"\x1b[2J\x1b[8;056;240tBdsDxe\r\n");
        assert_eq!(output, b"BdsDxe\r\n");
    }

    #[test]
    fn keeps_later_control_sequences() {
        let mut filter = ConsoleFilter::new();
        let input = b"text\x1b[2J\x1b[=3h\x1b[8;5Hmore";
        assert_eq!(filter.filter(input), input);
    }

    #[test]
    fn strips_request_split_across_chunks() {
        let mut filter = ConsoleFilter::new();
        assert_eq!(filter.filter(b"before\x1b[8;05"), b"before");
        assert_eq!(filter.filter(b"6;240tafter"), b"after");
    }

    #[test]
    fn releases_partial_prefix_that_is_not_a_request() {
        let mut filter = ConsoleFilter::new();
        assert_eq!(filter.filter(b"x\x1b[8;"), b"x");
        assert_eq!(filter.filter(b"5Hy"), b"\x1b[8;5Hy");
    }
}
