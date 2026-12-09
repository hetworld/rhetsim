//! A5.4 — boot sequencer ordering, timeout and no-op behavior.

use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::unit::{BootSide, BootStep};
use rhetsim_runtime::{BootBackend, BootSequencer};

#[derive(Default)]
struct Recorder {
    calls: Vec<String>,
    ready: bool,
}

impl BootBackend for Recorder {
    fn power_on(&mut self, domain: &str) -> OmniResult<()> {
        self.calls.push(format!("power_on {domain}"));
        Ok(())
    }
    fn power_off(&mut self, domain: &str) -> OmniResult<()> {
        self.calls.push(format!("power_off {domain}"));
        Ok(())
    }
    fn reset(&mut self, domain: &str) -> OmniResult<()> {
        self.calls.push(format!("reset {domain}"));
        Ok(())
    }
    fn load_firmware(&mut self, domain: &str) -> OmniResult<()> {
        self.calls.push(format!("load_firmware {domain}"));
        Ok(())
    }
    fn run_until_ready(
        &mut self,
        domain: &str,
        boundary: &str,
        side: BootSide,
        register: u8,
        value: u64,
        timeout_steps: u64,
    ) -> OmniResult<bool> {
        self.calls.push(format!(
            "wait_ready {domain} {boundary} {} {register} {value:#x} {timeout_steps}",
            side.name()
        ));
        Ok(self.ready)
    }
    fn release(&mut self, domain: &str) -> OmniResult<()> {
        self.calls.push(format!("release {domain}"));
        Ok(())
    }
    fn delay(&mut self, steps: u64) -> OmniResult<()> {
        self.calls.push(format!("delay {steps}"));
        Ok(())
    }
}

#[test]
fn runs_scp_first_then_releases_the_root() {
    let steps = vec![
        BootStep::PowerOn {
            domain: "scp".to_string(),
        },
        BootStep::WaitReady {
            domain: "scp".to_string(),
            boundary: "mhu0".to_string(),
            side: BootSide::A,
            register: 0,
            value: 0x5343_5021,
            timeout_steps: 1000,
        },
        BootStep::Release {
            domain: "root".to_string(),
        },
    ];
    let mut backend = Recorder {
        ready: true,
        ..Recorder::default()
    };
    BootSequencer::run(&mut backend, &steps).expect("sequence");
    assert_eq!(
        backend.calls,
        vec![
            "power_on scp".to_string(),
            "wait_ready scp mhu0 a 0 0x53435021 1000".to_string(),
            "release root".to_string(),
        ]
    );
}

#[test]
fn an_unready_domain_times_out_after_the_step_budget() {
    let steps = vec![BootStep::WaitReady {
        domain: "scp".to_string(),
        boundary: "mhu0".to_string(),
        side: BootSide::B,
        register: 1,
        value: 1,
        timeout_steps: 10,
    }];
    let mut backend = Recorder::default();
    let error = BootSequencer::run(&mut backend, &steps).expect_err("timeout");
    assert!(matches!(error, OmniError::Timeout(_)), "{error}");
    assert!(error.to_string().contains("within 10 steps"), "{error}");
}

#[test]
fn an_empty_sequence_is_a_no_op() {
    let mut backend = Recorder::default();
    BootSequencer::run(&mut backend, &[]).expect("empty sequence");
    assert!(backend.calls.is_empty());
}

#[test]
fn later_steps_do_not_run_after_a_failure() {
    let steps = vec![
        BootStep::PowerOn {
            domain: "scp".to_string(),
        },
        BootStep::WaitReady {
            domain: "scp".to_string(),
            boundary: "mhu0".to_string(),
            side: BootSide::A,
            register: 0,
            value: 1,
            timeout_steps: 5,
        },
        BootStep::Release {
            domain: "root".to_string(),
        },
    ];
    let mut backend = Recorder::default();
    assert!(BootSequencer::run(&mut backend, &steps).is_err());
    assert_eq!(
        backend.calls,
        vec![
            "power_on scp".to_string(),
            "wait_ready scp mhu0 a 0 0x1 5".to_string(),
        ]
    );
}
