# PROJECT CHARTER: libfabric-rs — the libfabric equivalent of ucx-rs, born LLM-generated

Owner: ShadesFox (veto power only) · Executor: Kurisu + agent pipeline (total autonomy)
Charter date: 2026-11-29 · Status: awaiting owner GO

## Mission
A standalone SedahsDev crate binding libfabric to Rust with the same role in the
HPC Rust stack that ucx-rs plays for UCX: unsafe sys layer + safe-as-possible
surface, honest unsafe, ecosystem peer. The project is BORN LLM-GENERATED:
every commit, every review, every merge is agent work; the owner sees campaign
summaries and holds veto power. Nothing human-written ships.

## v1 scope (libfabric 1.22 API)
IN: fabric/domain/endpoint bootstrap; address vectors (AV); completion queues
(CQ) + counters; tagged messaging (send/recv/inject); RMA (write/read/
atomic ops — the fi_atomic_* family incl. fetch/compare); scalable endpoints
(tx/rx contexts); shared receive contexts; fabric collectives; memory regions
(MR) + descriptor passing; info/getinfo provider enumeration; FI_THREAD_*
threading model surface.
OUT (v1 non-goals): provider development, NIC/GPU-specific paths beyond what
sockets/tcp exercise, dgram, if_map, mr_cache internals, security/hook layers.

## Architecture principles (inherited, non-negotiable)
1. Two layers: `fi-sys` (bindgen, bindings COMMITTED, version-guarded) and
   the safe-ish crate. CI must never need bindgen's exact output to match.
2. Honest unsafe: every unsafe impl's SAFETY text states what the type KEEPS
   and what the CONTRACT demands. No contract-justified Send/Sync on public
   handles with safe constructors (the #235/#48 lesson): libfabric's
   FI_THREAD_COMPLETION/FI_THREAD_DOMAIN models map onto the Single/Serialized
   lessons — pin !Send+!Sync where promises can't be kept, compile_fail
   doctests for the pins, assert matrices in the sys layer.
3. Honest docs: no claim the binary contradicts. Completion semantics stated
   per call (libfabric is request/CQ-based, unlike UCX's status returns —
   the crate must model CQ completion reading explicitly, not paper over it).
4. CHANGELOG per PR; MSRV pinned; tiered CI like ucx-rs (fmt/clippy/test,
   build against distro libfabric, arches both).

## Test & CI baseline (what v1 must prove)
- Unit tests + multi-process tests (paired PEs via sockets/tcp provider) on
  BOTH arches: Beast (x86_64) and Spark (GB10 aarch64).
- CI on hosted runners with distro libfabric; Beast+Spark as the DVM-style
  gate for multi-process paths.
- Note: Beast has no libfabric install yet — Phase 0 includes building
  libfabric 1.22 on Beast (Spark already has it, plus the ucx provider from
  the earlier campaign, kept as an EXPERIMENT surface, not a v1 gate).

## Done line (closes v1)
osu-style microbenchmarks running ON this crate on Spark, numbers delivered
and logged to Inbox: point-to-point latency, uni/bi-bandwidth, RMA
write/read bandwidth, AMO latency/add. Same measurement discipline as the
gups campaign: interleaved A/B, medians, all verifications passing.

## Process (total autonomy)
- Kurisu decomposes the charter into epics → PR-sized tasks; delegated
  children (coder models) implement; pass-1 (Spark Coder-Next) + grok-4.7
  gate review every PR; an agent merges ONLY on: pass-1 resolved + grok
  APPROVE + CI green. Campaign summaries to Inbox.md + Telegram per epic.
- Owner powers: veto/revert anything (say the word); the charter itself is
  the one artifact awaiting owner GO before Phase 0 dispatches.
- Review discipline carries over: single-SHA evidence, REST-PATCH PR bodies
  with read-back, ls-remote BOTH remotes after merges, honest bench claims.

## Defaults (veto-able)
- Repo: SedahsDev/libfabric-rs, mirrors to Forgejo like all ecosystem repos.
- License/skeleton: match ucx-rs (dual MIT/Apache-2.0, workspace layout).
- libfabric baseline: 1.22.x (what Spark runs).
