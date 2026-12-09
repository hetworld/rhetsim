//! RISC-V PLIC (Platform-Level Interrupt Controller)
//!
//! Memory map (SiFive spec):
//!   0x000000 ..= 0x000FFF  priority[1..=1023]  (4 bytes each, source 0 reserved)
//!   0x001000 ..= 0x00107F  pending[0..=31]      (32 × 4-byte words, bit per source)
//!   0x002000 ..= 0x1F1FFF  enable[ctx][0..=31]  (per-context enable bits, 0x80 stride)
//!   0x200000 ..= 0x3FFFFF  threshold/claim      (per-context, 0x1000 stride)
//!     +0x000  threshold
//!     +0x004  claim/complete
//!
//! Total size: 0x400000 (4 MiB)

use rhetsim_component::class::{
    ComponentCategory, ComponentClass, ComponentError, ComponentRole, ModelDesc,
};
use rhetsim_component::regs::{Access, RegSpec, RegisterArray, RegisterMap};
use rhetsim_component::rhetsim_core::backend::timing::FidelityLevel;
use rhetsim_component::rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_component::rhetsim_core::irq::{IrqLineSource, IrqSink};
use rhetsim_component::rhetsim_core::mem::{MemAccessSize, MemTarget};
use rhetsim_component::rhetsim_core::unit::{Unit, UnitCaps, UnitId};
use rhetsim_component::rhetsim_core::wake::WakeHook;
use rhetsim_component::Trace;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const PLIC_SIZE: u64 = 0x400_0000;
const MAX_SOURCES: usize = 1024;
const MAX_CONTEXTS: usize = 15872; // spec max
                                   // Reserved for priority-register range checks.
#[allow(dead_code)]
const PRIORITY_BASE: u64 = 0x0;
const PENDING_BASE: u64 = 0x1000;
const ENABLE_BASE: u64 = 0x2000;
const ENABLE_STRIDE: u64 = 0x80;
const CONTEXT_BASE: u64 = 0x20_0000;
const CONTEXT_STRIDE: u64 = 0x1000;

struct PlicState {
    priority: Vec<u32>,
    pending: Vec<u32>,
    enable: Vec<Vec<u32>>,
    threshold: Vec<u32>,
    claimed: Vec<Vec<u32>>,
    /// Per-source claim owner (0 = none, otherwise context + 1). Only used
    /// when `smp_claim` is enabled, so the sequential model is unchanged.
    owner: Vec<u32>,
}

pub struct Plic {
    id: UnitId,
    base: u64,
    num_sources: usize,
    num_contexts: usize,
    state: Arc<RwLock<PlicState>>,
    smp_claim: AtomicBool,
    /// K230-style claim: a claim read returns the pending source without
    /// gating further interrupts until a completion write. The vendor
    /// RT-Smart PLIC handler claims in a loop and never writes completion.
    auto_complete_claims: AtomicBool,
    /// K230-style local-core view: each core accesses the local M/S contexts
    /// 0/1; the SoC routes them to that core's context pair.
    local_core_view: AtomicBool,
    wake_hook: Arc<Mutex<Option<WakeHook>>>,
    trace: Arc<Mutex<Trace>>,
}

impl Plic {
    pub fn new(id: &str, num_sources: usize, num_contexts: usize, base: u64) -> Self {
        assert!(num_sources > 0 && num_sources <= MAX_SOURCES);
        assert!(num_contexts > 0 && num_contexts <= MAX_CONTEXTS);
        // Source IDs are 1..=num_sources and bit 0 is reserved, so the
        // pending/enable/claimed bitmaps need one extra bit for the last
        // source when num_sources is a multiple of 32.
        let words = (num_sources + 32) / 32;
        Self {
            id: UnitId::new(id),
            base,
            num_sources,
            num_contexts,
            state: Arc::new(RwLock::new(PlicState {
                priority: vec![0u32; num_sources + 1],
                pending: vec![0u32; words],
                enable: vec![vec![0u32; words]; num_contexts],
                threshold: vec![0u32; num_contexts],
                claimed: vec![vec![0u32; words]; num_contexts],
                owner: vec![0u32; num_sources + 1],
            })),
            smp_claim: AtomicBool::new(false),
            auto_complete_claims: AtomicBool::new(false),
            local_core_view: AtomicBool::new(false),
            wake_hook: Arc::new(Mutex::new(None)),
            trace: Arc::new(Mutex::new(Trace::new("rhetsim-intc-plic"))),
        }
    }

