> [中文版](./INDEX.zh-CN.md)

---

# RhetSim — Documentation Index

This index covers all RhetSim technical documents. Each document is available in both English and Chinese.

## Documents

| # | Topic | English | Chinese |
|---|-------|---------|---------|
| 01 | Architecture Design | [01-architecture.md](./01-architecture.md) | [01-architecture.zh-CN.md](./01-architecture.zh-CN.md) |
| 02 | Interface Specification | [02-interface-spec.md](./02-interface-spec.md) | [02-interface-spec.zh-CN.md](./02-interface-spec.zh-CN.md) |
| 03 | Component Development Guide | [03-component-dev-guide.md](./03-component-dev-guide.md) | [03-component-dev-guide.zh-CN.md](./03-component-dev-guide.zh-CN.md) |
| 04 | Use Case Handbook | [04-use-case-handbook.md](./04-use-case-handbook.md) | [04-use-case-handbook.zh-CN.md](./04-use-case-handbook.zh-CN.md) |
| 05 | Roadmap | [05-roadmap.md](./05-roadmap.md) | [05-roadmap.zh-CN.md](./05-roadmap.zh-CN.md) |
| 06 | Quick Mode and DTB Generation | [quick-mode.md](./quick-mode.md) | [quick-mode.zh-CN.md](./quick-mode.zh-CN.md) |

## Document Descriptions

**01 — Architecture Design**
Top-level design of RhetSim: the four-layer architecture (L1–L4), five core abstractions (Unit, Bus, Backend, Manifest, Profile), and the overall design philosophy. Start here if you are new to the project.

**02 — Interface Specification**
Complete Rust trait and type definitions for all public interfaces across `rhetsim-core`, `rhetsim-manifest`, `rhetsim-runtime`, `rhetsim-tcg`, and `rhetsim-compat`. The primary reference for framework and component developers.

**03 — Component Development Guide**
Step-by-step guide to implementing a hardware component: project layout, trait implementation patterns, self-registration, config schema, and testing conventions.

**04 — Use Case Handbook**
Sixteen design scenarios covering heterogeneous SoC, PCIe accelerators, embedded systems, AI servers, nested virtualization, and more. Each scenario includes a Manifest example and notes on key configuration points. These are design examples, not all implemented; see the roadmap for current status.

**05 — Roadmap**
Phase-by-phase implementation roadmap: completed phases (0–1, 3, 5, 6, 6.5, 6.6 and 6.8), partial Phases 2/4 (functional GPGPU prototype only), active Phase 6.7, and planned phases (7–9). Includes dependency graph, per-phase capability boundaries, and mapping to the original M0–M6 milestones.

**06 — Quick Mode and DTB Generation**
QEMU-style CLI presets (`-machine`, `-cpu`, `-m`, `-smp`), generated versus external device trees, `/chosen` patching, and the migration path from quick mode to manifest mode.

## Recommended Reading Order

| Role | Recommended Order |
|------|-------------------|
| New contributor / evaluator | 01 → 04 → 03 → 02 |
| Framework developer | 01 → 02 → 03 |
| Component developer | 01 → 03 → 02 |
| Integration / DevOps | 01 → 04 |
