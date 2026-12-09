//! Minimal 16550-style UART component.

use rhetsim_component::class::{
    ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc,
};
use rhetsim_component::regs::{RegisterBank, RegisterMap};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::error::OmniResult;
use rhetsim_component::rhetsim_core::host::ConsoleIo;
use rhetsim_component::rhetsim_core::irq::{IrqKind, IrqLine, IrqSourceDesc};
use rhetsim_component::rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_component::rhetsim_core::unit::{RealizeCtx, Unit, UnitCaps, UnitId};
use rhetsim_component::rhetsim_core::wake::WakeHook;
use rhetsim_component::{IrqOutput, Trace};
use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

rhetsim_component::regs! {
    /// 16550 register map at logical offsets (the guest stride is 1 << reg_shift).
    mod uart_regs {
        RBR = 0x00, u8, ro, 0x00, special;
        THR = 0x00, u8, wo, 0x00, special;
        IER = 0x01, u8, rw, 0x00;
        IIR = 0x02, u8, ro, 0x01, special;
        LCR = 0x03, u8, rw, 0x00;
        MCR = 0x04, u8, rw, 0x00;
        LSR = 0x05, u8, ro, 0x60, special;
        MSR = 0x06, u8, ro, 0x00, special;
        SCR = 0x07, u8, rw, 0x00;
        DLL = 0x00, u8, rw, 0x00;
        DLM = 0x01, u8, rw, 0x00;
    }
}
use uart_regs::{IER, IIR, LCR, LSR, MCR, MSR, RBR, SCR, THR};

// Register indices; they follow the declaration order of `uart_regs::REGS`.
const IER_INDEX: usize = 2;
const LCR_INDEX: usize = 4;
const MCR_INDEX: usize = 5;
const SCR_INDEX: usize = 8;
const DLL_INDEX: usize = 9;
const DLM_INDEX: usize = 10;

const LSR_DR: u8 = 1 << 0;
const LSR_THRE: u8 = 1 << 5;
const LSR_TEMT: u8 = 1 << 6;
const LSR_RESET: u8 = LSR_THRE | LSR_TEMT;

const LCR_DLAB: u8 = 0x80;

// MCR output bits; in loopback mode the UART feeds these back as modem
// status inputs (the 8250 autoconfig loopback test checks exactly this).
const MCR_DTR: u8 = 1 << 0;
const MCR_RTS: u8 = 1 << 1;
const MCR_OUT1: u8 = 1 << 2;
const MCR_OUT2: u8 = 1 << 3;
const MCR_LOOP: u8 = 1 << 4;

// MSR input-status bits reflected from MCR in loopback mode.
const MSR_CTS: u8 = 1 << 4;
const MSR_DSR: u8 = 1 << 5;
const MSR_RI: u8 = 1 << 6;
const MSR_DCD: u8 = 1 << 7;

// IER interrupt-enable bits
const IER_RDI: u8 = 1 << 0; // received data available
const IER_THRI: u8 = 1 << 1; // transmitter holding register empty
const IER_RLSI: u8 = 1 << 2; // receiver line status
                             // Reserved for future modem-status interrupt support.
#[allow(dead_code)]
const IER_MSI: u8 = 1 << 3; // modem status

// IIR interrupt-identification values
const IIR_NONE: u8 = 0x01;
const IIR_THRE: u8 = 0x02;
const IIR_RDA: u8 = 0x04;
const IIR_LSR: u8 = 0x06;

// LSR error bits (not modeled, but kept for the interrupt condition)
const LSR_ERR_MASK: u8 = 0x1E;

pub struct Uart {
    id: UnitId,
    output: Mutex<Vec<u8>>,
    input: Mutex<VecDeque<u8>>,
    bank: Mutex<RegisterBank>,
    irq: IrqOutput,
    trace: Mutex<Trace>,
    irq_update: Mutex<()>,
    wake_hook: Mutex<Option<WakeHook>>,
    console: AtomicBool,
    lsr: AtomicU8,
    /// Register stride shift: 0 for byte-spaced 16550, 2 for the
    /// DesignWare APB UART's 32-bit-spaced register file (reg-shift=2).
    shift: u32,
}

impl Uart {
    pub fn new(id: &str) -> Self {
        Self::with_shift(id, 0)
    }