    /// Enable MTTCG claim ownership: a source may be claimed by only one
    /// context until it is completed. Off by default.
    pub fn set_smp_claim(&self, enabled: bool) {
        self.smp_claim.store(enabled, Ordering::Relaxed);
    }

    /// Model a PLIC that auto-completes a claim: the claim read returns the
    /// pending source but does not block the next claim of the same source
    /// until a completion write. The K230 vendor RT-Smart handler claims in a
    /// loop and never completes, so the level line must keep re-arming.
    pub fn set_auto_complete_claims(&self, enabled: bool) {
        self.auto_complete_claims.store(enabled, Ordering::Relaxed);
    }

    /// Enable the K230 per-core local view: accesses from core `i` to
    /// contexts 0/1 (its local M/S contexts) are routed to the model's
    /// context pair `2*i`/`2*i+1`.
    pub fn set_local_core_view(&self, enabled: bool) {
        self.local_core_view.store(enabled, Ordering::Relaxed);
    }

    /// Install the Component API trace handle.
    pub fn set_trace(&self, trace: Trace) {
        *self.trace.lock().expect("plic trace lock") = trace;
    }

    fn trace_event(&self, category: &str, message: impl Into<String>) {
        let trace = self.trace.lock().expect("plic trace lock");
        if trace.enabled() {
            trace.event(category, message.into());
        }
    }

    /// Translate a guest offset for the accessing core's local PLIC view.
    fn local_offset(&self, offset: u64, initiator: u32) -> u64 {
        let shift = 2 * initiator as usize;
        if !self.local_core_view.load(Ordering::Relaxed) || initiator == 0 {
            return offset;
        }
        if (ENABLE_BASE..CONTEXT_BASE).contains(&offset) {
            let rel = offset - ENABLE_BASE;
            let ctx = (rel / ENABLE_STRIDE) as usize;
            if ctx < 2 {
                return ENABLE_BASE + ((ctx + shift) as u64) * ENABLE_STRIDE + rel % ENABLE_STRIDE;
            }
        }
        if offset >= CONTEXT_BASE {
            let rel = offset - CONTEXT_BASE;
            let ctx = (rel / CONTEXT_STRIDE) as usize;
            if ctx < 2 {
                return CONTEXT_BASE
                    + ((ctx + shift) as u64) * CONTEXT_STRIDE
                    + rel % CONTEXT_STRIDE;
            }
        }
        offset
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

    pub fn pending_irq(&self, context: usize) -> Option<u32> {
        let state = self.state.read().unwrap();
        if context >= self.num_contexts {
            return None;
        }
        let smp = self.smp_claim.load(Ordering::Relaxed);
        let threshold = state.threshold[context];
        let words = self.num_sources.div_ceil(32);
        let mut best_irq: Option<u32> = None;
        let mut best_prio = 0u32;

        for w in 0..words {
            let candidates =
                state.pending[w] & state.enable[context][w] & !state.claimed[context][w];
            if candidates == 0 {
                continue;
            }
            for bit in 0..32 {
                if candidates & (1 << bit) == 0 {
                    continue;
                }
                let irq = (w * 32 + bit) as u32;
                if irq == 0 || irq as usize > self.num_sources {
                    continue;
                }
                if smp {
                    let owner = state.owner[irq as usize];
                    if owner != 0 && owner != context as u32 + 1 {
                        continue;
                    }
                }
                let prio = state.priority[irq as usize];
                if prio > threshold && prio > best_prio {
                    best_prio = prio;
                    best_irq = Some(irq);
                }
            }
        }
        best_irq
    }

    /// Claim under one write lock so two contexts cannot claim the same source
    /// when `smp_claim` is enabled.
    fn claim(&self, context: usize) -> Option<u32> {
        if context >= self.num_contexts {
            return None;
        }
        let smp = self.smp_claim.load(Ordering::Relaxed);
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        let threshold = state.threshold[context];
        let words = self.num_sources.div_ceil(32);
        let mut best_irq: Option<u32> = None;
        let mut best_prio = 0u32;
        for w in 0..words {
            let candidates =
                state.pending[w] & state.enable[context][w] & !state.claimed[context][w];
            if candidates == 0 {
                continue;
            }
            for bit in 0..32 {
                if candidates & (1 << bit) == 0 {
                    continue;
                }
                let irq = (w * 32 + bit) as u32;
                if irq == 0 || irq as usize > self.num_sources {
                    continue;
                }
                if smp {
                    let owner = state.owner[irq as usize];
                    if owner != 0 && owner != context as u32 + 1 {
                        continue;
                    }
                }
                let prio = state.priority[irq as usize];
                if prio > threshold && prio > best_prio {
                    best_prio = prio;
                    best_irq = Some(irq);
                }
            }
        }
        if let Some(irq) = best_irq {
            if !self.auto_complete_claims.load(Ordering::Relaxed) {
                let w = irq as usize / 32;
                let b = irq as usize % 32;
                state.claimed[context][w] |= 1 << b;
            }
            if smp {
                state.owner[irq as usize] = context as u32 + 1;
            }
        }
        best_irq
    }
}

impl Unit for Plic {
    fn id(&self) -> &UnitId {
        &self.id
    }
    fn kind(&self) -> &'static str {
        "rhetsim-intc-plic"
    }
    fn caps(&self) -> UnitCaps {
        UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SINK
    }

