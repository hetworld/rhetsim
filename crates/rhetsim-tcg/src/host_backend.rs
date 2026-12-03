//! TcgHostBackend — host code-generation backend.

use crate::ir::{CompiledBlock, TcgBlock};
use cranelift_codegen::ir::{FuncRef, Function, Type};
use cranelift_codegen::isa::TargetFrontendConfig;

/// A helper symbol the frontend may call from generated code.
pub struct HelperSymbol {
    pub name: &'static str,
    pub params: &'static [Type],
    pub returns: &'static [Type],
    pub address: *const u8,
}

pub trait TcgHostBackend {
    fn arch_name(&self) -> &'static str;

    /// Target configuration used while finalizing a translated function.
    fn target_config(&self) -> TargetFrontendConfig;

    /// Declare `name` in `function` and return its callable reference.
    fn declare_helper(&mut self, function: &mut Function, name: &str) -> FuncRef;

    /// Compile a translated block to native code.
    fn compile(&mut self, block: TcgBlock) -> Option<CompiledBlock>;
}
