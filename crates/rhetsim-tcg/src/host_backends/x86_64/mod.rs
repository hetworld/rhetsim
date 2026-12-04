//! Cranelift x86_64 host backend.

use crate::host_backend::{HelperSymbol, TcgHostBackend};
use crate::ir::{CompiledBlock, TcgBlock};
use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{AbiParam, FuncRef, Function, Signature};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::Context;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};
use std::collections::HashMap;

pub struct CraneliftJitBackend {
    module: JITModule,
    helpers: HashMap<&'static str, FuncId>,
    counter: u64,
}

impl CraneliftJitBackend {
    pub fn new(symbols: &[HelperSymbol]) -> Self {
        let mut flag_builder = settings::builder();
        // Blocks average ~5 instructions, so compile time dominates; the
        // optimizer costs far more than the generated code saves.
        flag_builder.set("opt_level", "none").unwrap();
        flag_builder.set("enable_verifier", "false").unwrap();
        flag_builder.set("unwind_info", "false").unwrap();
        flag_builder.set("enable_alias_analysis", "false").unwrap();
        flag_builder.set("is_pic", "false").unwrap();
        let isa_builder =
            cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu").unwrap();
        let isa = isa_builder
            .finish(settings::Flags::new(flag_builder))
            .unwrap();

        let mut builder = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        for symbol in symbols {
            builder.symbol(symbol.name, symbol.address);
        }
        let mut module = JITModule::new(builder);

        let mut helpers = HashMap::new();
        for symbol in symbols {
            let mut signature = module.make_signature();
            for param in symbol.params {
                signature.params.push(AbiParam::new(*param));
            }
            for result in symbol.returns {
                signature.returns.push(AbiParam::new(*result));
            }
            let id = module
                .declare_function(symbol.name, Linkage::Import, &signature)
                .unwrap();
            helpers.insert(symbol.name, id);
        }

        Self {
            module,
            helpers,
            counter: 0,
        }
    }
}

impl TcgHostBackend for CraneliftJitBackend {
    fn arch_name(&self) -> &'static str {
        "cranelift-x86_64"
    }

    fn target_config(&self) -> TargetFrontendConfig {
        self.module.target_config()
    }

    fn declare_helper(&mut self, function: &mut Function, name: &str) -> FuncRef {
        let id = *self
            .helpers
            .get(name)
            .unwrap_or_else(|| panic!("unknown TCG helper '{name}'"));
        self.module.declare_func_in_func(id, function)
    }

    fn compile(&mut self, block: TcgBlock) -> Option<CompiledBlock> {
        self.counter += 1;
        let mut signature = Signature::new(CallConv::SystemV);
        signature.params.push(AbiParam::new(I64));
        signature.params.push(AbiParam::new(I64));
        let name = format!("tb_{}", self.counter);
        let func_id = self
            .module
            .declare_function(&name, Linkage::Local, &signature)
            .unwrap();
        let mut context = Context::for_function(block.function);
        self.module.define_function(func_id, &mut context).unwrap();
        self.module.finalize_definitions().unwrap();
        let code = self.module.get_finalized_function(func_id);
        Some(CompiledBlock {
            code,
            guest_pc: block.guest_pc,
            guest_end_pc: block.guest_end_pc,
            insn_count: block.insn_count,
        })
    }
}

// The JIT module is only used behind the CPU's single-threaded execution
// pointer; the component marks the containing engine Send/Sync explicitly.
unsafe impl Send for CraneliftJitBackend {}
unsafe impl Sync for CraneliftJitBackend {}