    fn as_mem_target(&self) -> Option<&dyn MemTarget> {
        Some(self)
    }

    fn as_irq_sink(&self) -> Option<Arc<dyn IrqSink>> {
        Some(Arc::new(self.sink_handle()))
    }

    fn reset(&mut self) -> OmniResult<()> {
        let mut state = self
            .state
            .write()
            .map_err(|e| OmniError::Internal(e.to_string()))?;
        state.priority.fill(0);
        state.pending.fill(0);
        state.threshold.fill(0);
        for v in &mut state.enable {
            v.fill(0);
        }
        for v in &mut state.claimed {
            v.fill(0);
        }
        state.owner.fill(0);
        Ok(())
    }
}

impl MemTarget for Plic {
    fn target_id(&self) -> u32 {
        0
    }
    fn base(&self) -> u64 {
        self.base
    }
    fn size(&self) -> u64 {
        PLIC_SIZE
    }

    fn read_from(&self, offset: u64, size: MemAccessSize, initiator: u32) -> OmniResult<u64> {
        self.read(self.local_offset(offset, initiator), size)
    }

    fn write_from(
        &self,
        offset: u64,
        size: MemAccessSize,
        val: u64,
        initiator: u32,
    ) -> OmniResult<()> {
        self.write(self.local_offset(offset, initiator), size, val)
    }

    fn read(&self, offset: u64, _size: MemAccessSize) -> OmniResult<u64> {
        let state = self
            .state
            .read()
            .map_err(|e| OmniError::Internal(e.to_string()))?;

        // Priority registers
        if offset < PENDING_BASE {
            let idx = (offset / 4) as usize;
            if idx > 0 && idx <= self.num_sources {
                return Ok(state.priority[idx] as u64);
            }
            return Ok(0);
        }

        // Pending registers
        if (PENDING_BASE..ENABLE_BASE).contains(&offset) {
            let word = ((offset - PENDING_BASE) / 4) as usize;
            if word < state.pending.len() {
                return Ok(state.pending[word] as u64);
            }
            return Ok(0);
        }

        // Enable registers
        if (ENABLE_BASE..CONTEXT_BASE).contains(&offset) {
            let rel = offset - ENABLE_BASE;
            let ctx = (rel / ENABLE_STRIDE) as usize;
            let word = ((rel % ENABLE_STRIDE) / 4) as usize;
            if ctx < self.num_contexts && word < state.enable[ctx].len() {
                return Ok(state.enable[ctx][word] as u64);
            }
            return Ok(0);
        }

        // Context threshold/claim
        if offset >= CONTEXT_BASE {
            let rel = offset - CONTEXT_BASE;
            let ctx = (rel / CONTEXT_STRIDE) as usize;
            let reg = rel % CONTEXT_STRIDE;
            if ctx < self.num_contexts {
                match reg {
                    0 => return Ok(state.threshold[ctx] as u64),
                    4 => {
                        // Claim under one write lock: return the
                        // highest-priority pending+enabled IRQ.
                        drop(state);
                        if let Some(irq) = self.claim(ctx) {
                            self.trace_event("plic", format!("claim context={ctx} irq={irq}"));
                            return Ok(irq as u64);
                        }
                        return Ok(0);
                    }
                    _ => {}
                }
            }
        }

        Ok(0)
    }