    /// Create a UART whose registers are spaced `1 << shift` bytes apart.
    pub fn with_shift(id: &str, shift: u32) -> Self {
        Self {
            id: UnitId::new(id),
            output: Mutex::new(Vec::new()),
            input: Mutex::new(VecDeque::new()),
            bank: Mutex::new(RegisterBank::new(uart_regs::REGS)),
            irq: IrqOutput::default(),
            trace: Mutex::new(Trace::new("rhetsim-io-uart")),
            irq_update: Mutex::new(()),
            wake_hook: Mutex::new(None),
            console: AtomicBool::new(false),
            lsr: AtomicU8::new(LSR_RESET),
            shift,
        }
    }

    /// Map a byte offset to a register index, or `None` when the access is
    /// not aligned to the register stride.
    fn reg_index(&self, offset: u64) -> Option<u64> {
        if self.shift >= 8 {
            return None;
        }
        let stride = 1u64 << self.shift;
        offset.is_multiple_of(stride).then(|| offset / stride)
    }

    fn bank_read(&self, index: usize) -> u8 {
        self.bank
            .lock()
            .expect("uart bank lock")
            .read(index, MemAccessSize::U8)
            .unwrap_or(0) as u8
    }

    fn bank_write(&self, index: usize, value: u8) {
        let _ = self.bank.lock().expect("uart bank lock").write(
            index,
            MemAccessSize::U8,
            u64::from(value),
        );
    }

    /// Install the Component API trace handle.
    pub fn set_trace(&self, trace: Trace) {
        *self.trace.lock().expect("uart trace lock") = trace;
    }

    fn trace_event(&self, category: &str, message: impl Into<String>) {
        let trace = self.trace.lock().expect("uart trace lock");
        if trace.enabled() {
            trace.event(category, message.into());
        }
    }

    /// Install (or clear) the MTTCG wake hint. Unset in the default runtime.
    pub fn set_wake_hook(&self, hook: Option<WakeHook>) {
        let mut slot = self.wake_hook.lock().unwrap_or_else(|e| e.into_inner());
        *slot = hook;
    }

