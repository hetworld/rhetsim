//! Component-author template: a minimal memory-mapped timer.
//!
//! This crate demonstrates the full Component API surface an external author
//! needs: a typed configuration, a register bank, MMIO dispatch, an IRQ
//! output handle and a deterministic clock. Copy this directory, rename the
//! package/kind, and keep the `tests/conformance.rs` suite.

use rhetsim_component::prelude::*;
use rhetsim_component::regs::{RegisterBank, RegisterMap};
use std::sync::{Mutex, MutexGuard};

rhetsim_component::regs! {
    /// Timer register map.
    pub mod timer_regs {
        CTRL = 0x00, u32, rw, 0x00;
        STATUS = 0x04, u32, ro, 0x00, special;
        COUNT = 0x08, u32, ro, 0x00, special;
        PERIOD = 0x0c, u32, rw, 0x03e8;
    }
}

/// Typed manifest configuration.
#[derive(Debug, Clone, serde::Deserialize, rhetsim_component::ComponentConfig)]
#[serde(deny_unknown_fields)]
pub struct TimerConfig {
    /// Default period in nanoseconds.
    #[serde(default = "default_period")]
    pub period_ns: u64,
}

fn default_period() -> u64 {
    1_000
}

#[derive(Default)]
struct TimerState {
    enabled: bool,
    deadline_ns: u64,
}

/// The timer device.
pub struct Timer {
    id: UnitId,
    bank: Mutex<RegisterBank>,
    state: Mutex<TimerState>,
    clock: Clock,
    irq: IrqOutput,
    trace: Trace,
}

impl Timer {
    /// Create a timer.
    pub fn new(id: &str, period_ns: u64, clock: Clock, trace: Trace) -> Self {
        let timer = Self {
            id: UnitId::new(id),
            bank: Mutex::new(RegisterBank::new(timer_regs::REGS)),
            state: Mutex::new(TimerState::default()),
            clock,
            irq: IrqOutput::default(),
            trace,
        };
        timer.write_period(period_ns);
        timer
    }

    fn bank(&self) -> MutexGuard<'_, RegisterBank> {
        self.bank.lock().expect("timer bank lock")
    }

    fn state(&self) -> MutexGuard<'_, TimerState> {
        self.state.lock().expect("timer state lock")
    }

    fn write_period(&self, period_ns: u64) {
        let _ = self
            .bank()
            .write_at(timer_regs::PERIOD, MemAccessSize::U32, period_ns);
    }

    fn period(&self) -> u64 {
        self.bank()
            .read_at(timer_regs::PERIOD, MemAccessSize::U32)
            .unwrap_or(0)
    }

    fn expired(&self) -> bool {
        let state = self.state();
        state.enabled && self.clock.now_ns() >= state.deadline_ns
    }

    fn update_irq(&self) {
        let asserted = self.expired();
        let _ = self.irq.set(asserted);
        if self.trace.enabled() {
            self.trace
                .event("timer", format!("irq asserted={asserted}"));
        }
    }
}

impl Unit for Timer {
    fn id(&self) -> &UnitId {
        &self.id
    }

    fn kind(&self) -> &'static str {
        "component-timer"
    }

    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn irq_source_descs(&self) -> &[IrqSourceDesc] {
        static DESCS: std::sync::OnceLock<Vec<IrqSourceDesc>> = std::sync::OnceLock::new();
        DESCS.get_or_init(|| {
            vec![IrqSourceDesc {
                name: "irq".to_string(),
                kind: rhetsim_component::rhetsim_core::irq::IrqKind::LevelSensitive,
            }]
        })
    }

    fn realize(&mut self, ctx: &mut RealizeCtx) -> OmniResult<()> {
        if let Some(irq) = IrqOutput::resolve(ctx.irq_router, self.id(), "irq") {
            self.irq = irq;
        }
        Ok(())
    }

    fn reset(&mut self) -> OmniResult<()> {
        self.bank().reset();
        *self.state() = TimerState::default();
        let _ = self.irq.lower();
        Ok(())
    }
}

impl MemTarget for Timer {
    fn target_id(&self) -> u32 {
        0x5449_4d45
    }

    fn base(&self) -> u64 {
        0
    }

    fn size(&self) -> u64 {
        0x100
    }

    fn read(&self, offset: u64, size: MemAccessSize) -> OmniResult<u64> {
        match offset {
            timer_regs::STATUS => {
                self.update_irq();
                Ok(u64::from(self.expired()))
            }
            timer_regs::COUNT => {
                let state = self.state();
                if state.enabled {
                    Ok(self
                        .clock
                        .now_ns()
                        .saturating_sub(state.deadline_ns.saturating_sub(self.period())))
                } else {
                    Ok(0)
                }
            }
            _ => self.bank().read_at(offset, size),
        }
    }

    fn write(&self, offset: u64, size: MemAccessSize, value: u64) -> OmniResult<()> {
        match offset {
            timer_regs::CTRL => {
                self.bank().write_at(offset, size, value)?;
                let enabled = value & 1 != 0;
                {
                    let mut state = self.state();
                    state.enabled = enabled;
                    state.deadline_ns = self.clock.now_ns().saturating_add(self.period());
                }
                self.update_irq();
            }
            timer_regs::PERIOD => {
                self.bank().write_at(offset, size, value)?;
            }
            _ => {
                self.bank().write_at(offset, size, value)?;
            }
        }
        Ok(())
    }
}

/// Component class metadata and factory.
pub fn timer_class() -> Result<ComponentClass, ComponentError> {
    ComponentClass::builder("component-timer", ComponentCategory::Io)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE)
        .roles(&[ComponentRole::MmioDevice, ComponentRole::IrqSource])
        .fidelities(&[FidelityLevel::Functional])
        .models(&[ModelDesc::new("functional", FidelityLevel::Functional)])
        .config::<TimerConfig>()
        .registers(RegisterMap {
            registers: timer_regs::REGS.to_vec(),
            arrays: Vec::new(),
        })
        .unit_factory(|ctx| {
            let config = ctx.config::<TimerConfig>()?;
            Ok(Box::new(Timer::new(
                ctx.id.as_str(),
                config.period_ns,
                ctx.clock(),
                ctx.trace("component-timer"),
            )))
        })
        .build()
}

rhetsim_component::register_component!(timer_class, TIMER_CLASS_REGISTRATION);