    fn write(&self, offset: u64, _size: MemAccessSize, val: u64) -> OmniResult<()> {
        let changed = {
            let mut state = self
                .state
                .write()
                .map_err(|e| OmniError::Internal(e.to_string()))?;

            // Priority
            if offset < PENDING_BASE {
                let idx = (offset / 4) as usize;
                if idx > 0 && idx <= self.num_sources {
                    state.priority[idx] = val as u32;
                    self.trace_event("plic", format!("priority source={idx} value={val}"));
                    true
                } else {
                    false
                }
            } else if (PENDING_BASE..ENABLE_BASE).contains(&offset) {
                // Pending: read-only (set via IrqSink::raise)
                false
            } else if (ENABLE_BASE..CONTEXT_BASE).contains(&offset) {
                // Enable
                let rel = offset - ENABLE_BASE;
                let ctx = (rel / ENABLE_STRIDE) as usize;
                let word = ((rel % ENABLE_STRIDE) / 4) as usize;
                if ctx < self.num_contexts && word < state.enable[ctx].len() {
                    state.enable[ctx][word] = val as u32;
                    self.trace_event(
                        "plic",
                        format!("enable context={ctx} word={word} value=0x{val:08X}"),
                    );
                    true
                } else {
                    false
                }
            } else if offset >= CONTEXT_BASE {
                // Context threshold/complete
                let rel = offset - CONTEXT_BASE;
                let ctx = (rel / CONTEXT_STRIDE) as usize;
                let reg = rel % CONTEXT_STRIDE;
                if ctx >= self.num_contexts {
                    false
                } else {
                    match reg {
                        0 => {
                            state.threshold[ctx] = val as u32;
                            self.trace_event(
                                "plic",
                                format!("threshold context={ctx} value={val}"),
                            );
                            true
                        }
                        4 => {
                            // Complete: deactivate the source. Keep the pending
                            // bit as the level state: if the source is still
                            // asserted (e.g. UART RX FIFO not empty), the next
                            // pending_irq() must deliver it again.
                            let irq = val as u32;
                            if (irq as usize) <= self.num_sources {
                                let w = irq as usize / 32;
                                let b = irq as usize % 32;
                                state.claimed[ctx][w] &= !(1 << b);
                                if state.owner[irq as usize] == ctx as u32 + 1 {
                                    state.owner[irq as usize] = 0;
                                }
                                self.trace_event(
                                    "plic",
                                    format!("complete context={ctx} irq={irq}"),
                                );
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    }
                }
            } else {
                false
            }
        };

        if changed {
            self.notify_wake();
        }
        Ok(())
    }
}

impl Plic {
    fn sink_handle(&self) -> PlicSink {
        PlicSink {
            state: Arc::clone(&self.state),
            num_sources: self.num_sources,
            wake_hook: Arc::clone(&self.wake_hook),
            trace: Arc::clone(&self.trace),
        }
    }
}

impl IrqSink for Plic {
    fn raise(&self, irq_num: u32) -> OmniResult<()> {
        self.sink_handle().raise(irq_num)
    }

    fn lower(&self, irq_num: u32) -> OmniResult<()> {
        self.sink_handle().lower(irq_num)
    }

    fn irq_count(&self) -> u32 {
        self.num_sources as u32
    }
}

/// 与 PLIC 共享状态的 sink 句柄，可由 Realizer 挂到 IRQ 总线上。
struct PlicSink {
    state: Arc<RwLock<PlicState>>,
    num_sources: usize,
    wake_hook: Arc<Mutex<Option<WakeHook>>>,
    trace: Arc<Mutex<Trace>>,
}

impl PlicSink {
    fn trace_event(&self, category: &str, message: impl Into<String>) {
        let trace = self.trace.lock().expect("plic trace lock");
        if trace.enabled() {
            trace.event(category, message.into());
        }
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
}

impl IrqSink for PlicSink {
    fn raise(&self, irq_num: u32) -> OmniResult<()> {
        if irq_num == 0 || irq_num as usize > self.num_sources {
            return Err(OmniError::IrqNotFound(format!(
                "source {} out of range",
                irq_num
            )));
        }
        {
            let mut state = self
                .state
                .write()
                .map_err(|e| OmniError::Internal(e.to_string()))?;
            let w = irq_num as usize / 32;
            let b = irq_num as usize % 32;
            state.pending[w] |= 1 << b;
        }
        self.trace_event("plic", format!("raise source={irq_num}"));
        self.notify_wake();
        Ok(())
    }

    fn lower(&self, irq_num: u32) -> OmniResult<()> {
        if irq_num == 0 || irq_num as usize > self.num_sources {
            return Err(OmniError::IrqNotFound(format!(
                "source {} out of range",
                irq_num
            )));
        }
        {
            let mut state = self
                .state
                .write()
                .map_err(|e| OmniError::Internal(e.to_string()))?;
            let w = irq_num as usize / 32;
            let b = irq_num as usize % 32;
            state.pending[w] &= !(1 << b);
        }
        self.trace_event("plic", format!("lower source={irq_num}"));
        self.notify_wake();
        Ok(())
    }

    fn irq_count(&self) -> u32 {
        self.num_sources as u32
    }
}

/// 某个 PLIC context 的输出线，可由 RISC-V CPU 轮询同步到 mip.MEIP/SEIP。
pub struct PlicContextLine {
    plic: Arc<Plic>,
    context: usize,
}

impl PlicContextLine {
    pub fn new(plic: Arc<Plic>, context: usize) -> Self {
        Self { plic, context }
    }
}

impl IrqLineSource for PlicContextLine {
    fn is_asserted(&self) -> bool {
        self.plic.pending_irq(self.context).is_some()
    }
}

pub fn register() {}

/// Typed manifest configuration for the PLIC.
#[derive(Debug, Clone, serde::Deserialize, rhetsim_component::ComponentConfig)]
#[serde(deny_unknown_fields)]
#[config(validate = "validate_plic_config")]
pub struct PlicConfig {
    /// Number of interrupt sources (IDs 1..=num_sources).
    #[serde(default = "default_sources")]
    pub num_sources: usize,
    /// Number of contexts (usually 2 per hart).
    #[serde(default = "default_contexts")]
    pub num_contexts: usize,
    /// MMIO base address.
    #[serde(default = "default_base")]
    pub base: u64,
    /// K230-style claim without completion writes.
    #[serde(default)]
    pub auto_complete_claims: bool,
    /// K230 per-core local M/S context view.
    #[serde(default)]
    pub local_core_view: bool,
}

fn default_sources() -> usize {
    64
}

fn default_contexts() -> usize {
    2
}

fn default_base() -> u64 {
    0x0C00_0000
}

fn validate_plic_config(config: &PlicConfig) -> Result<(), String> {
    if config.num_sources == 0 || config.num_sources > MAX_SOURCES {
        return Err(format!(
            "num_sources {} is outside 1..={MAX_SOURCES}",
            config.num_sources
        ));
    }
    if config.num_contexts == 0 || config.num_contexts > MAX_CONTEXTS {
        return Err(format!(
            "num_contexts {} is outside 1..={MAX_CONTEXTS}",
            config.num_contexts
        ));
    }
    Ok(())
}

fn plic_register_map() -> RegisterMap {
    RegisterMap {
        registers: vec![
            RegSpec::new(0x0000, "PRIORITY", 4, Access::Rw, 0),
            RegSpec::new(0x1000, "PENDING", 4, Access::Ro, 0),
            RegSpec::new(0x2000, "ENABLE", 4, Access::Rw, 0),
            RegSpec::new(0x20_0000, "CONTEXT", 4, Access::Rw, 0),
        ],
        arrays: vec![
            RegisterArray {
                name: "priority",
                base: 0,
                stride: 4,
                count: 64,
                width: 4,
                access: Access::Rw,
                reset: 0,
            },
            RegisterArray {
                name: "pending",
                base: 0x1000,
                stride: 4,
                count: 32,
                width: 4,
                access: Access::Ro,
                reset: 0,
            },
            RegisterArray {
                name: "enable",
                base: 0x2000,
                stride: ENABLE_STRIDE,
                count: 2,
                width: 4,
                access: Access::Rw,
                reset: 0,
            },
            RegisterArray {
                name: "context",
                base: CONTEXT_BASE,
                stride: CONTEXT_STRIDE,
                count: 2,
                width: 4,
                access: Access::Rw,
                reset: 0,
            },
        ],
    }
}

/// Component class metadata and factory for the PLIC.
pub fn plic_class() -> Result<ComponentClass, ComponentError> {
    ComponentClass::builder("rhetsim-intc-plic", ComponentCategory::InterruptController)
        .version(env!("CARGO_PKG_VERSION"))
        .caps(UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SINK)
        .roles(&[ComponentRole::MmioDevice, ComponentRole::IrqSink])
        .fidelities(&[FidelityLevel::Functional])
        .models(&[ModelDesc::new("plic", FidelityLevel::Functional)])
        .config::<PlicConfig>()
        .registers(plic_register_map())
        .unit_factory(|ctx| {
            let config = ctx.config::<PlicConfig>()?;
            let plic = Plic::new(
                ctx.id.as_str(),
                config.num_sources,
                config.num_contexts,
                config.base,
            );
            plic.set_auto_complete_claims(config.auto_complete_claims);
            plic.set_local_core_view(config.local_core_view);
            plic.set_trace(ctx.trace("rhetsim-intc-plic"));
            Ok(Box::new(plic))
        })
        .build()
}

rhetsim_component::register_component!(plic_class, PLIC_CLASS_REGISTRATION);

#[cfg(test)]
mod class_tests {
    use super::*;

    #[test]
    fn plic_class_metadata_and_typed_config() {
        let class = plic_class().expect("PLIC class");
        assert_eq!(class.kind, "rhetsim-intc-plic");
        assert_eq!(class.category, ComponentCategory::InterruptController);
        assert!(class.caps.contains(UnitCaps::ADDRESSABLE));
        assert!(class.caps.contains(UnitCaps::IRQ_SINK));
        let registers = class.registers.as_ref().expect("register map");
        assert_eq!(registers.registers[0].name, "PRIORITY");
        assert_eq!(registers.arrays.len(), 4);

        assert!((class.validate_config)(
            &serde_json::json!({"num_sources": 223, "num_contexts": 4, "base": 0x0C00_0000})
        )
        .is_ok());
        assert!((class.validate_config)(&serde_json::json!({"num_sources": 0})).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_priority_read_write() {
        let plic = Plic::new("plic0", 32, 2, 0x0C00_0000);
        plic.write(4, MemAccessSize::U32, 7).unwrap(); // source 1 priority = 7
        assert_eq!(plic.read(4, MemAccessSize::U32).unwrap(), 7);
    }

    #[test]
    fn test_raise_pending() {
        let plic = Plic::new("plic0", 32, 2, 0x0C00_0000);
        plic.raise(1).unwrap();
        let pending = plic.read(PENDING_BASE, MemAccessSize::U32).unwrap();
        assert_eq!(pending & 0x2, 0x2); // bit 1 set
    }

    #[test]
    fn test_claim_complete() {
        let plic = Plic::new("plic0", 32, 2, 0x0C00_0000);

        // Set priority for source 1
        plic.write(4, MemAccessSize::U32, 5).unwrap();
        // Enable source 1 for context 0
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x2).unwrap(); // bit 1
                                                                   // Set threshold to 0 for context 0
        plic.write(CONTEXT_BASE, MemAccessSize::U32, 0).unwrap();

        // Raise source 1
        plic.raise(1).unwrap();

        // Check pending_irq
        assert_eq!(plic.pending_irq(0), Some(1));

        // Claim
        let claimed = plic.read(CONTEXT_BASE + 4, MemAccessSize::U32).unwrap();
        assert_eq!(claimed, 1);

        // After claim, should not be claimable again
        assert_eq!(plic.pending_irq(0), None);

        // Source deasserts while the interrupt is claimed, then complete.
        plic.lower(1).unwrap();
        plic.write(CONTEXT_BASE + 4, MemAccessSize::U32, 1).unwrap();

        // Pending should be cleared
        let pending = plic.read(PENDING_BASE, MemAccessSize::U32).unwrap();
        assert_eq!(pending & 0x2, 0);
    }

    #[test]
    fn test_auto_complete_claim_keeps_a_level_source_claimable() {
        let plic = Plic::new("plic0", 32, 2, 0x0C00_0000);
        plic.set_auto_complete_claims(true);
        plic.write(4, MemAccessSize::U32, 1).unwrap();
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x2).unwrap();
        plic.raise(1).unwrap();

        // The vendor RT-Smart handler claims in a loop without completing.
        assert_eq!(plic.read(CONTEXT_BASE + 4, MemAccessSize::U32).unwrap(), 1);
        assert_eq!(plic.pending_irq(0), Some(1));
        assert_eq!(plic.read(CONTEXT_BASE + 4, MemAccessSize::U32).unwrap(), 1);

        // The line lowers only when the device clears it.
        plic.lower(1).unwrap();
        assert_eq!(plic.pending_irq(0), None);
        assert_eq!(plic.read(CONTEXT_BASE + 4, MemAccessSize::U32).unwrap(), 0);
    }

    #[test]
    fn test_level_reattach_after_complete() {
        let plic = Plic::new("plic0", 32, 2, 0x0C00_0000);
        plic.write(4, MemAccessSize::U32, 1).unwrap();
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x2).unwrap();
        plic.raise(1).unwrap();
        // Claim + complete while the source line is still asserted.
        assert_eq!(plic.read(CONTEXT_BASE + 4, MemAccessSize::U32).unwrap(), 1);
        plic.write(CONTEXT_BASE + 4, MemAccessSize::U32, 1).unwrap();

        // Level is still high, so the PLIC must present it again.
        assert_eq!(plic.pending_irq(0), Some(1));

        // Deasserting the source clears it.
        plic.lower(1).unwrap();
        assert_eq!(plic.pending_irq(0), None);
    }

    #[test]
    fn test_context_line() {
        let plic = Arc::new(Plic::new("plic0", 32, 2, 0x0C00_0000));
        // Enable source 1 for context 1 only.
        plic.write(4, MemAccessSize::U32, 1).unwrap();
        plic.write(ENABLE_BASE + ENABLE_STRIDE, MemAccessSize::U32, 0x2)
            .unwrap();
        plic.raise(1).unwrap();

        let s_line = PlicContextLine::new(plic.clone(), 1);
        assert!(s_line.is_asserted());

        let m_line = PlicContextLine::new(plic, 0);
        assert!(!m_line.is_asserted());
    }

    #[test]
    fn test_priority_ordering() {
        let plic = Plic::new("plic0", 32, 1, 0x0C00_0000);

        // Source 1 priority 3, source 2 priority 7
        plic.write(4, MemAccessSize::U32, 3).unwrap();
        plic.write(8, MemAccessSize::U32, 7).unwrap();

        // Enable both for context 0
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x6).unwrap(); // bits 1,2

        // Raise both
        plic.raise(1).unwrap();
        plic.raise(2).unwrap();

        // Should claim source 2 (higher priority)
        assert_eq!(plic.pending_irq(0), Some(2));
    }

    #[test]
    fn test_threshold() {
        let plic = Plic::new("plic0", 32, 1, 0x0C00_0000);

        plic.write(4, MemAccessSize::U32, 3).unwrap(); // source 1 prio 3
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x2).unwrap();
        plic.raise(1).unwrap();

        // Threshold = 3 → source 1 (prio 3) should NOT fire (must be > threshold)
        plic.write(CONTEXT_BASE, MemAccessSize::U32, 3).unwrap();
        assert_eq!(plic.pending_irq(0), None);

        // Threshold = 2 → should fire
        plic.write(CONTEXT_BASE, MemAccessSize::U32, 2).unwrap();
        assert_eq!(plic.pending_irq(0), Some(1));
    }