    fn notify_wake(&self) {
        let hook = {
            let slot = self.wake_hook.lock().unwrap_or_else(|e| e.into_inner());
            slot.clone()
        };
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn take_output(&self) -> Vec<u8> {
        let mut buf = self.output.lock().expect("uart output lock");
        std::mem::take(&mut *buf)
    }

    pub fn push_input(&self, data: &[u8]) {
        let queued = {
            let mut fifo = self.input.lock().expect("uart input lock");
            fifo.extend(data);
            fifo.len()
        };
        self.trace_event(
            "mmio",
            format!("rx push bytes={} queued={queued}", data.len()),
        );
        self.update_irq();
    }

    pub fn has_input(&self) -> bool {
        !self.input.lock().expect("uart input lock").is_empty()
    }

    pub fn set_console(&self, enable: bool) {
        self.console.store(enable, Ordering::Relaxed);
    }

    /// Connect the UART interrupt output to an interrupt controller.
    pub fn set_irq_line(&self, line: IrqLine) {
        self.irq.attach(line);
        self.update_irq();
    }

    fn irq_asserted(&self) -> bool {
        let ier = self.bank_read(IER_INDEX);
        let lsr = self.lsr.load(Ordering::Relaxed);

        if ier & IER_RLSI != 0 && lsr & LSR_ERR_MASK != 0 {
            return true;
        }
        if ier & IER_RDI != 0 && self.has_input() {
            return true;
        }
        if ier & IER_THRI != 0 && lsr & LSR_THRE != 0 {
            return true;
        }
        // Modem status interrupts are not modeled.
        false
    }

    fn iir_value(&self) -> u8 {
        let ier = self.bank_read(IER_INDEX);
        let lsr = self.lsr.load(Ordering::Relaxed);

        if ier & IER_RLSI != 0 && lsr & LSR_ERR_MASK != 0 {
            IIR_LSR
        } else if ier & IER_RDI != 0 && self.has_input() {
            IIR_RDA
        } else if ier & IER_THRI != 0 && lsr & LSR_THRE != 0 {
            IIR_THRE
        } else {
            IIR_NONE
        }
    }

    fn update_irq(&self) {
        // Serialize the whole compute/swap/raise-lower sequence: stdin
        // push_input and guest MMIO writes otherwise interleave and can leave
        // the PLIC line in the wrong state under MTTCG.
        let changed = {
            let _guard = self.irq_update.lock().unwrap_or_else(|e| e.into_inner());
            let asserted = self.irq_asserted();
            let changed = self.irq.set(asserted).unwrap_or(false);
            if changed {
                self.trace_event("irq", format!("asserted={asserted}"));
            }
            changed
        };
        if changed {
            self.notify_wake();
        }
    }
}

impl Unit for Uart {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "rhetsim-io-uart"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn irq_source_descs(&self) -> &[IrqSourceDesc] {
        static DESCS: OnceLock<Vec<IrqSourceDesc>> = OnceLock::new();
        DESCS.get_or_init(|| {
            vec![IrqSourceDesc {
                name: "irq".to_string(),
                kind: IrqKind::LevelSensitive,
            }]
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        if let Ok(line) = ctx.irq_router.get_line(self.id(), "irq") {
            self.set_irq_line(line);
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.reset_state();
        Ok(())
    }
}

impl Uart {
    /// Reset registers and queues through shared interior mutability.
    pub fn reset_state(&self) {
        self.output.lock().expect("uart output lock").clear();
        self.input.lock().expect("uart input lock").clear();
        self.bank.lock().expect("uart bank lock").reset();
        self.lsr.store(LSR_RESET, Ordering::Relaxed);
        self.update_irq();
    }
}

/// Host console view over the shared UART core.
pub struct UartConsole {
    uart: Arc<Uart>,
}

impl ConsoleIo for UartConsole {
    fn take_output(&self) -> Vec<u8> {
        self.uart.take_output()
    }

    fn push_input(&self, data: &[u8]) {
        self.uart.push_input(data);
    }

    fn has_input(&self) -> bool {
        self.uart.has_input()
    }

    fn set_console(&self, enable: bool) {
        self.uart.set_console(enable);
    }

    fn set_wake_hook(&self, hook: Option<WakeHook>) {
        self.uart.set_wake_hook(hook);
    }
}

/// Catalog-built UART unit.
///
/// The `Unit` view and the host `ConsoleIo` view share one `Arc<Uart>`, so the
/// boot path can drive the same device that the guest sees on the bus.
pub struct UartUnit {
    uart: Arc<Uart>,
    console: Arc<UartConsole>,
}

impl UartUnit {
    /// Create a UART unit with the given register stride shift.
    pub fn new(id: &str, shift: u32) -> Self {
        let uart = Arc::new(Uart::with_shift(id, shift));
        let console = Arc::new(UartConsole {
            uart: Arc::clone(&uart),
        });
        Self { uart, console }
    }

    /// Install the Component API trace handle.
    pub fn set_trace(&self, trace: Trace) {
        self.uart.set_trace(trace);
    }
}

impl Unit for UartUnit {
    fn id(&self) -> &UnitId {
        self.uart.id()
    }

    fn kind(&self) -> &'static str {
        "rhetsim-io-uart"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self.uart.as_ref() as &dyn MemTarget)
    }

    fn console_io(&self) -> Option<Arc<dyn ConsoleIo>> {
        Some(self.console.clone())
    }

    fn irq_source_descs(&self) -> &[IrqSourceDesc] {
        self.uart.irq_source_descs()
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        if let Ok(line) = ctx.irq_router.get_line(self.uart.id(), "irq") {
            self.uart.set_irq_line(line);
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.uart.reset_state();
        Ok(())
    }
}

impl MemTarget for Uart {
    fn target_id(&self) -> u32 {
        0
    }
    fn base(&self) -> u64 {
        0
    }
    fn size(&self) -> u64 {
        0x100
    }

