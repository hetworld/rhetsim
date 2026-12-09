//! Console, serial input and raw-terminal setup for the root boot.

use crate::cli::args::ParsedArgs;
use crate::*;
use rhetsim_manifest::DomainView;
use std::path::Path;

/// Serial/console state prepared before the root machine runs.
pub(crate) struct ConsoleState {
    pub(crate) boot_uart: BootUart,
    pub(crate) uart: Arc<dyn ConsoleIo>,
    pub(crate) uart_base: u64,
    pub(crate) uart_irq: u32,
    pub(crate) uart_log_path: Option<String>,
    pub(crate) console_out: Option<Box<dyn IoWrite>>,
    pub(crate) aux_uart_id: String,
    pub(crate) aux_console_out: Option<Box<dyn IoWrite>>,
    pub(crate) uart_input: Option<Vec<u8>>,
    pub(crate) aux_uart_input: Option<Vec<u8>>,
    pub(crate) uart_input_at: u64,
    pub(crate) aux_input_at: u64,
    pub(crate) timed_uart_inputs: Vec<(u64, Vec<u8>)>,
    pub(crate) timed_aux_inputs: Vec<(u64, Vec<u8>)>,
    pub(crate) child_uart_inputs: Vec<(usize, u64, Vec<u8>)>,
    pub(crate) child_stop_markers: Vec<(usize, Vec<u8>)>,
    pub(crate) dump_at_ticks: Option<u64>,
    pub(crate) raw_guard: Option<RawTermGuard>,
    pub(crate) stop_slot: Arc<Mutex<Arc<AtomicBool>>>,
    pub(crate) stdin_thread: Option<std::thread::JoinHandle<()>>,
    pub(crate) aux_uart_slot: Arc<Mutex<Option<Arc<dyn ConsoleIo>>>>,
    pub(crate) aux_input_thread: Option<std::thread::JoinHandle<()>>,
}