    #[test]
    fn test_irq_source_zero_reserved() {
        let plic = Plic::new("plic0", 32, 1, 0x0C00_0000);
        assert!(plic.raise(0).is_err());
    }

    #[test]
    fn test_reset() {
        let mut plic = Plic::new("plic0", 32, 1, 0x0C00_0000);
        plic.write(4, MemAccessSize::U32, 7).unwrap();
        plic.raise(1).unwrap();
        plic.reset().unwrap();
        assert_eq!(plic.read(4, MemAccessSize::U32).unwrap(), 0);
        assert_eq!(plic.pending_irq(0), None);
    }

    #[test]
    fn test_smp_claim_owner() {
        let plic = Plic::new("plic0", 32, 2, 0x0C00_0000);
        plic.set_smp_claim(true);
        plic.write(4, MemAccessSize::U32, 1).unwrap();
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x2).unwrap();
        plic.write(ENABLE_BASE + ENABLE_STRIDE, MemAccessSize::U32, 0x2)
            .unwrap();
        plic.raise(1).unwrap();

        // Context 0 claims the source; context 1 must not see it until the
        // completing context releases it.
        assert_eq!(plic.read(CONTEXT_BASE + 4, MemAccessSize::U32).unwrap(), 1);
        assert_eq!(plic.pending_irq(0), None);
        assert_eq!(plic.pending_irq(1), None);

