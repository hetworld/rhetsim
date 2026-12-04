//! TcgEngine — translation-block cache, tiering and dispatch.
//!
//! The engine owns the block cache, the hotness counters and the dispatch
//! loop. Frontends provide guest translation; host backends compile the IR.

use crate::frontend::TcgFrontend;
use crate::host_backend::TcgHostBackend;
use crate::ir::CompiledBlock;
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::time::Instant;

/// Number of slots in the direct-mapped fast TB cache.
const FAST_TB_CACHE_SIZE: usize = 1 << 14;

#[derive(Clone, Copy)]
struct FastTbEntry<K: Copy, B: Copy> {
    key: K,
    block: B,
}

enum BlockEntry<B> {
    Cold(u32),
    Compiled(B),
}

/// A small FxHash-style hasher for the block map.
#[derive(Default)]
struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add(&mut self, value: u64) {
        self.hash = (self.hash.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.add(u64::from(byte));
        }
    }

    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }

    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.add(u64::from(value));
    }

    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.add(u64::from(value));
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

type BlockMap<K, B> = HashMap<K, BlockEntry<B>, BuildHasherDefault<FxHasher>>;

enum TbStep<B> {
    Hit(B),
    Compile,
    Skip,
}

pub struct TcgEngine<F: TcgFrontend, B: TcgHostBackend> {
    frontend: F,
    backend: B,
    blocks: BlockMap<F::Key, CompiledBlock>,
    fast_tb_cache: Vec<Option<FastTbEntry<F::Key, CompiledBlock>>>,
    fast_hits: u64,
    fast_misses: u64,
    compile_ns: u64,
    compiles: u64,
    executions: u64,
    invalidations: u64,
    fallbacks: u64,
    /// Executions a block start must see before it is compiled. `1` keeps the
    /// compile-on-first-execution behavior.
    hot_threshold: u32,
    /// Executions that ran in the interpreter because the block was still cold.
    tier_skips: u64,
}

impl<F: TcgFrontend, B: TcgHostBackend> TcgEngine<F, B> {
    pub fn new(frontend: F, backend: B) -> Self {
        Self {
            frontend,
            backend,
            blocks: BlockMap::default(),
            fast_tb_cache: vec![None; FAST_TB_CACHE_SIZE],
            fast_hits: 0,
            fast_misses: 0,
            compile_ns: 0,
            compiles: 0,
            executions: 0,
            invalidations: 0,
            fallbacks: 0,
            hot_threshold: hot_threshold_from_env(),
            tier_skips: 0,
        }
    }

    pub fn frontend(&self) -> &F {
        &self.frontend
    }

    pub fn frontend_mut(&mut self) -> &mut F {
        &mut self.frontend
    }

    pub fn host_backend(&self) -> &B {
        &self.backend
    }

    /// (compiled blocks, block executions, cache invalidations)
    pub fn stats(&self) -> (u64, u64, u64) {
        (self.compiles, self.executions, self.invalidations)
    }

    /// (fast-cache hits, fast-cache misses)
    pub fn cache_stats(&self) -> (u64, u64) {
        (self.fast_hits, self.fast_misses)
    }

    /// Total time spent in block compilation, in nanoseconds.
    pub fn compile_time_ns(&self) -> u64 {
        self.compile_ns
    }

    pub fn hot_threshold(&self) -> u32 {
        self.hot_threshold
    }

    pub fn tier_skips(&self) -> u64 {
        self.tier_skips
    }

    pub fn set_hot_threshold(&mut self, threshold: u32) {
        self.hot_threshold = threshold;
        // Restart tiering counters but keep already-compiled blocks.
        self.blocks
            .retain(|_, entry| matches!(entry, BlockEntry::Compiled(_)));
    }

    /// Number of block-compilation attempts that had to fall back to the
    /// interpreter (for example, on an unsupported instruction).
    pub fn fallback_count(&self) -> u64 {
        self.fallbacks
    }

    pub fn invalidate_all(&mut self) {
        self.invalidations += 1;
        self.blocks.clear();
        self.fast_tb_cache.fill(None);
    }

    /// Run one translation block selected by `key`.
    ///
    /// Returns `false` when the block is still cold and the caller should run
    /// the interpreter instead, or when translation fell back.
    pub fn execute(
        &mut self,
        state: &mut F::State,
        context: &mut F::Context,
        key: F::Key,
        fetch: &dyn Fn(u64) -> Result<u64, (u64, u64)>,
    ) -> bool {
        let index = F::cache_index(&key) & (FAST_TB_CACHE_SIZE - 1);

        let block = match self.fast_tb_cache[index] {
            Some(entry) if entry.key == key => {
                self.fast_hits += 1;
                entry.block
            }
            _ => {
                self.fast_misses += 1;
                // One map lookup decides hit/cold/vacant; compiling needs the
                // map borrow to end first.
                let step = match self.blocks.entry(key) {
                    Entry::Occupied(mut occupied) => match occupied.get() {
                        BlockEntry::Compiled(block) => TbStep::Hit(*block),
                        BlockEntry::Cold(count) => {
                            let next = count.saturating_add(1);
                            if next < self.hot_threshold {
                                occupied.insert(BlockEntry::Cold(next));
                                TbStep::Skip
                            } else {
                                occupied.remove();
                                TbStep::Compile
                            }
                        }
                    },
                    Entry::Vacant(vacant) => {
                        if self.hot_threshold > 1 {
                            vacant.insert(BlockEntry::Cold(1));
                            TbStep::Skip
                        } else {
                            TbStep::Compile
                        }
                    }
                };
                match step {
                    TbStep::Hit(block) => {
                        self.fast_tb_cache[index] = Some(FastTbEntry { key, block });
                        block
                    }
                    TbStep::Skip => {
                        self.tier_skips += 1;
                        return false;
                    }
                    TbStep::Compile => {
                        let started = Instant::now();
                        let translated = self.frontend.translate(&mut self.backend, key, fetch);
                        self.compile_ns += started.elapsed().as_nanos() as u64;
                        match translated.and_then(|block| self.backend.compile(block)) {
                            Some(block) => {
                                self.compiles += 1;
                                self.blocks.insert(key, BlockEntry::Compiled(block));
                                self.fast_tb_cache[index] = Some(FastTbEntry { key, block });
                                block
                            }
                            None => {
                                self.fallbacks += 1;
                                return false;
                            }
                        }
                    }
                }
            }
        };

        self.executions += 1;
        self.frontend.execute(&block, state, context);
        true
    }
}

/// Tiering threshold from `RHETSIM_JIT_HOT`. The default of 64 interprets
/// cold blocks until they are hot; set 1 for compile-on-first-execution
/// (used by tests that assert compilation).
fn hot_threshold_from_env() -> u32 {
    std::env::var("RHETSIM_JIT_HOT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(64)
}
