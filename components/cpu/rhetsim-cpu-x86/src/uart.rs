//! Minimal 16550-compatible UART model for x86 port I/O.
//!
//! The model implements enough of the register set for Linux's 8250 driver
//! autoconfiguration (IER scratch test, MCR loopback, FIFO/IIR detection,
//! divisor-latch reads) and for interrupt-driven transmit: a THR write makes
//! the transmitter empty, raises the THRE interrupt when enabled, and the
//! outgoing byte is captured for the console.

use std::collections::VecDeque;

const FIFO_DEPTH: usize = 16;
const UART_LCR_DLAB: u8 = 0x80;
const UART_LCR_CONF_MODE_B: u8 = 0xbf;
const UART_MCR_LOOP: u8 = 0x10;
const UART_MCR_OUT2: u8 = 0x08;
const UART_IER_RDI: u8 = 0x01;
const UART_IER_THRI: u8 = 0x02;

/// A 16550-compatible UART.
pub(crate) struct Serial8250 {
    ier: u8,
    fcr: u8,
    lcr: u8,
    mcr: u8,
    scr: u8,
    dll: u8,
    dlm: u8,
    efr: u8,
    /// THRE interrupt is pending (cleared by an IIR read).
    thre_irq: bool,
    /// Loopback receive FIFO (used by the driver's autoconfiguration).
    loopback: VecDeque<u8>,
    /// Host input queued for the guest receive path.
    rx: VecDeque<u8>,
    /// Bytes actually transmitted.
    output: Vec<u8>,
}

impl Serial8250 {
    pub(crate) fn new() -> Self {
        Self {
            ier: 0,
            fcr: 0,
            lcr: 0,
            mcr: 0,
            scr: 0,
            dll: 0,
            dlm: 0,
            efr: 0,
            thre_irq: false,
            loopback: VecDeque::new(),
            rx: VecDeque::new(),
            output: Vec::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        *self = Self::new();
    }

    pub(crate) fn output(&self) -> &[u8] {
        &self.output
    }

    /// Queue a byte received from the host.
    pub(crate) fn push_rx(&mut self, byte: u8) {
        if self.rx.len() < 4096 {
            self.rx.push_back(byte);
        }
    }

    /// Whether the UART currently drives its interrupt line.
    ///
    /// On a PC, MCR.OUT2 gates the UART's IRQ line to the PIC. The 8250
    /// driver sets it when the port is started, so honouring it also keeps
    /// early console traffic from driving IRQ4 before the port is opened.
    pub(crate) fn irq_asserted(&self) -> bool {
        if self.mcr & UART_MCR_OUT2 == 0 {
            return false;
        }
        (self.ier & UART_IER_THRI != 0 && self.thre_irq)
            || (self.ier & UART_IER_RDI != 0 && (!self.rx.is_empty() || !self.loopback.is_empty()))
    }

    fn loopback_msr(&self) -> u8 {
        let mut msr = 0;
        if self.mcr & 0x01 != 0 {
            msr |= 0x20; // DTR -> DSR
        }
        if self.mcr & 0x02 != 0 {
            msr |= 0x10; // RTS -> CTS
        }
        if self.mcr & 0x04 != 0 {
            msr |= 0x40; // OUT1 -> RI
        }
        if self.mcr & 0x08 != 0 {
            msr |= 0x80; // OUT2 -> DCD
        }
        msr
    }

    /// Read a register by its offset from the UART base port.
    pub(crate) fn read(&mut self, offset: u8) -> u8 {
        // EFR is only visible in configuration mode B (LCR = 0xbf).
        if self.lcr == UART_LCR_CONF_MODE_B && offset == 2 {
            return self.efr;
        }
        if self.lcr & UART_LCR_DLAB != 0 {
            match offset {
                0 => return self.dll,
                1 => return self.dlm,
                _ => {}
            }
        }

        match offset {
            0 => {
                if self.mcr & UART_MCR_LOOP != 0 {
                    self.loopback.pop_front().unwrap_or(0)
                } else {
                    self.rx.pop_front().unwrap_or(0)
                }
            }
            1 => self.ier & 0x0f,
            2 => {
                let fifo = if self.fcr & 0x01 != 0 { 0xc0 } else { 0x00 };
                let id = if self.ier & UART_IER_RDI != 0
                    && (!self.rx.is_empty() || !self.loopback.is_empty())
                {
                    0x04
                } else if self.ier & UART_IER_THRI != 0 && self.thre_irq {
                    // Reading IIR acknowledges the THRE interrupt.
                    self.thre_irq = false;
                    0x02
                } else {
                    0x01
                };
                fifo | id
            }
            3 => self.lcr,
            4 => self.mcr,
            5 => {
                let mut lsr = 0x60; // THRE | TEMT
                if !self.rx.is_empty() || !self.loopback.is_empty() {
                    lsr |= 0x01; // data ready
                }
                lsr
            }
            6 => {
                if self.mcr & UART_MCR_LOOP != 0 {
                    self.loopback_msr()
                } else {
                    0
                }
            }
            7 => self.scr,
            _ => 0,
        }
    }

    /// Write a register by its offset from the UART base port.
    pub(crate) fn write(&mut self, offset: u8, value: u8) {
        if self.lcr == UART_LCR_CONF_MODE_B && offset == 2 {
            self.efr = value;
            return;
        }
        if self.lcr & UART_LCR_DLAB != 0 {
            match offset {
                0 => {
                    self.dll = value;
                    return;
                }
                1 => {
                    self.dlm = value;
                    return;
                }
                _ => {}
            }
        }

        match offset {
            0 => {
                if self.mcr & UART_MCR_LOOP != 0 {
                    if self.loopback.len() < FIFO_DEPTH {
                        self.loopback.push_back(value);
                    }
                } else {
                    self.output.push(value);
                    if self.ier & UART_IER_THRI != 0 {
                        self.thre_irq = true;
                    }
                }
            }
            1 => {
                self.ier = value & 0x0f;
                self.thre_irq = self.ier & UART_IER_THRI != 0;
            }
            2 => {
                self.fcr = value;
                if value & 0x02 != 0 {
                    self.loopback.clear();
                }
                if value & 0x04 != 0 {
                    self.thre_irq = self.ier & UART_IER_THRI != 0;
                }
            }
            3 => self.lcr = value,
            4 => self.mcr = value,
            5..=6 => {}
            7 => self.scr = value,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_scratch_and_thre() {
        let mut uart = Serial8250::new();
        // IER scratch test.
        uart.write(1, 0x0f);
        assert_eq!(uart.read(1), 0x0f);
        uart.write(1, 0);
        assert_eq!(uart.read(1), 0);

        // MCR loopback drives CTS/DCD.
        uart.write(4, UART_MCR_LOOP | 0x0a);
        assert_eq!(uart.read(6) & 0xf0, 0x90);

        // Loopback data does not reach the output.
        uart.write(0, b'X');
        assert_eq!(uart.read(5) & 0x01, 0x01);
        assert_eq!(uart.read(0), b'X');
        assert!(uart.output().is_empty());

        // Normal transmit raises THRE when enabled (OUT2 routes the IRQ).
        uart.write(4, 0x0b);
        uart.write(1, UART_IER_THRI);
        assert!(uart.irq_asserted());
        uart.write(0, b'A');
        assert_eq!(uart.output(), b"A");
        let iir = uart.read(2);
        assert_eq!(iir & 0x0f, 0x02);
        assert!(!uart.irq_asserted());
    }
}
