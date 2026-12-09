//! Active child domain preparation (views, assets, scopes and UART logs).

use crate::boot::plan::BootPlan;
use crate::cli::args::ParsedArgs;
use crate::{prepare_boundary_views, ActiveChildSpec};
use rhetsim_manifest::ChildBootDomain;
use tracing::{error, info};

/// Prepared active child machines plus their optional UART log files.
pub(crate) struct ActiveChildren<'a> {
    pub(crate) specs: Vec<ActiveChildSpec<'a>>,
    pub(crate) logs: Vec<Option<std::fs::File>>,
}

pub(crate) fn prepare_active_children<'a>(
    plan: &BootPlan<'a>,
    boot_domains: &mut [ChildBootDomain],
    parsed: &ParsedArgs,
) -> ActiveChildren<'a> {
    // F1.9.2: active child domains boot bare-metal firmware alongside the
    // root Linux boot. Assets are read once, before the reboot loop.
    let child_uart_log_dir = parsed.str("--child-uart-log").map(std::path::PathBuf::from);
    if let Some(dir) = &child_uart_log_dir {
        if let Err(error) = std::fs::create_dir_all(dir) {
            error!(
                target: "boot",
                "cannot create --child-uart-log dir '{}': {error}",
                dir.display()
            );
            std::process::exit(1);
        }
    }
    let mut active_children = Vec::with_capacity(boot_domains.len());
    let mut child_logs: Vec<Option<std::fs::File>> = Vec::with_capacity(boot_domains.len());
    for domain in boot_domains.iter_mut() {
        let child_view = match plan
            .child_views
            .iter()
            .find(|child| child.path() == &domain.path)
        {
            Some(child) => child.clone(),
            None => {
                error!(
                    target: "boot",
                    "active child '{}' has no domain view",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let boot = match child_view.boot() {
            Some(boot) => boot.clone(),
            None => {
                error!(
                    target: "boot",
                    "active child '{}' has no boot description",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let Some(boot_plan) = plan.boot_assets.domain(&domain.path) else {
            error!(
                target: "boot",
                "active child '{}' is missing from the boot asset plan",
                domain.path.as_str()
            );
            std::process::exit(1);
        };
        let assets = match crate::boot::child::resolve_child_boot_assets(&child_view, boot_plan) {
            Ok(assets) => assets,
            Err(error) => {
                error!(
                    target: "boot",
                    "active child '{}': {error}",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let scope = match domain.execution.scope {
            Some(scope) => scope,
            None => {
                error!(
                    target: "boot",
                    "active child '{}' has no execution scope",
                    domain.path.as_str()
                );
                std::process::exit(1);
            }
        };
        let views = prepare_boundary_views(std::mem::take(&mut domain.boundary_views));
        if let Some(dir) = &child_uart_log_dir {
            let name = domain.path.as_str().replace('.', "_");
            let path = dir.join(format!("{name}.log"));
            match std::fs::File::create(&path) {
                Ok(file) => {
                    child_logs.push(Some(file));
                    info!(
                        target: "boot",
                        "child {} UART log: {}",
                        domain.path.as_str(),
                        path.display()
                    );
                }
                Err(error) => {
                    error!(
                        target: "boot",
                        "cannot create child UART log '{}': {error}",
                        path.display()
                    );
                    std::process::exit(1);
                }
            }
        } else {
            child_logs.push(None);
        }
        active_children.push(ActiveChildSpec {
            path: domain.path.clone(),
            view: child_view,
            boot,
            scope,
            assets,
            views,
        });
    }
    ActiveChildren {
        specs: active_children,
        logs: child_logs,
    }
}
