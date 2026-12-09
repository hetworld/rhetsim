//! IRQ output handle for component authors.
//!
//! Components resolve a named IRQ port during `realize` and use the handle
//! to drive the line. `raise`/`lower` always forward to the sink, preserving
//! edge-counting semantics; `set` deduplicates the level and reports whether
//! it changed, which is what level-triggered devices want.

use rhetsim_core::bus::irq_bus::IrqRouter;
use rhetsim_core::error::OmniResult;
use rhetsim_core::irq::IrqLine;
use rhetsim_core::unit::UnitId;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A named interrupt line owned by a component.
#[derive(Clone, Default)]
pub struct IrqOutput {
    line: Arc<Mutex<Option<IrqLine>>>,
    asserted: Arc<AtomicBool>,
}

impl IrqOutput {
    /// Build a handle, optionally attached to a line.
    pub fn new(line: Option<IrqLine>) -> Self {
        Self {
            line: Arc::new(Mutex::new(line)),
            asserted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Resolve a port registered in the IRQ router.
    pub fn resolve(router: &IrqRouter, unit: &UnitId, port: &str) -> Option<Self> {
        router
            .get_line(unit, port)
            .ok()
            .map(|line| Self::new(Some(line)))
    }

    /// Attach (or replace) the line after construction.
    pub fn attach(&self, line: IrqLine) {
        if let Ok(mut slot) = self.line.lock() {
            *slot = Some(line);
        }
    }

    /// Raise the line unconditionally.
    pub fn raise(&self) -> OmniResult<()> {
        let line = self
            .line
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().cloned());
        if let Some(line) = line {
            line.raise()?;
        }
        self.asserted.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Lower the line unconditionally.
    pub fn lower(&self) -> OmniResult<()> {
        let line = self
            .line
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().cloned());
        if let Some(line) = line {
            line.lower()?;
        }
        self.asserted.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Set the line level, returning whether this call changed it.
    pub fn set(&self, asserted: bool) -> OmniResult<bool> {
        if self.asserted.swap(asserted, Ordering::SeqCst) == asserted {
            return Ok(false);
        }
        if asserted {
            self.raise()?;
        } else {
            self.lower()?;
        }
        Ok(true)
    }

    /// Last level driven through this handle.
    pub fn is_asserted(&self) -> bool {
        self.asserted.load(Ordering::SeqCst)
    }

    /// Interrupt number of the attached line.
    pub fn irq_num(&self) -> Option<u32> {
        self.line
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|line| line.irq_num))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhetsim_core::irq::IrqSink;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingSink {
        raised: Mutex<Vec<u32>>,
        lowered: Mutex<Vec<u32>>,
    }

    impl IrqSink for RecordingSink {
        fn raise(&self, irq_num: u32) -> OmniResult<()> {
            self.raised.lock().expect("raised").push(irq_num);
            Ok(())
        }

        fn lower(&self, irq_num: u32) -> OmniResult<()> {
            self.lowered.lock().expect("lowered").push(irq_num);
            Ok(())
        }

        fn irq_count(&self) -> u32 {
            32
        }
    }

    #[test]
    fn raise_forwards_and_set_deduplicates() {
        let sink = Arc::new(RecordingSink::default());
        let irq = IrqOutput::new(Some(IrqLine::new(sink.clone(), 7)));
        irq.raise().expect("raise");
        irq.raise().expect("raise again");
        assert_eq!(*sink.raised.lock().expect("raised"), vec![7, 7]);
        assert!(!irq.set(true).expect("already raised"));
        assert!(irq.set(false).expect("lower"));
        assert!(!irq.set(false).expect("already lowered"));
        assert_eq!(*sink.lowered.lock().expect("lowered"), vec![7]);
        assert_eq!(irq.irq_num(), Some(7));
    }
}