    fn read(&self, offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        let Some(reg) = self.reg_index(offset) else {
            return Ok(0);
        };
        let dlab = self.bank_read(LCR_INDEX) & LCR_DLAB != 0;
        match reg {
            RBR if dlab => Ok(u64::from(self.bank_read(DLL_INDEX))),
            RBR => {
                let (byte, had_input) = {
                    let mut fifo = self.input.lock().expect("uart input lock");
                    match fifo.pop_front() {
                        Some(byte) => (byte, true),
                        None => (0, false),
                    }
                };
                if had_input {
                    self.trace_event("mmio", format!("rx read byte=0x{byte:02X}"));
                }
                self.update_irq();
                Ok(u64::from(byte))
            }
            IER if dlab => Ok(u64::from(self.bank_read(DLM_INDEX))),
            IER => Ok(u64::from(self.bank_read(IER_INDEX))),
            IIR => Ok(self.iir_value() as u64),
            LCR => Ok(u64::from(self.bank_read(LCR_INDEX))),
            MCR => Ok(u64::from(self.bank_read(MCR_INDEX))),
            LSR => {
                let base = self.lsr.load(Ordering::Relaxed);
                let dr = if self.has_input() { LSR_DR } else { 0 };
                Ok((base | dr) as u64)
            }
            MSR => {
                // In loopback mode (MCR_LOOP) the UART reflects its own
                // output bits back as modem-status inputs: RTS->CTS,
                // DTR->DSR, OUT1->RI, OUT2->DCD. The 8250 autoconfig
                // loopback test writes MCR_LOOP|0x0A and expects
                // MSR & 0xF0 == 0x90; without this every DW port is
                // misdetected as PORT_UNKNOWN and never becomes a console.
                let mcr = self.bank_read(MCR_INDEX);
                if mcr & MCR_LOOP == 0 {
                    Ok(0)
                } else {
                    let mut msr = 0u8;
                    if mcr & MCR_RTS != 0 {
                        msr |= MSR_CTS;
                    }
                    if mcr & MCR_DTR != 0 {
                        msr |= MSR_DSR;
                    }
                    if mcr & MCR_OUT1 != 0 {
                        msr |= MSR_RI;
                    }
                    if mcr & MCR_OUT2 != 0 {
                        msr |= MSR_DCD;
                    }
                    Ok(msr as u64)
                }
            }
            SCR => Ok(u64::from(self.bank_read(SCR_INDEX))),
            _ => Ok(0),
        }
    }

    fn write(&self, offset: u64, _size: MemAccessSize, val: u64) -> OmniResult<()> {
        let Some(reg) = self.reg_index(offset) else {
            return Ok(());
        };
        let v = val as u8;
        let dlab = self.bank_read(LCR_INDEX) & LCR_DLAB != 0;
        match reg {
            THR if dlab => {
                self.bank_write(DLL_INDEX, v);
            }
            THR => {
                if self.console.load(Ordering::Relaxed) {
                    let _ = std::io::stdout().write_all(&[v]);
                    let _ = std::io::stdout().flush();
                } else {
                    self.output.lock().expect("uart output lock").push(v);
                }
            }
            IER if dlab => {
                self.bank_write(DLM_INDEX, v);
            }
            IER => {
                self.bank_write(IER_INDEX, v);
                self.trace_event("mmio", format!("write ier=0x{v:02X}"));
                self.update_irq();
            }
            IIR => {} // FCR write, ignore
            LCR => {
                self.bank_write(LCR_INDEX, v);
            }
            MCR => {
                self.bank_write(MCR_INDEX, v);
            }
            SCR => {
                self.bank_write(SCR_INDEX, v);
            }
            _ => {}
        }
        Ok(())
    }
}

pub fn register() {}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_component::rhetsim_core::irq::IrqSink;
    use std::sync::Arc;

    #[test]
    fn uart_write_and_read() {
        let uart = Uart::new("uart0");

        uart.write(THR, MemAccessSize::U8, b'H' as u64).unwrap();
        uart.write(THR, MemAccessSize::U8, b'i' as u64).unwrap();

        let lsr = uart.read(LSR, MemAccessSize::U8).unwrap();
        assert_eq!(lsr, LSR_RESET as u64);

        let out = uart.take_output();
        assert_eq!(out, b"Hi");
    }

    #[test]
    fn uart_reset_clears_output() {
        let mut uart = Uart::new("uart0");
        uart.write(THR, MemAccessSize::U8, b'X' as u64).unwrap();
        assert_eq!(uart.take_output(), b"X");

        Unit::reset(&mut uart).unwrap();
        assert!(uart.take_output().is_empty());
    }

