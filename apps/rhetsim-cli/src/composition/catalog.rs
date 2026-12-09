//! Component catalog and legacy factories for the composition root.

use crate::{build_i2c, cfg_bool, cfg_riscv_cpu_type, cfg_u64, cfg_usize};
use rhetsim_core::error::{OmniError, OmniResult};
use rhetsim_core::mem::MemTarget;
use rhetsim_core::unit::{Unit, UnitCaps};
use rhetsim_manifest::{ComponentDesc, ComponentRegistry, UnitBuildCtx};
use std::sync::Arc;

fn component_registry() -> ComponentRegistry {
    let version = env!("CARGO_PKG_VERSION");
    let mut registry = ComponentRegistry::new();

    // SRAM is a catalog class (`rhetsim-mem-sram`); GDDR still comes from the
    // legacy memory factory until it has one.
    let desc = ComponentDesc::new("rhetsim-mem-gddr", version, UnitCaps::ADDRESSABLE);
    registry.register_memory(desc, Box::new(create_mem_target));

    for kind in [
        "rhetsim-cpu-riscv",
        "rhetsim-cpu-arm",
        "rhetsim-cpu-x86",
        "rhetsim-cpu-mock",
    ] {
        let desc = ComponentDesc::new(kind, version, UnitCaps::EXECUTABLE);
        registry.register_unit(desc, Box::new(create_unit));
    }

    for kind in [
        "rhetsim-io-i2c-dw",
        "rhetsim-io-gpio-k230",
        "rhetsim-misc-k230-sysctl",
        "rhetsim-misc-k230-regs",
        "rhetsim-io-k230-csi",
        "rhetsim-io-k230-isp",
        "rhetsim-io-k230-vse",
        "rhetsim-io-k230-dsi",
        "rhetsim-intc-clint",
        "rhetsim-intc-gicv3",
    ] {
        let caps = if kind == "rhetsim-intc-gicv3" {
            UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SINK
        } else if matches!(
            kind,
            "rhetsim-io-i2c-dw" | "rhetsim-io-k230-isp" | "rhetsim-io-k230-vse"
        ) {
            UnitCaps::ADDRESSABLE | UnitCaps::IRQ_SOURCE
        } else {
            UnitCaps::ADDRESSABLE
        };
        let desc = ComponentDesc::new(kind, version, caps);
        registry.register_unit(desc, Box::new(create_unit));
    }

    registry
}

pub(crate) fn catalog_and_registry(
) -> Result<(rhetsim_component::ComponentCatalog, Arc<ComponentRegistry>), String> {
    let registry = Arc::new(component_registry());
    let mut catalog = rhetsim_components::builtin_catalog().map_err(|error| error.to_string())?;
    rhetsim_manifest::extend_catalog_from_registry(&mut catalog, Arc::clone(&registry))
        .map_err(|error| error.to_string())?;
    Ok((catalog, registry))
}

fn create_mem_target(ctx: &UnitBuildCtx<'_>) -> OmniResult<Arc<dyn MemTarget>> {
    let desc = ctx.desc;
    match desc.kind.as_str() {
        "rhetsim-mem-sram" => {
            let size = cfg_usize(&desc.config, "size", 4096);
            let base = cfg_u64(&desc.config, "base", 0);
            Ok(Arc::new(rhetsim_mem_sram::Sram::with_base(
                &desc.id, size, base,
            )))
        }
        "rhetsim-mem-gddr" => {
            let size = cfg_usize(
                &desc.config,
                "size",
                cfg_usize(&desc.config, "size_mb", 64) * 1024 * 1024,
            );
            let base = cfg_u64(&desc.config, "base", 0);
            Ok(Arc::new(rhetsim_mem_gddr::Gddr::with_base(
                &desc.id, size, base,
            )))
        }
        other => Err(OmniError::InvalidConfig(format!(
            "'{other}' is not a registered memory kind"
        ))),
    }
}

