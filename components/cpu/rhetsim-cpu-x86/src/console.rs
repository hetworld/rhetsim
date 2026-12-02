//! Serial console output filtering.
//!
//! OVMF emits an xterm text-area resize request (`ESC [ 8 ; rows ; cols t`)
//! when it initialises its serial terminal. Terminals that honour the request
//! resize their text area and leave a large blank region in the scrollback,
//! which looks like a boot hang when the console is copied or scrolled. The
//! sequence has no effect on the guest, so drop it from the console mirror.
//! Other control sequences (clear screen, colours, cursor movement) pass
//! through unchanged.

/// Escape byte that starts the resize request.
const ESC: u8 = 0x1b;
/// `ESC [ 8 ;` prefix of the text-area resize request.
const PREFIX: &[u8] = b"\x1b[8;";
/// Longest plausible resize request; a longer partial match is not one.
const MAX_SEQUENCE: usize = 32;

/// Filters xterm text-area resize requests from a console byte stream.
///
/// A request may be split across writes, so a trailing partial sequence is
/// held until the next chunk completes or refutes it.
#[derive(Default)]
pub struct ConsoleFilter {
    pending: Vec<u8>,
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
                    ResizeMatch::Complete(length) => {
                        index += length;
                        continue;
                    }
                    ResizeMatch::Partial if input.len() - index <= MAX_SEQUENCE => {
                        self.pending.extend_from_slice(&input[index..]);
                        return output;
                    }
                    _ => {}
                }
            }
            output.push(input[index]);
            index += 1;
        }
        output
    }
}

enum ResizeMatch {
    /// A complete `ESC [ 8 ; ... t` request of the given length.
    Complete(usize),
    /// The bytes start with a prefix of the request but end too early.
    Partial,
    /// Not a text-area resize request.
    NotResize,
}

fn resize_match(bytes: &[u8]) -> ResizeMatch {
    let common = bytes.len().min(PREFIX.len());
    if bytes[..common] != PREFIX[..common] {
        return ResizeMatch::NotResize;
    }
    if bytes.len() < PREFIX.len() {
        return ResizeMatch::Partial;
    }
    for (index, &byte) in bytes.iter().enumerate().skip(PREFIX.len()) {
        match byte {
            b'0'..=b'9' | b';' => {}
            b't' => return ResizeMatch::Complete(index + 1),
            _ => return ResizeMatch::NotResize,
        }
    }
    ResizeMatch::Partial
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_resize_request() {
        let mut filter = ConsoleFilter::new();
        let output = filter.filter(b"\x1b[2J\x1b[8;056;240tBdsDxe\r\n");
        assert_eq!(output, b"\x1b[2JBdsDxe\r\n");
    }

    #[test]
    fn keeps_other_control_sequences() {
        let mut filter = ConsoleFilter::new();
        let input = b"\x1b[2J\x1b[=3h\x1b[8;5Htext";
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