    #[test]
    fn loopback_reflects_mcr_into_msr() {
        let uart = Uart::new("uart0");
        // The 8250 autoconfig loopback test: LOOP|OUT2|RTS -> 0x90.
        uart.write(
            MCR,
            MemAccessSize::U8,
            (MCR_LOOP | MCR_OUT2 | MCR_RTS) as u64,
        )
        .unwrap();
        assert_eq!(uart.read(MSR, MemAccessSize::U8).unwrap() & 0xF0, 0x90);
        // Leaving loopback restores a zero modem status.
        uart.write(MCR, MemAccessSize::U8, 0).unwrap();
        assert_eq!(uart.read(MSR, MemAccessSize::U8).unwrap(), 0);
    }

    struct MockSink {
        asserted: AtomicBool,
    }

    impl MockSink {
        fn new() -> Self {
            Self {
                asserted: AtomicBool::new(false),
            }
        }
    }

    impl IrqSink for MockSink {
        fn raise(&self, _irq_num: u32) -> OmniResult<()> {
            self.asserted.store(true, Ordering::Relaxed);
            Ok(())
        }
        fn lower(&self, _irq_num: u32) -> OmniResult<()> {
            self.asserted.store(false, Ordering::Relaxed);
            Ok(())
        }
        fn irq_count(&self) -> u32 {
            1
        }
    }

    #[test]
    fn uart_irq_line_rx() {
        let uart = Uart::new("uart0");
        let sink = Arc::new(MockSink::new());
        uart.set_irq_line(IrqLine::new(sink.clone(), 10));

        uart.write(IER, MemAccessSize::U8, IER_RDI as u64).unwrap();
        assert!(!sink.asserted.load(Ordering::Relaxed));

        uart.push_input(b"X");
        assert!(sink.asserted.load(Ordering::Relaxed));
        assert_eq!(uart.read(IIR, MemAccessSize::U8).unwrap(), IIR_RDA as u64);

        assert_eq!(uart.read(RBR, MemAccessSize::U8).unwrap(), b'X' as u64);
        assert!(!sink.asserted.load(Ordering::Relaxed));
    }

    #[test]
    fn uart_irq_line_thre() {
        let uart = Uart::new("uart0");
        let sink = Arc::new(MockSink::new());
        uart.set_irq_line(IrqLine::new(sink.clone(), 10));

        uart.write(IER, MemAccessSize::U8, IER_THRI as u64).unwrap();
        assert!(sink.asserted.load(Ordering::Relaxed));
        assert_eq!(uart.read(IIR, MemAccessSize::U8).unwrap(), IIR_THRE as u64);

        uart.write(IER, MemAccessSize::U8, 0).unwrap();
        assert!(!sink.asserted.load(Ordering::Relaxed));
        assert_eq!(uart.read(IIR, MemAccessSize::U8).unwrap(), IIR_NONE as u64);
    }

    #[test]
    fn uart_wake_hook_fires_on_irq_change() {
        use std::sync::atomic::AtomicUsize;

        let uart = Uart::new("uart0");
        let sink = Arc::new(MockSink::new());
        uart.set_irq_line(IrqLine::new(sink, 10));
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        uart.set_wake_hook(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        })));

        uart.write(IER, MemAccessSize::U8, IER_RDI as u64).unwrap();
        let before = count.load(Ordering::Relaxed);
        uart.push_input(b"Z");
        assert!(count.load(Ordering::Relaxed) > before);

        let before = count.load(Ordering::Relaxed);
        uart.read(RBR, MemAccessSize::U8).unwrap();
        assert!(count.load(Ordering::Relaxed) > before);
        uart.set_wake_hook(None);
    }
}

/// Typed manifest configuration for the 16550-compatible UART.
#[derive(
    Debug, Clone, Default, serde::Deserialize, serde::Serialize, rhetsim_component::ComponentConfig,
)]
#[serde(deny_unknown_fields)]
#[config(validate = "validate_uart_config")]
pub struct UartConfig {
    /// Legacy address hint; the memory bus target owns placement.
    #[serde(default)]
    pub base: Option<u64>,
    /// Register stride shift: 0 for byte-spaced 16550, 2 for reg-shift=2.
    #[serde(default)]
    pub reg_shift: u32,
}

fn validate_uart_config(config: &UartConfig) -> Result<(), String> {
    if config.reg_shift >= 8 {
        return Err(format!(
            "reg_shift {} is invalid; expected a shift below 8",
            config.reg_shift
        ));
    }
    Ok(())
}