pub(crate) fn prepare_console(
    view: &DomainView<'_>,
    parsed: &ParsedArgs,
    interactive: bool,
    timebase_hz: u64,
    active_children: &[ActiveChildSpec<'_>],
    manifest_dir: &Path,
    aux_uart_default: Option<&str>,
) -> ConsoleState {
    // K230 UARTs use the DesignWare APB register layout (reg-shift=2,
    // reg-io-width=4); plain 16550 units keep the byte-spaced default.
    let uart_shift = view.unit_config_u64("uart0", "reg_shift", 0) as u32;
    let boot_uart = match build_boot_uart(
        view.unit("uart0"),
        "uart0",
        uart_shift,
        &rhetsim_component::DomainPath::root(),
        manifest_dir,
    ) {
        Ok(uart) => uart,
        Err(err) => {
            error!(target: "boot", "failed to build UART0: {err}");
            std::process::exit(1);
        }
    };
    let uart = Arc::clone(&boot_uart.console);
    let uart_base = view.target_base("uart0").unwrap_or(0x1000_0000);
    // Manifest boots may place UART0 on a non-QEMU PLIC source (the K230 uses
    // source 16). Use the manifest's IRQ connection and fall back to the QEMU
    // virt source 10 only when the topology does not declare one.
    let uart_irq = view.irq_number("uart0").unwrap_or(UART_PLIC_IRQ);

    // Guest console: a data path, separate from simulator logs. In batch mode
    // stream UART bytes as they are produced (stdout or --uart-log file);
    // interactive mode writes them straight to the terminal from the device.
    let uart_log_path = parsed.str("--uart-log");
    let console_out: Option<Box<dyn IoWrite>> = if interactive {
        None
    } else if let Some(path) = uart_log_path.as_deref() {
        match std::fs::File::create(path) {
            Ok(file) => Some(Box::new(file)),
            Err(e) => {
                error!(target: "console", "Failed to create UART log '{path}': {e}");
                std::process::exit(1);
            }
        }
    } else {
        Some(Box::new(std::io::stdout()))
    };

    // Optional second UART (the K230 big-core console lives on uart3). Its
    // output is drained to a separate file; the console path owns uart0. The
    // machine profile supplies the default unit when the manifest selects one.
    let aux_uart_id = match parsed.str("--aux-uart") {
        Some(id) => id,
        None => match aux_uart_default {
            Some(id) => id.to_string(),
            None => {
                if parsed.str("--aux-uart-log").is_some() {
                    error!(
                        target: "console",
                        "this machine profile has no auxiliary UART; \
                         pass --aux-uart <unit> or select a profile that defines one"
                    );
                    std::process::exit(2);
                }
                String::new()
            }
        },
    };
    let aux_uart_log_path = parsed.str("--aux-uart-log");
    let aux_console_out: Option<Box<dyn IoWrite>> = match aux_uart_log_path.as_deref() {
        Some(path) => match std::fs::File::create(path) {
            Ok(file) => Some(Box::new(file)),
            Err(e) => {
                error!(target: "console", "Failed to create aux UART log '{path}': {e}");
                std::process::exit(1);
            }
        },
        None => None,
    };

    // Batch-mode scripted input: push the file bytes into a UART's receive
    // FIFO once virtual time reaches the requested delay. Used to drive guest
    // consoles without an interactive stdin.
    let read_input = |path: &str| match std::fs::read(path) {
        Ok(data) => data,
        Err(e) => {
            error!(target: "console", "Failed to read UART input '{path}': {e}");
            std::process::exit(1);
        }
    };
    let uart_input = parsed.str("--uart-input").map(|path| read_input(&path));
    let aux_uart_input = parsed.str("--aux-uart-input").map(|path| read_input(&path));
    let aux_uart_input_fifo = parsed.str("--aux-uart-input-fifo");
    if aux_uart_input_fifo.is_some() && aux_console_out.is_none() {
        error!(
            target: "console",
            "--aux-uart-input-fifo requires --aux-uart-log (the aux UART is only \
             instantiated when its output is captured)"
        );
        std::process::exit(2);
    }
    let uart_input_at = parsed
        .num("--uart-input-delay-ms", 0)
        .saturating_mul(timebase_hz / 1000);
    let aux_input_at = parsed
        .num("--aux-uart-input-delay-ms", 0)
        .saturating_mul(timebase_hz / 1000);
    // Extra timed chunks: a login prompt flushes pending console input when it
    // hands the tty to the shell, so login and commands must arrive separately.
    let timed_uart_inputs = parse_timed_uart_inputs(parsed, "--uart-input-at", timebase_hz);
    let timed_aux_inputs = parse_timed_uart_inputs(parsed, "--aux-uart-input-at", timebase_hz);
    let child_paths: Vec<rhetsim_component::DomainPath> = active_children
        .iter()
        .map(|child| child.path.clone())
        .collect();
    let child_uart_inputs = match parse_child_uart_inputs(parsed, timebase_hz, &child_paths) {
        Ok(specs) => specs
            .into_iter()
            .map(|spec| {
                let data = read_input(&spec.path.to_string_lossy());
                (spec.child, spec.at_ticks, data)
            })
            .collect::<Vec<_>>(),
        Err(error) => {
            error!(target: "console", "{error}");
            std::process::exit(2);
        }
    };
    let child_stop_markers = match parse_child_stop_markers(parsed, &child_paths) {
        Ok(markers) => markers,
        Err(error) => {
            error!(target: "console", "{error}");
            std::process::exit(2);
        }
    };
    let dump_at_ticks = parsed.str("--dump-mem-at-ms").map(|value| {
        let millis: u64 = value.trim().parse().unwrap_or_else(|_| {
            error!(target: "boot", "invalid --dump-mem-at-ms '{value}'");
            std::process::exit(2);
        });
        millis.saturating_mul(timebase_hz / 1000)
    });

    let _raw_guard = if interactive {
        info!(target: "boot", "Booting interactive (Ctrl-A X to quit)...");
        uart.set_console(true);
        Some(RawTermGuard::enter())
    } else {
        None
    };

    // The stdin reader outlives individual boots. Ctrl-A X raises the current
    // boot's stop flag, so a rebooted guest keeps its console.
    let stop_slot: Arc<Mutex<Arc<AtomicBool>>> =
        Arc::new(Mutex::new(Arc::new(AtomicBool::new(false))));
    let stdin_thread = if interactive {
        let uart_ref = uart.clone();
        let slot_ref = stop_slot.clone();
        Some(std::thread::spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 64];
            let mut ctrl_a = false;
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        for &b in &buf[..n] {
                            if ctrl_a {
                                ctrl_a = false;
                                if b == b'x' || b == b'X' {
                                    if let Ok(stop) = slot_ref.lock() {
                                        stop.store(true, Ordering::Relaxed);
                                    }
                                    return;
                                }
                                uart_ref.push_input(&[0x01, b]);
                                continue;
                            }
                            if b == 0x01 {
                                ctrl_a = true;
                                continue;
                            }
                            uart_ref.push_input(&[b]);
                        }
                    }
                    Err(_) => break,
                }
            }
        }))
    } else {
        None
    };

    // Live keyboard input for the auxiliary UART. The reader opens a FIFO and
    // pushes bytes into whichever aux UART the current boot instantiated; the
    // slot is replaced on every reboot.
    let aux_uart_slot: Arc<Mutex<Option<Arc<dyn ConsoleIo>>>> = Arc::new(Mutex::new(None));
    let _aux_input_thread = match aux_uart_input_fifo.as_deref() {
        Some(path) => {
            if !require_fifo(path, "--aux-uart-input-fifo") {
                std::process::exit(2);
            }
            let slot = Arc::clone(&aux_uart_slot);
            let path = path.to_string();
            Some(std::thread::spawn(move || aux_uart_fifo_loop(&path, slot)))
        }
        None => None,
    };

    ConsoleState {
        boot_uart,
        uart,
        uart_base,
        uart_irq,
        uart_log_path,
        console_out,
        aux_uart_id,
        aux_console_out,
        uart_input,
        aux_uart_input,
        uart_input_at,
        aux_input_at,
        timed_uart_inputs,
        timed_aux_inputs,
        child_uart_inputs,
        child_stop_markers,
        dump_at_ticks,
        raw_guard: _raw_guard,
        stop_slot,
        stdin_thread,
        aux_uart_slot,
        aux_input_thread: _aux_input_thread,
    }
}