        plic.write(CONTEXT_BASE + 4, MemAccessSize::U32, 1).unwrap();
        assert_eq!(
            plic.read(CONTEXT_BASE + CONTEXT_STRIDE + 4, MemAccessSize::U32)
                .unwrap(),
            1
        );
    }

    #[test]
    fn test_smp_claim_concurrent() {
        use std::thread;

        let plic = Arc::new(Plic::new("plic0", 32, 2, 0x0C00_0000));
        plic.set_smp_claim(true);
        plic.write(4, MemAccessSize::U32, 1).unwrap();
        plic.write(ENABLE_BASE, MemAccessSize::U32, 0x2).unwrap();
        plic.write(ENABLE_BASE + ENABLE_STRIDE, MemAccessSize::U32, 0x2)
            .unwrap();
        plic.raise(1).unwrap();

        let mut handles = Vec::new();
        for ctx in 0..2usize {
            let plic = Arc::clone(&plic);
            handles.push(thread::spawn(move || {
                plic.read(
                    CONTEXT_BASE + ctx as u64 * CONTEXT_STRIDE + 4,
                    MemAccessSize::U32,
                )
                .unwrap()
            }));
        }
        let results: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|&&v| v == 1).count(), 1);
    }

    #[test]
    fn test_wake_hook_fires() {
        use std::sync::atomic::AtomicUsize;

        let plic = Plic::new("plic0", 32, 1, 0x0C00_0000);
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        plic.set_wake_hook(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        })));
        plic.raise(1).unwrap();
        plic.write(4, MemAccessSize::U32, 1).unwrap();
        assert!(count.load(Ordering::Relaxed) >= 2);
        plic.set_wake_hook(None);
    }
    #[test]
    fn sink_handle_shares_pending_state() {
        let plic = Plic::new("plic0", 64, 2, 0x0C00_0000);
        let sink = Unit::as_irq_sink(&plic).expect("sink");
        sink.raise(10).unwrap();
        let pending = plic.read(PENDING_BASE, MemAccessSize::U32).unwrap();
        assert_eq!(pending & (1 << 10), 1 << 10);
        sink.lower(10).unwrap();
        let pending = plic.read(PENDING_BASE, MemAccessSize::U32).unwrap();
        assert_eq!(pending & (1 << 10), 0);
    }
}