/// Component class metadata and factory for the UART.
fn uart_register_map() -> RegisterMap {
    RegisterMap {
        registers: uart_regs::REGS.to_vec(),
        arrays: Vec::new(),
    }
}

pub fn uart_class() -> Result<ComponentClass, ComponentError> {
    ComponentClass::builder("rhetsim-io-uart", ComponentCategory::Io)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE)
        .roles(&[ComponentRole::MmioDevice, ComponentRole::IrqSource])
        .fidelities(&[FidelityLevel::Functional])
        .models(&[ModelDesc::new("16550", FidelityLevel::Functional)])
        .config::<UartConfig>()
        .registers(uart_register_map())
        .unit_factory(|ctx| {
            let config = ctx.config::<UartConfig>()?;
            let unit = UartUnit::new(ctx.id.as_str(), config.reg_shift);
            unit.set_trace(ctx.trace("rhetsim-io-uart"));
            Ok(Box::new(unit))
        })
        .build()
}

rhetsim_component::register_component!(uart_class, UART_CLASS_REGISTRATION);

#[cfg(test)]
mod class_tests {
    use super::*;
    use rhetsim_component::class::ComponentFactory;
    use rhetsim_component::{ComponentBuildCtx, DomainPath};

    #[test]
    fn register_indices_match_the_table() {
        assert_eq!(uart_regs::REGS[IER_INDEX].name, "IER");
        assert_eq!(uart_regs::REGS[LCR_INDEX].name, "LCR");
        assert_eq!(uart_regs::REGS[MCR_INDEX].name, "MCR");
        assert_eq!(uart_regs::REGS[SCR_INDEX].name, "SCR");
        assert_eq!(uart_regs::REGS[DLL_INDEX].name, "DLL");
        assert_eq!(uart_regs::REGS[DLM_INDEX].name, "DLM");
    }

    #[test]
    fn uart_class_metadata_and_typed_config() {
        let class = uart_class().expect("UART class");
        assert_eq!(class.kind, "rhetsim-io-uart");
        assert_eq!(class.category, ComponentCategory::Io);
        assert!(class.caps.contains(UnitCaps::ADDRESSABLE));
        assert_eq!(class.default_fidelity(), FidelityLevel::Functional);

        assert!((class.validate_config)(&serde_json::json!({"reg_shift": 2})).is_ok());
        assert!((class.validate_config)(&serde_json::json!({"reg_shift": 8})).is_err());
        assert!((class.validate_config)(&serde_json::json!({"unknown": 1})).is_err());
    }

    #[test]
    fn class_factory_builds_independent_consoles() {
        let class = uart_class().expect("UART class");
        let ComponentFactory::Unit(factory) = &class.factory else {
            panic!("UART class is not a unit factory");
        };
        let domain = DomainPath::root();
        let config = serde_json::json!({ "reg_shift": 0 });
        let build = |id: &str| -> (Box<dyn Unit>, Arc<dyn ConsoleIo>) {
            let unit_id = UnitId::new(id);
            let ctx = ComponentBuildCtx {
                id: &unit_id,
                domain: &domain,
                kind: "rhetsim-io-uart",
                config: &config,
                backend: Default::default(),
                timing: Default::default(),
                fidelity: FidelityLevel::Functional,
                manifest_dir: std::path::Path::new("."),
                mem_bus: None,
                function_reset: None,
                clock: None,
                timeline: None,
                trace_sink: None,
            };
            let unit = factory(&ctx).expect("UART unit");
            let console = unit.console_io().expect("UART console");
            (unit, console)
        };

        let (first_unit, first) = build("uart0");
        let (second_unit, second) = build("uart1");
        first_unit
            .as_mem_target()
            .expect("addressable")
            .write(0, MemAccessSize::U8, b'A' as u64)
            .unwrap();
        second_unit
            .as_mem_target()
            .expect("addressable")
            .write(0, MemAccessSize::U8, b'B' as u64)
            .unwrap();
        assert_eq!(first.take_output(), b"A");
        assert_eq!(second.take_output(), b"B");

        first.push_input(b"x");
        assert!(first.has_input());
        assert!(!second.has_input());
    }
}