fn create_unit(ctx: &UnitBuildCtx<'_>) -> OmniResult<Box<dyn Unit>> {
    let desc = ctx.desc;
    let bus = ctx.mem_bus.clone();
    let manifest_dir = ctx.manifest_dir;

    match desc.kind.as_str() {
        "rhetsim-cpu-riscv" => {
            let mem_base = cfg_u64(&desc.config, "mem_base", 0x8000_0000);
            let cpu_type = cfg_riscv_cpu_type(&desc.config).map_err(OmniError::InvalidConfig)?;
            if let Some(bus) = bus {
                Ok(Box::new(rhetsim_cpu_riscv::RiscvCpu::with_bus_type(
                    &desc.id, bus, mem_base, cpu_type,
                )))
            } else {
                let mem_size = cfg_usize(&desc.config, "mem_size", 64 * 1024);
                Ok(Box::new(rhetsim_cpu_riscv::RiscvCpu::new_with_type(
                    &desc.id, mem_size, mem_base, cpu_type,
                )))
            }
        }
        "rhetsim-cpu-arm" => {
            let mem_base = cfg_u64(&desc.config, "mem_base", 0);
            if let Some(bus) = bus {
                Ok(Box::new(rhetsim_cpu_arm::cpu::ArmCpu::with_bus(
                    &desc.id, bus, mem_base,
                )))
            } else {
                Err(OmniError::InvalidConfig(format!(
                    "ARM CPU '{}' requires a MemBus (no flat-memory mode)",
                    desc.id
                )))
            }
        }
        #[cfg(target_arch = "x86_64")]
        "rhetsim-cpu-x86" => {
            crate::x86_manifest::create(desc, manifest_dir, bus, ctx.function_reset.clone())
                .map_err(OmniError::InvalidConfig)
        }
        #[cfg(not(target_arch = "x86_64"))]
        "rhetsim-cpu-x86" => Err(OmniError::InvalidConfig(format!(
            "x86 CPU '{}': KVM execution is only supported on x86_64 hosts",
            desc.id
        ))),
        "rhetsim-cpu-mock" => Ok(Box::new(rhetsim_cpu_mock::MockCpu::new(&desc.id))),
        "rhetsim-io-i2c-dw" => {
            let base = cfg_u64(&desc.config, "base", 0x9140_5000);
            Ok(Box::new(build_i2c(&desc.id, &desc.config, base, None)))
        }
        "rhetsim-io-gpio-k230" => {
            let base = cfg_u64(&desc.config, "base", 0x9140_B000);
            Ok(Box::new(rhetsim_misc_k230::K230Gpio::new(&desc.id, base)))
        }
        "rhetsim-misc-k230-sysctl" => {
            let base = cfg_u64(&desc.config, "base", 0x9110_0000);
            Ok(Box::new(rhetsim_misc_k230::K230Sysctl::new(&desc.id, base)))
        }
        "rhetsim-misc-k230-regs" => {
            let base = cfg_u64(&desc.config, "base", 0);
            let size = cfg_u64(&desc.config, "size", 0x1000);
            let readback = cfg_bool(&desc.config, "readback", false);
            Ok(Box::new(rhetsim_misc_k230::K230Regs::new(
                &desc.id, base, size, readback,
            )))
        }
        "rhetsim-io-k230-csi" => {
            let base = cfg_u64(&desc.config, "base", 0x9000_9000);
            Ok(Box::new(rhetsim_io_k230_media::K230Csi::new(
                &desc.id, base,
            )))
        }
        "rhetsim-io-k230-isp" => {
            let base = cfg_u64(&desc.config, "base", 0x9000_0000);
            Ok(Box::new(rhetsim_io_k230_media::K230Isp::new(
                &desc.id, base,
            )))
        }
        "rhetsim-io-k230-vse" => {
            let base = cfg_u64(&desc.config, "base", 0x9000_8000);
            let vse = rhetsim_io_k230_media::K230Vse::new(&desc.id, base);
            vse.set_initiator(cfg_u64(&desc.config, "initiator_id", 4) as u32);
            Ok(Box::new(vse))
        }
        "rhetsim-io-k230-dsi" => {
            let base = cfg_u64(&desc.config, "base", 0x9085_0000);
            Ok(Box::new(rhetsim_io_k230_media::K230Dsi::new(
                &desc.id, base,
            )))
        }
        "rhetsim-io-sdhci" => {
            let base = cfg_u64(&desc.config, "base", 0x9158_0000);
            Ok(Box::new(rhetsim_io_sdhci::Sdhci::new(&desc.id, base, None)))
        }
        "rhetsim-io-rng" => {
            let base = cfg_u64(&desc.config, "base", 0x9121_3000);
            Ok(Box::new(rhetsim_io_rng::Rng::new(&desc.id, base)))
        }
        "rhetsim-io-mailbox" => {
            let base = cfg_u64(&desc.config, "base", 0x9110_4000);
            Ok(Box::new(rhetsim_io_mailbox::Mailbox::new(&desc.id, base)))
        }
        "rhetsim-intc-clint" => {
            let num_harts = cfg_usize(&desc.config, "num_harts", 1);
            let base = cfg_u64(&desc.config, "base", 0x0200_0000);
            let clint = rhetsim_intc_clint::Clint::new(&desc.id, num_harts, base);
            clint.set_local_core_view(cfg_bool(&desc.config, "local_core_view", false));
            Ok(Box::new(clint))
        }
        "rhetsim-intc-gicv3" => {
            let num_cpus = cfg_usize(&desc.config, "num_cpus", 1);
            let num_spis = cfg_usize(&desc.config, "num_irqs", 64);
            let base = cfg_u64(&desc.config, "base", 0x0800_0000);
            Ok(Box::new(rhetsim_intc_gicv3::Gicv3::new(
                &desc.id, num_cpus, num_spis, base,
            )))
        }
        other => Err(OmniError::InvalidConfig(format!(
            "unsupported unit kind '{other}'"
        ))),
    }
}
